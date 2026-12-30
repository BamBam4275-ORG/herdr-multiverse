//! A slot that one heavy suite holds, and a suite that ends with its wrapper.
//!
//! The promise: nobody takes a slot while a process of the suite that held it
//! still lives, however the wrapper ended. On Unix the suite itself keeps the
//! slot, through an inherited descriptor, and runs on without its wrapper. A
//! Windows lock cannot be handed on like that. An inherited handle would not do
//! either: a program may start another one without passing it on, and Windows
//! closes the handles of a dying process before it reports the process gone.
//!
//! So three things work together here:
//!
//! - **The slot file is open without sharing.** Windows refuses every other
//!   opening for reading or writing until the last handle is closed. Two
//!   processes have one: the wrapper, and a *keeper* that it starts. **No process
//!   of the suite has one**, and neither has any other child of the wrapper: the
//!   handle is never inheritable, but put into the keeper alone.
//! - **The suite runs in a job** whose handles only those two processes have. The
//!   keeper waits for the wrapper to end the run, or to be gone. Then it kills
//!   the job, waits until the job is empty, and only then lets go of the file.
//!   If both are gone, Windows kills the job by itself.
//! - **A mark in the slot file** says that a suite may be running. It is written
//!   before the suite starts, and removed only when the job was seen empty. This
//!   is for the case that wrapper and keeper are killed together. Windows then
//!   frees the file, perhaps before the suite is quite gone, and nothing can tell
//!   a later process when it is. Whoever finds the mark does not get the slot:
//!   see [`TakeSlot::CutOff`].
//!
//! Outside the promise is what is outside the job: a process that a service
//! starts on request, for example through WMI, a scheduled task or `runas`.
//!
//! A slot is a name in a [`Folder`] that the caller holds, never a path. So
//! nobody can lead a look or an attempt to another slot, or a new slot file to
//! another place, by moving the folder or putting a junction there.

use std::fs::File;
use std::io::{self, BufRead, PipeWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsHandle;
use std::os::windows::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use mv_win::{Job, Process};

use crate::folder::{FileUse, Folder};

/// What Windows answers while someone has the file open in a way that excludes
/// this opening.
const SHARING_VIOLATION: i32 = 32;
/// The first word of what the wrapper tells its keeper. Change it with the rest
/// of the line, so that two versions of the program refuse each other.
const HELLO: &str = "multiverse-slot-1";
/// The mark is the keeper's logon session: 16 hex digits and a line end.
const MARK_LEN: usize = 17;
/// How long the keeper may take to start, and to stop once its work is done.
const KEEPER_PATIENCE: Duration = Duration::from_secs(30);
/// How often the wrapper looks whether the keeper is ready.
const KEEPER_POLL: Duration = Duration::from_millis(2);

/// The answer to one attempt to take a slot.
#[derive(Debug)]
pub enum TakeSlot {
    /// The slot is ours.
    Taken(Slot),
    /// Someone has it now. Ask again later. A single such answer proves
    /// nothing: a status display, a virus scanner or a backup that reads the
    /// file at this moment looks the same.
    Held,
    /// Nobody has it, but the last suite was cut off together with its wrapper
    /// and its keeper. Windows kills such a suite, but there is no proof that
    /// it is gone, so the slot is not given out.
    ///
    /// This ends by itself once the logon session of that suite is over, so
    /// after signing out or restarting Windows. Before that, a person who made
    /// sure that nothing of the suite is left can delete the slot file. Waiting
    /// does not help.
    CutOff,
}

/// What a slot looks like to someone who does not want it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    Free,
    Held,
    /// See [`TakeSlot::CutOff`].
    CutOff,
}

/// Look at the slot `name` in `folder` without taking it or creating its file.
/// Only a missing file, or one without a mark that nobody has open, is a free
/// slot; what cannot be looked at is an error.
///
/// The file is open for a moment, in which a taker sees it as held. So a
/// waiter that polls loses at most the attempt that falls into that moment. Do
/// not call this without a pause between calls.
pub fn slot_state(folder: &Folder, name: &str) -> io::Result<SlotState> {
    let file = match folder.open_file(name, FileUse::Read) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(SlotState::Free),
        Err(error) if is_held(&error) => return Ok(SlotState::Held),
        Err(error) => return Err(error),
    };
    let mark = read_mark(&file)?;
    // Closed before the slower question about the session.
    drop(file);
    Ok(if may_be_alive(&mark)? {
        SlotState::CutOff
    } else {
        SlotState::Free
    })
}

/// A slot that this process holds and that no suite runs in yet. Dropping it
/// frees the slot.
#[derive(Debug)]
pub struct Slot {
    file: File,
    /// Whether this attempt created the file. Then the handle may remove it.
    created: bool,
}

impl Slot {
    /// Try once to take the slot whose file is `name` in `folder`. The file is
    /// created privately if it is missing. It belongs to this module alone:
    /// nobody can read it while the slot is held, so what others want to know
    /// about the holder has to be in another file.
    ///
    /// Unless this gives [`TakeSlot::Taken`], it leaves no new file.
    pub fn try_take(folder: &Folder, name: &str) -> io::Result<TakeSlot> {
        let (file, created) = match folder.open_unshared(name) {
            Ok(opened) => opened,
            Err(error) if is_held(&error) => return Ok(TakeSlot::Held),
            Err(error) => return Err(error),
        };
        if created {
            return Ok(TakeSlot::Taken(Self { file, created }));
        }
        let mark = read_mark(&file)?;
        if may_be_alive(&mark)? {
            return Ok(TakeSlot::CutOff);
        }
        if !mark.is_empty() {
            file.set_len(0)?;
        }
        Ok(TakeSlot::Taken(Self { file, created }))
    }

    /// Give the slot back as if nobody had asked for it: if this attempt created
    /// the file, it is removed, wherever its folder is by now.
    pub fn abandon(self) -> io::Result<()> {
        if self.created {
            mv_win::remove_entry(self.file.as_handle())?;
        }
        Ok(())
    }

    /// Start `command` as the suite of this slot, with this process's own
    /// standard input, output and error.
    ///
    /// `keeper` must start a program that calls [`keep`] and then exits:
    /// normally this same program with a hidden subcommand. It gets no console
    /// and none of this process's streams. If it is not ready in time, or ends,
    /// nothing is started.
    ///
    /// Both commands are read as by [`super::GroupChild::spawn`], with the same
    /// refusals. An error frees the slot.
    pub fn start(self, keeper: &Command, command: &Command) -> io::Result<Suite> {
        let slot = self.file;
        let job = Job::new()?;
        let keeper = Keeper::start(keeper, &slot, &job)?;
        match mv_win::spawn_with_own_streams(command, &job) {
            Ok(process) => Ok(Suite {
                process,
                keeper: Some(keeper),
                job,
                slot,
            }),
            Err(error) => {
                // If this fails too, the mark stays, and the slot is not given
                // out. The first error is the one to report.
                let _ = close(&job, &slot, keeper);
                Err(error)
            }
        }
    }
}

/// A running suite and its slot.
///
/// The slot stays held until [`Self::end`], also after the program itself has
/// ended. Dropping this value does the same as `end`, but cannot report an
/// error. A process that exits without either leaves the work to its keeper.
#[derive(Debug)]
pub struct Suite {
    process: Process,
    /// `None` once the run was closed.
    keeper: Option<Keeper>,
    job: Job,
    slot: File,
}

impl Suite {
    /// The process number of the suite's first program, for messages only.
    pub fn id(&self) -> u32 {
        self.process.id()
    }

    /// The process number of the keeper, for messages only.
    pub fn keeper_id(&self) -> Option<u32> {
        self.keeper.as_ref().map(|keeper| keeper.process.id())
    }

    /// Wait until the suite's first program has ended, for at most `timeout`,
    /// or as long as it takes. `None` means that it is still running.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<Option<ExitStatus>> {
        let code = self.process.wait(timeout)?;
        Ok(code.map(ExitStatus::from_raw))
    }

    /// Kill whatever of the suite still runs, wait until all of it is gone, and
    /// free the slot. There is no gentler way first, and no limit to the wait: a
    /// process that Windows cannot end yet still has the slot.
    ///
    /// After an error the slot may stay held for a while, or be
    /// [`TakeSlot::CutOff`], but it is not free too early.
    pub fn end(mut self) -> io::Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<()> {
        match self.keeper.take() {
            Some(keeper) => close(&self.job, &self.slot, keeper),
            None => Ok(()),
        }
    }
}

impl Drop for Suite {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// End the run and wait for the keeper to let go of the slot. The caller's own
/// handle still holds it then.
fn close(job: &Job, slot: &File, keeper: Keeper) -> io::Result<()> {
    let settled = settle(job, slot);
    let Keeper {
        process,
        mut wrapper,
    } = keeper;
    // This is what the keeper waits for. It does the same work again, which is
    // also a second chance if it failed here. Writing fails if the keeper is
    // gone, and then the wait below ends at once.
    let _ = wrapper.write_all(b"\n");
    if process.wait(Some(KEEPER_PATIENCE))?.is_none() {
        settled?;
        // The job is empty and the mark is gone, so nothing depends on it.
        process.kill()?;
        if process.wait(Some(KEEPER_PATIENCE))?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the slot keeper does not end, so the slot stays held",
            ));
        }
        return Ok(());
    }
    settled
}

/// Empty the job, and only then remove the mark.
fn settle(job: &Job, slot: &File) -> io::Result<()> {
    job.end_all()?;
    slot.set_len(0)
}

/// The process that outlives a killed wrapper, seen from the wrapper.
#[derive(Debug)]
struct Keeper {
    process: Process,
    /// One more line on it ends the run. It closes when the wrapper is gone.
    wrapper: PipeWriter,
}

impl Keeper {
    /// Returns once the keeper has written the mark, so once it is certain that
    /// it has its handles and watches this process.
    fn start(command: &Command, slot: &File, job: &Job) -> io::Result<Self> {
        let (process, mut wrapper) = mv_win::spawn_apart(command)?;
        match introduce(&process, &mut wrapper, slot, job) {
            Ok(()) => Ok(Self { process, wrapper }),
            Err(error) => {
                // No suite was started, so the keeper can go, and once it is
                // gone, a mark that it wrote too late can go too. It may have
                // ended by itself, so an error of the kill says nothing.
                let _ = process.kill();
                if matches!(process.wait(Some(KEEPER_PATIENCE)), Ok(Some(_))) {
                    let _ = slot.set_len(0);
                }
                Err(error)
            }
        }
    }
}

/// Give the keeper its handles and wait for its mark.
fn introduce(keeper: &Process, wrapper: &mut PipeWriter, slot: &File, job: &Job) -> io::Result<()> {
    let ended = |code: u32| {
        io::Error::other(format!(
            "the slot keeper ended with code {code} before it was ready"
        ))
    };
    if let Err(error) = tell(keeper, wrapper, slot, job) {
        // A keeper that ended is the likely reason, and explains more.
        return Err(match keeper.wait(Some(Duration::from_secs(1))) {
            Ok(Some(code)) => ended(code),
            _ => error,
        });
    }
    let deadline = Instant::now() + KEEPER_PATIENCE;
    while slot.metadata()?.len() != MARK_LEN as u64 {
        if let Some(code) = keeper.wait(Some(KEEPER_POLL))? {
            return Err(ended(code));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the slot keeper was not ready in time",
            ));
        }
    }
    Ok(())
}

fn tell(keeper: &Process, wrapper: &mut PipeWriter, slot: &File, job: &Job) -> io::Result<()> {
    let own = Process::current()?;
    let slot = keeper.give(slot.as_handle())?;
    let job = keeper.give(job.as_handle())?;
    let own = keeper.give(own.as_handle())?;
    wrapper.write_all(format!("{HELLO} {slot} {job} {own}\n").as_bytes())
}

/// The whole work of the keeper process: see [`Slot::start`]. Standard input
/// must be what the wrapper gave it. The program must exit after this returns,
/// because the slot is held until its process has ended.
///
/// An error before the suite was started makes [`Slot::start`] fail. After a
/// later one the mark stays, and the slot is [`TakeSlot::CutOff`].
pub fn keep() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        // The wrapper is gone already, and has started nothing.
        return Ok(());
    }
    let [slot, job, wrapper] = parse_line(&line).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a slot keeper is started only by the program that holds the slot",
        )
    })?;
    let slot = File::from(mv_win::take_given(slot)?);
    let job = Job::from(mv_win::take_given(job)?);
    // An error now, if it is no job, and not when it matters.
    job.active()?;
    let wrapper = Process::try_from(mv_win::take_given(wrapper)?)?;
    write_mark(&slot, mv_win::current_logon_session()?)?;

    let asked = input.read(&mut [0u8; 1]).is_ok_and(|length| length > 0);
    if !asked {
        // The pipe is closed, so the wrapper is ending. But Windows does not
        // promise that its threads are over by now, and one of them could still
        // be putting the suite into the job. After this wait none can.
        wrapper.wait(None)?;
    }
    settle(&job, &slot)
}

/// The handle numbers in the wrapper's line: slot, job, wrapper.
fn parse_line(line: &str) -> Option<[usize; 3]> {
    let mut words = line.strip_suffix('\n')?.split(' ');
    if words.next()? != HELLO {
        return None;
    }
    let slot = words.next()?.parse().ok()?;
    let job = words.next()?.parse().ok()?;
    let wrapper = words.next()?.parse().ok()?;
    words.next().is_none().then_some([slot, job, wrapper])
}

fn write_mark(mut slot: &File, session: u64) -> io::Result<()> {
    slot.seek(SeekFrom::Start(0))?;
    slot.write_all(format!("{session:016x}\n").as_bytes())
}

/// The start of the slot file, which is empty if there is no mark.
fn read_mark(slot: &File) -> io::Result<Vec<u8>> {
    let mut text = [0u8; MARK_LEN + 1];
    let length = slot.seek_read(&mut text, 0)?;
    Ok(text[..length].to_vec())
}

/// Whether a suite that left this mark may still have a process. A process gets
/// the logon session of the one that starts it, so the suite ran in the one of
/// the mark, and a session ends only when the last process that uses it is gone.
/// A mark that cannot be read counts as alive.
fn may_be_alive(mark: &[u8]) -> io::Result<bool> {
    if mark.is_empty() {
        return Ok(false);
    }
    match parse_mark(mark) {
        Some(session) => mv_win::logon_session_exists(session),
        None => Ok(true),
    }
}

fn parse_mark(mark: &[u8]) -> Option<u64> {
    let digits = mark.strip_suffix(b"\n")?;
    let plain = digits.len() == MARK_LEN - 1 && digits.iter().all(u8::is_ascii_hexdigit);
    if !plain {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// Also when the file's present user is only being asked to share it (an oplock),
/// which a look does not wait for.
fn is_held(error: &io::Error) -> bool {
    error.raw_os_error() == Some(SHARING_VIOLATION) || error.kind() == io::ErrorKind::WouldBlock
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Fails if a slot is looked at, created or removed by the path of its folder
    /// instead of in the folder that is held: another folder, or a junction to
    /// one, has that path by then, with a free slot in it.
    #[test]
    fn a_slot_is_found_in_the_held_folder_whatever_has_its_path() {
        for link in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (slots, moved) = (dir.path().join("slots"), dir.path().join("moved"));
            let outside = dir.path().join("outside");
            fs::create_dir(&slots).unwrap();
            fs::create_dir(&outside).unwrap();
            fs::write(slots.join("cut-off"), "damaged").unwrap();
            let folder = Folder::open(&slots).unwrap();
            fs::rename(&slots, &moved).unwrap();
            if link {
                // Relative names, so the temporary path never needs cmd quoting.
                let output = Command::new("cmd.exe")
                    .args(["/D", "/C", "mklink", "/J", "slots", "outside"])
                    .current_dir(dir.path())
                    .output()
                    .unwrap();
                assert!(output.status.success(), "mklink failed: {output:?}");
            } else {
                fs::create_dir(&slots).unwrap();
            }

            let state = slot_state(&folder, "cut-off").unwrap();
            assert_eq!(state, SlotState::CutOff);
            let cut_off = Slot::try_take(&folder, "cut-off").unwrap();
            assert!(matches!(cut_off, TakeSlot::CutOff), "{cut_off:?}");
            for keep in [false, true] {
                assert_eq!(slot_state(&folder, "new").unwrap(), SlotState::Free);
                let TakeSlot::Taken(slot) = Slot::try_take(&folder, "new").unwrap() else {
                    panic!("a missing slot was not given out");
                };
                assert_eq!(slot_state(&folder, "new").unwrap(), SlotState::Held);
                assert!(moved.join("new").exists());
                if keep {
                    drop(slot);
                } else {
                    slot.abandon().unwrap();
                }
                assert_eq!(moved.join("new").exists(), keep);
            }
            for elsewhere in [&slots, &outside] {
                assert_eq!(fs::read_dir(elsewhere).unwrap().count(), 0);
            }
        }
    }

    /// Fails if giving back a slot whose file was there before removes the file.
    #[test]
    fn an_older_slot_file_survives_an_abandoned_attempt() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("slot"), "").unwrap();
        let folder = Folder::open(dir.path()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        // A virus scanner may have the new file open for a moment.
        let slot = loop {
            match Slot::try_take(&folder, "slot").unwrap() {
                TakeSlot::Taken(slot) => break slot,
                other => assert!(Instant::now() < deadline, "{other:?}"),
            }
        };
        slot.abandon().unwrap();
        assert!(dir.path().join("slot").exists());
    }

    /// Fails if a line of another version, a cut one or a longer one gives
    /// handle numbers.
    #[test]
    fn only_a_whole_line_of_this_version_is_accepted() {
        assert_eq!(
            parse_line("multiverse-slot-1 12 345 6\n"),
            Some([12, 345, 6])
        );
        for line in [
            "",
            "\n",
            "multiverse-slot-1 12 345 6",
            "multiverse-slot-1 12 345\n",
            "multiverse-slot-1 12 345 6 7\n",
            "multiverse-slot-1 12 -1 6\n",
            "multiverse-slot-2 12 345 6\n",
        ] {
            assert_eq!(parse_line(line), None, "{line:?}");
        }
    }

    /// Fails if a mark is written in a form that is not read back, or if a
    /// damaged one counts as no mark, which would free a slot without proof.
    #[test]
    fn a_damaged_mark_counts_as_alive() {
        let file = tempfile::tempfile().unwrap();
        assert!(!may_be_alive(&read_mark(&file).unwrap()).unwrap());
        write_mark(&file, 0x1234_5678_9abc).unwrap();
        let mark = read_mark(&file).unwrap();
        assert_eq!(mark.len(), MARK_LEN);
        assert_eq!(parse_mark(&mark), Some(0x1234_5678_9abc));
        for damaged in [
            &b"\n"[..],
            b"0",
            b"ffffffffffffffff",
            b"fffffffffffffff\n",
            b"+fffffffffffffff\n",
            b"ffffffffffffffff\nx",
            b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        ] {
            assert!(may_be_alive(damaged).unwrap(), "{damaged:?}");
        }
        assert!(!may_be_alive(b"ffffffffffffffff\n").unwrap());
    }
}

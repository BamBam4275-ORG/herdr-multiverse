//! What the lane store does on Windows today. The Unix tests are in the parent
//! module.

use super::*;
use crate::testing::{assert_mode, link, unlink, TempRepo};
use std::sync::atomic::Ordering;

/// Fails if a lane that git registered is not found again because git prints
/// its path with other separators, if a project path with `\\?\` is another
/// project, or if a refused removal moves or deletes anything.
#[test]
fn a_new_lane_is_registered_and_its_removal_is_refused_untouched() {
    let repo = TempRepo::new();
    let store = Worktrees::new(fs::canonicalize(&repo.0).unwrap()).unwrap();
    let lane = store.create("20260101-builder-aaaaaa", "HEAD").unwrap();
    assert!(lane.path.join("README.md").is_file());
    store.registered(&lane).unwrap();

    let state = lane.path.join(".multiverse");
    private_dir(&state).unwrap();
    fs::write(state.join("note"), "kept").unwrap();
    let error = store
        .remove_lane(&lane, false, false, false, &[])
        .unwrap_err();
    assert!(
        error.to_string().contains("not supported on Windows yet"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(state.join("note")).unwrap(), "kept");
    assert!(!repo.0.join(".multiverse/worktree-state").exists());
    store.registered(&lane).unwrap();
}

/// Fails if a lane is ever taken for free of processes, which nothing here can
/// know.
#[test]
fn no_lane_is_known_to_be_free_of_processes() {
    let error = host_lane_cwd_pids(Path::new("C:/lane")).unwrap_err();
    assert!(error.to_string().contains("unsupported"), "{error}");
}

/// Fails if one of these is open to others, or if the overlay replaces a file.
#[test]
fn what_the_lane_store_writes_is_private() {
    let dir = mv_core::test_support::private_tempdir();
    ensure_state_dir(dir.path()).unwrap();
    let state = dir.path().join(".multiverse");
    assert_mode(&state, 0o700);
    assert_mode(&state.join(".gitignore"), 0o600);

    let held = lock(dir.path()).unwrap();
    let path = state.join("worktrees.lock");
    assert_mode(&path, 0o600);
    assert_eq!(
        fs::read_to_string(&path).unwrap().trim(),
        std::process::id().to_string()
    );
    drop(held);
    assert_eq!(fs::read_to_string(&path).unwrap(), "");

    let overlay = platform::gitleaks_overlay_dir().unwrap();
    write_gitleaks_overlay(overlay.path(), b"first").unwrap();
    let config = overlay.path().join("config.toml");
    assert_mode(overlay.path(), 0o700);
    assert_mode(&config, 0o600);
    write_gitleaks_overlay(overlay.path(), b"second").unwrap_err();
    assert_eq!(fs::read(&config).unwrap(), b"first");
}

/// Fails if a record with a second name, a junction or a folder is read.
#[test]
fn only_a_plain_file_with_one_name_is_read() {
    let dir = mv_core::test_support::private_tempdir();
    let root = dir.path();
    fs::write(root.join("record"), "text").unwrap();
    let read = |name: &str| read_regular(root, Path::new(name));
    assert_eq!(read("record").unwrap(), "text");
    link(&root.join("record"), &root.join("junction"));
    read("junction").unwrap_err();
    fs::create_dir(root.join("folder")).unwrap();
    read("folder").unwrap_err();
    fs::hard_link(root.join("record"), root.join("second")).unwrap();
    read("record").unwrap_err();
    fs::remove_file(root.join("second")).unwrap();
    assert_eq!(read("record").unwrap(), "text");
}

/// Fails if an append is not seen, if it costs a decode of the whole log, or if
/// a replaced log is taken for the old one.
#[test]
fn the_routing_log_memo_notices_appends_and_replacement() {
    let dir = mv_core::test_support::private_tempdir();
    let log = dir.path().join(".multiverse").join("routing.log");
    fs::create_dir(log.parent().unwrap()).unwrap();
    let line = |task: &str| {
        format!(
            "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask={task}\tbranch=multiverse/{task}\n"
        )
    };
    let memo = RoutingLogMemo::default();
    let check = |full_decodes: usize| {
        let fresh = RoutingLogFacts::decode(&fs::read_to_string(&log).unwrap());
        memo.read(dir.path(), |facts| assert_eq!(facts, &fresh))
            .unwrap()
            .unwrap();
        assert_eq!(memo.full_decodes.load(Ordering::Relaxed), full_decodes);
    };
    fs::write(&log, line("a")).unwrap();
    check(1);
    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(line("b").as_bytes()).unwrap();
    drop(file);
    check(1);
    fs::write(
        log.with_extension("new"),
        line("c") + &line("d") + &line("e"),
    )
    .unwrap();
    fs::rename(log.with_extension("new"), &log).unwrap();
    check(2);
}

/// Fails if pruning reaches through a junction, or leaves the given root.
#[test]
fn pruning_removes_a_junction_but_not_what_it_leads_to() {
    let dir = mv_core::test_support::private_tempdir();
    let outside = mv_core::test_support::private_tempdir();
    fs::write(outside.path().join("kept"), "outside").unwrap();
    let cache = dir.path().join("task").join("cache");
    fs::create_dir_all(cache.join("deep")).unwrap();
    fs::write(cache.join("deep").join("file"), "x").unwrap();
    link(outside.path(), &cache.join("junction"));
    link(outside.path(), &dir.path().join("way"));

    deep_prune_remove(&outside.path().join("kept"), dir.path()).unwrap_err();
    deep_prune_remove(&dir.path().join("way").join("kept"), dir.path()).unwrap_err();
    deep_prune_remove(&cache, dir.path()).unwrap();
    assert!(!cache.exists());
    assert!(dir.path().join("task").is_dir());
    assert_eq!(
        fs::read_to_string(outside.path().join("kept")).unwrap(),
        "outside"
    );
    unlink(&dir.path().join("way"));
}

/// Fails if a rescue follows a junction that takes the place of its source
/// before the opening, or reads something else after it.
#[test]
fn a_rescue_source_swapped_for_a_junction_is_never_followed() {
    for window in [RaceWindow::BeforeOpen, RaceWindow::AfterOpen] {
        let dir = mv_core::test_support::private_tempdir();
        let src = dir.path().join("result.md");
        fs::write(&src, "mine").unwrap();
        let (path, moved) = (src.clone(), dir.path().join("moved"));
        let swap = move || {
            fs::rename(&path, &moved).unwrap();
            link(moved.parent().unwrap(), &path);
        };
        RACE_SWAP.with(|slot| {
            *slot.borrow_mut() = Some(RaceSwap {
                window,
                path: src.clone(),
                swap: Box::new(swap),
            });
        });
        let opened = open_rescue_source(&src);
        assert!(RACE_SWAP.with(|slot| slot.borrow_mut().take()).is_none());
        if window == RaceWindow::BeforeOpen {
            let error = opened.unwrap_err();
            assert!(error.to_string().contains("symlink"), "{error}");
        } else {
            assert_eq!(read_opened(opened.unwrap(), 100).unwrap(), "mine");
        }
        unlink(&src);
    }
}

/// Fails if git cannot be asked about a repository found in a lane, or if a
/// junction in its place is judged as if it were the repository.
#[test]
fn a_nested_repository_with_unsaved_work_is_found() {
    let repo = TempRepo::new();
    let nested = TempRepo::new();
    let judge = |path: &Path| {
        repository_work(
            &repo.0,
            RepositoryKind::Checkout,
            path,
            &mut BTreeSet::new(),
        )
    };
    fs::write(nested.0.join("new"), "x").unwrap();
    let work = judge(&nested.0).unwrap();
    assert!(
        work.iter().any(|entry| entry.contains("uncommitted")),
        "{work:?}"
    );
    let alias = repo.0.join("alias");
    link(&nested.0, &alias);
    let error = judge(&alias).unwrap_err();
    assert!(error.to_string().contains("is a symlink"), "{error}");
    unlink(&alias);
}

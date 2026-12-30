//! Guarded multi-file writes and recursive deletion on Windows, through the
//! public functions only. These tests run in the Windows MSVC mv-core/mv-win
//! job. What needs a moment between a check and its use is tested beside the
//! code.
//!
//! Hosted CI runs elevated on NTFS. That shows nothing about a user who may not
//! change a folder's access list, nor about symlinks without the privilege for
//! them. Being elevated does not get around sharing, a current folder or the
//! read-only attribute, so those tests mean the same there. No test makes a
//! cloud placeholder, which needs a sync provider.
#![cfg(windows)]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{symlink_dir, symlink_file, OpenOptionsExt};
use std::os::windows::io::AsHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use mv_core::atomic::{remove_dir_tree_nofollow, write_atomic_files_nofollow};
use mv_win::{access_facts, open_for_access_query, AccessFacts, Owner};

/// The functions give up after a second. Far more than that means they do not.
const BOUND: Duration = Duration::from_secs(15);
/// FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
const NO_DELETE_SHARING: u32 = 3;

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn run(folder: &Path, program: &str, args: &[&str]) -> String {
    // Relative names, so the temporary path never needs cmd quoting.
    let output = Command::new(program)
        .args(args)
        .current_dir(folder)
        .output()
        .unwrap();
    assert!(output.status.success(), "{program} failed: {output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn junction(root: &Path, name: &str, target: &str) {
    run(root, "cmd.exe", &["/D", "/C", "mklink", "/J", name, target]);
}

/// The whole access list as Windows prints it.
fn access_list(root: &Path, name: &str) -> String {
    run(root, "icacls", &[name])
}

/// Everyone gets full access to `name` and to what is created in it with
/// defaults. S-1-1-0 is Everyone, whose name depends on the system's language.
fn loosen(root: &Path, name: &str) {
    run(root, "icacls", &[name, "/grant", "*S-1-1-0:(OI)(CI)F"]);
}

fn facts(path: &Path) -> AccessFacts {
    access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap()
}

const MINE: AccessFacts = AccessFacts {
    owner: Owner::CurrentUser,
    private: true,
};

/// A folder `outside` in `root` with a marker file, to which links are planted.
fn outside(root: &Path) {
    fs::create_dir_all(root.join("outside/sub")).unwrap();
    fs::write(root.join("outside/marker"), "marker").unwrap();
    fs::write(root.join("outside/sub/marker"), "marker").unwrap();
}

fn assert_outside_is_untouched(root: &Path) {
    assert_eq!(names(&root.join("outside")), ["marker", "sub"]);
    assert_eq!(names(&root.join("outside/sub")), ["marker"]);
    for name in ["outside/marker", "outside/sub/marker"] {
        assert_eq!(fs::read(root.join(name)).unwrap(), b"marker");
    }
}

/// Every kind of link that can stand for a folder, planted by name.
const FOLDER_LINKS: [fn(&Path, &str); 2] = [
    |root, name| junction(root, name, "outside"),
    |root, name| symlink_dir(root.join("outside"), root.join(name)).unwrap(),
];

/// Fails if a missing folder is not created or is created with defaults, which
/// take over the grant to everyone from the folder above, or if a folder that
/// existed above the final one is changed.
#[test]
fn a_batch_creates_private_folders_and_leaves_the_ones_above_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("above")).unwrap();
    loosen(root, "above");
    fs::write(root.join("above/plain"), "x").unwrap();
    assert!(!facts(&root.join("above/plain")).private);
    let before = access_list(root, "above");

    let folder = root.join("above/state/guard");
    write_atomic_files_nofollow(&folder, &[("one", b"1", 0o700), ("two", b"2", 0o600)]).unwrap();
    assert_eq!(fs::read(folder.join("one")).unwrap(), b"1");
    assert_eq!(fs::read(folder.join("two")).unwrap(), b"2");
    assert_eq!(names(&folder), ["one", "two"]);
    for path in [
        root.join("above/state"),
        folder.clone(),
        folder.join("one"),
        folder.join("two"),
    ] {
        assert_eq!(facts(&path), MINE, "{path:?}");
    }
    assert_eq!(access_list(root, "above"), before);

    // An empty batch makes the folder too, as on Unix.
    write_atomic_files_nofollow(&root.join("above/empty"), &[]).unwrap();
    assert_eq!(facts(&root.join("above/empty")), MINE);
}

/// Fails if an existing loose folder stays loose, if the folder above it is
/// changed, or if the files in it can no longer be used. A junction in the
/// folder settles how far Windows carries the new list: it fails if that
/// reaches what the junction points to.
#[test]
fn an_existing_final_folder_becomes_private_and_nothing_outside_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    loosen(root, ".");
    outside(root);
    fs::create_dir(root.join("guard")).unwrap();
    fs::write(root.join("guard/old"), "old").unwrap();
    junction(root, r"guard\link", "outside");
    assert!(!facts(&root.join("guard")).private);
    let watched = [".", "outside", r"outside\marker", r"outside\sub"];
    let before = watched.map(|name| access_list(root, name));

    write_atomic_files_nofollow(&root.join("guard"), &[("tool", b"new", 0o600)]).unwrap();
    assert!(facts(&root.join("guard")).private);
    assert_eq!(facts(&root.join("guard/tool")), MINE);
    assert_eq!(fs::read(root.join("guard/old")).unwrap(), b"old");
    assert_eq!(watched.map(|name| access_list(root, name)), before);
    assert_outside_is_untouched(root);
}

/// Fails if one mode in the batch is refused only after something was created,
/// or if a name or a folder that is not plain gets that far.
#[test]
fn a_batch_with_a_bad_argument_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let folder = root.join("missing");
    let error = write_atomic_files_nofollow(&folder, &[("a", b"x", 0o600), ("b", b"x", 0o755)])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("0755"), "{error}");
    for name in [
        "", ".", "..", "../a", r"..\a", r"\a", "a/b", "a:b", "NUL", "a.",
    ] {
        let error =
            write_atomic_files_nofollow(&folder, &[("a", b"x", 0o600), (name, b"x", 0o600)])
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name:?}");
    }
    let mut folders: Vec<PathBuf> = [
        "",
        "missing",
        r"C:missing",
        r"\missing",
        r"C:\",
        r"\\server\share\missing",
        r"\\.\C:\missing",
    ]
    .map(PathBuf::from)
    .to_vec();
    folders.extend(["missing/../other", "missing/a:b", "missing/NUL"].map(|name| root.join(name)));
    for folder in folders {
        let error = write_atomic_files_nofollow(&folder, &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{folder:?}");
    }
    assert!(names(root).is_empty());
}

/// Fails if a link is followed at any depth of the path, or if a folder is
/// created behind it. The rest of the path exists there, so that following the
/// link would work.
#[test]
fn a_batch_refuses_a_link_at_every_depth() {
    for plant in FOLDER_LINKS {
        for linked in ["a", r"a\b", r"a\b\c"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            outside(root);
            fs::create_dir_all(root.join(linked).parent().unwrap()).unwrap();
            plant(root, linked);
            for below in ["", "sub", "new"] {
                let folder = root.join(linked).join(below);
                let error =
                    write_atomic_files_nofollow(&folder, &[("marker", b"x", 0o600)]).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
                assert!(error.to_string().contains("reparse point"), "{error}");
            }
            assert_outside_is_untouched(root);
        }
    }
}

/// Fails if a link under a file's name is followed, if a read-only file stops
/// the batch, or if a folder is replaced.
#[test]
fn a_batch_replaces_a_file_link_and_a_read_only_file_but_no_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    outside(root);
    fs::create_dir_all(root.join("guard/folder")).unwrap();
    symlink_file(root.join("outside/marker"), root.join("guard/link")).unwrap();
    read_only(&root.join("guard/fixed"));
    let guard = root.join("guard");
    write_atomic_files_nofollow(&guard, &[("link", b"new", 0o600), ("fixed", b"new", 0o600)])
        .unwrap();
    for name in ["link", "fixed"] {
        assert!(fs::symlink_metadata(guard.join(name)).unwrap().is_file());
        assert_eq!(fs::read(guard.join(name)).unwrap(), b"new");
    }
    let error = write_atomic_files_nofollow(&guard, &[("folder", b"new", 0o600)]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::IsADirectory, "{error}");
    assert_eq!(names(&guard), ["fixed", "folder", "link"]);
    assert_outside_is_untouched(root);
}

fn read_only(path: &Path) {
    fs::write(path, "read-only").unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

/// Fails if any ordinary or unusual entry stops the delete or stays, if only
/// the first buffer of a listing is handled, or if a neighbour is touched. The
/// names with a trailing dot or space and `NUL` can only be made with a `\\?\`
/// path. They are deleted, not refused.
#[test]
fn a_whole_tree_is_removed_with_every_kind_of_name() {
    let dir = tempfile::tempdir().unwrap();
    // The `\\?\` form.
    let root = dir.path().canonicalize().unwrap();
    let tree = root.join("tree");
    fs::create_dir_all(tree.join("empty")).unwrap();
    fs::create_dir_all(tree.join("many/deeper")).unwrap();
    fs::write(root.join("same"), "neighbour").unwrap();
    for index in 0..1500 {
        let name = format!("{index:04}-{}", "long-name-".repeat(5));
        fs::write(tree.join("many").join(name), "x").unwrap();
    }
    for name in ["same.", "space ", "NUL", "résumé 文 🦀", ".hidden"] {
        fs::write(tree.join(name), "x").unwrap();
    }
    fs::write(tree.join(OsString::from_wide(&[0xd800])), "x").unwrap();
    fs::create_dir(tree.join("folder.")).unwrap();
    fs::write(tree.join("folder./child."), "x").unwrap();
    read_only(&tree.join("many/deeper/fixed"));

    // Plain and `\\?\` paths mean the same.
    let plain = root.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
    assert!(remove_dir_tree_nofollow(&tree, Path::new(plain)).unwrap());
    assert_eq!(names(&root), ["same"]);
    assert_eq!(fs::read(root.join("same")).unwrap(), b"neighbour");
    assert!(!remove_dir_tree_nofollow(&tree, &root).unwrap());
}

/// Fails if empty parents stay, if a parent with something in it goes, if the
/// root goes, or if a missing folder is an error or removes its parents.
#[test]
fn empty_parents_go_up_to_the_root_or_the_first_with_something_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir_all(root.join("a/b/tree/x")).unwrap();
    assert!(!remove_dir_tree_nofollow(&root.join("a/b/missing"), &root).unwrap());
    assert!(!remove_dir_tree_nofollow(&root.join("a/none/tree"), &root).unwrap());
    assert!(root.join("a/b/tree/x").is_dir());

    assert!(remove_dir_tree_nofollow(&root.join("a/b/tree"), &root).unwrap());
    assert!(names(&root).is_empty());
    assert!(root.is_dir());

    fs::create_dir_all(root.join("a/b/tree/x")).unwrap();
    fs::write(root.join("a/keep"), "keep").unwrap();
    assert!(remove_dir_tree_nofollow(&root.join("a/b/tree"), &root).unwrap());
    assert_eq!(names(&root.join("a")), ["keep"]);
}

/// Fails if a path that is not strictly below the root, or not a plain local
/// one, is taken as if it were. Each would delete something that exists.
#[test]
fn a_delete_with_a_bad_argument_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let root = base.join("root");
    fs::create_dir_all(root.join("tree/x")).unwrap();
    fs::create_dir_all(base.join("root-2/tree")).unwrap();
    let with = |path: &Path, text: &str| {
        let mut path = path.as_os_str().to_owned();
        path.push(text);
        PathBuf::from(path)
    };
    let cases = [
        (root.clone(), root.clone()),
        (base.to_owned(), root.clone()),
        (base.join("root-2/tree"), root.clone()),
        (root.join("../root-2/tree"), root.clone()),
        (root.join("tree/.."), root.clone()),
        (with(&root, r"\tree."), root.clone()),
        (with(&root, r"\tree:stream"), root.clone()),
        (with(&root, r"\NUL"), root.clone()),
        // The same folder, but not spelled alike.
        (base.join("ROOT/tree"), root.clone()),
        (PathBuf::from("root/tree"), PathBuf::from("root")),
        (PathBuf::from(r"C:root\tree"), PathBuf::from(r"C:root")),
        (PathBuf::from(r"\root\tree"), PathBuf::from(r"\root")),
        (
            PathBuf::from(r"\\server\share\tree"),
            PathBuf::from(r"\\server\share"),
        ),
        (PathBuf::from(r"D:\root\tree"), PathBuf::from(r"C:\root")),
        (PathBuf::new(), PathBuf::new()),
    ];
    for (path, root) in cases {
        let error = remove_dir_tree_nofollow(&path, &root).unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidInput,
            "{path:?} below {root:?}: {error}"
        );
    }
    assert!(root.join("tree/x").is_dir());
    assert!(base.join("root-2/tree").is_dir());

    // A file in the place of the folder is an error too, and stays.
    fs::write(root.join("file"), "keep").unwrap();
    remove_dir_tree_nofollow(&root.join("file"), &root).unwrap_err();
    assert_eq!(fs::read(root.join("file")).unwrap(), b"keep");
}

/// Fails if a junction or a folder link is followed or removed: above the root,
/// as the root, between the root and the tree, as the tree, and at each depth
/// inside it. A link inside the tree must stop the whole delete.
#[test]
fn a_delete_stops_at_a_folder_link_at_every_depth() {
    for plant in FOLDER_LINKS {
        for linked in ["a", r"a\root", r"a\root\b", r"a\root\b\tree"] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path();
            // Behind the link the rest of the path exists.
            fs::create_dir_all(base.join("outside/root/b/tree")).unwrap();
            fs::create_dir_all(base.join("outside/b/tree")).unwrap();
            fs::create_dir_all(base.join("outside/tree")).unwrap();
            fs::write(base.join("outside/marker"), "marker").unwrap();
            fs::create_dir_all(base.join(linked).parent().unwrap()).unwrap();
            plant(base, linked);
            let root = base.join(r"a\root");
            let error = remove_dir_tree_nofollow(&root.join(r"b\tree"), &root).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            assert!(error.to_string().contains("reparse point"), "{error}");
            assert_eq!(
                names(&base.join("outside")),
                ["b", "marker", "root", "tree"],
                "{linked}"
            );
            for kept in ["outside/root/b/tree", "outside/b/tree"] {
                assert!(base.join(kept).is_dir(), "{linked}: {kept}");
            }
            assert_eq!(fs::read(base.join("outside/marker")).unwrap(), b"marker");
            assert_eq!(
                fs::read(base.join(linked).join("marker")).unwrap(),
                b"marker"
            );
        }
        for linked in [r"tree\link", r"tree\x\link", r"tree\x\y\link"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            outside(root);
            fs::create_dir_all(root.join("tree/x/y")).unwrap();
            plant(root, linked);
            let error = remove_dir_tree_nofollow(&root.join("tree"), root).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            assert!(error.to_string().contains("reparse point"), "{error}");
            assert!(error.to_string().contains("\"link\""), "{error}");
            assert_outside_is_untouched(root);
            assert_eq!(
                fs::read(root.join(linked).join("marker")).unwrap(),
                b"marker"
            );
        }
    }
}

/// Fails if a link to a file, dangling or not, is removed or followed. A second
/// hard link is no such link: the name in the tree goes, as on Unix, and the
/// file stays under its other name.
#[test]
fn a_delete_stops_at_a_file_link_and_keeps_a_hard_linked_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    outside(root);
    for target in ["outside/marker", "nowhere"] {
        fs::create_dir_all(root.join("tree/x")).unwrap();
        symlink_file(root.join(target), root.join("tree/x/link")).unwrap();
        let error = remove_dir_tree_nofollow(&root.join("tree"), root).unwrap_err();
        assert!(error.to_string().contains("reparse point"), "{error}");
        assert!(fs::symlink_metadata(root.join("tree/x/link"))
            .unwrap()
            .is_symlink());
        fs::remove_file(root.join("tree/x/link")).unwrap();
    }
    fs::hard_link(root.join("outside/marker"), root.join("tree/x/second")).unwrap();
    assert!(remove_dir_tree_nofollow(&root.join("tree"), root).unwrap());
    assert_eq!(names(root), ["outside"]);
    assert_outside_is_untouched(root);
}

/// Fails if deletion is the ordinary kind: the name, and with it the folder,
/// would then stay for as long as the reader has the file open.
#[test]
fn a_file_open_with_delete_sharing_does_not_stop_a_delete() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/file"), "old").unwrap();
    let mut reader = File::open(root.join("tree/file")).unwrap();
    assert!(remove_dir_tree_nofollow(&root.join("tree"), root).unwrap());
    assert!(names(root).is_empty());
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "old");
}

fn open_without_delete_sharing(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .share_mode(NO_DELETE_SHARING)
        .open(path)
        .unwrap()
}

/// Fails if such a file is an error at once or never, if the error does not
/// name it, or if the same delete does not work once the file is closed.
#[test]
fn a_file_open_without_delete_sharing_is_an_error_after_a_bounded_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("tree/x")).unwrap();
    fs::write(root.join("tree/x/held"), "held").unwrap();
    let reader = open_without_delete_sharing(&root.join("tree/x/held"));
    let started = Instant::now();
    let error = remove_dir_tree_nofollow(&root.join("tree"), root).unwrap_err();
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(1), "{waited:?}");
    assert!(waited < BOUND, "{waited:?}");
    assert_eq!(error.kind(), io::ErrorKind::ResourceBusy, "{error}");
    assert!(error.to_string().contains("\"held\""), "{error}");
    assert_eq!(fs::read(root.join("tree/x/held")).unwrap(), b"held");

    // Without a retry this fails: the reader lets go well within the second.
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(reader);
    });
    assert!(remove_dir_tree_nofollow(&root.join("tree"), root).unwrap());
    release.join().unwrap();
    assert!(names(root).is_empty());
}

/// A process whose current folder is `folder`, until it is dropped.
struct Inside(Child);

impl Inside {
    fn new(folder: &Path) -> Self {
        // It waits for a key, which never comes, or for the pipe to close.
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/C", "echo ready&pause"])
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        Self(child)
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Settles what a caller sees when a folder is a process's current folder. As
/// the tree itself, it fails if anything in it is removed. As an empty parent,
/// it fails if the error hides that the tree is gone. As a parent that stays
/// anyway, it must not matter.
#[test]
fn a_current_folder_cannot_be_removed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tree = root.join("parent/tree");
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("file"), "keep").unwrap();
    {
        let _inside = Inside::new(&tree);
        let error = remove_dir_tree_nofollow(&tree, root).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ResourceBusy, "{error}");
        assert!(error.to_string().contains("current folder"), "{error}");
        assert_eq!(fs::read(tree.join("file")).unwrap(), b"keep");
    }
    {
        let _inside = Inside::new(&root.join("parent"));
        let error = remove_dir_tree_nofollow(&tree, root).unwrap_err();
        assert!(error.to_string().contains("the tree is removed"), "{error}");
        assert!(names(&root.join("parent")).is_empty());

        fs::create_dir(&tree).unwrap();
        fs::write(root.join("parent/keep"), "keep").unwrap();
        assert!(remove_dir_tree_nofollow(&tree, root).unwrap());
        assert_eq!(names(&root.join("parent")), ["keep"]);
    }
}

/// Fails if a path is cut or refused at 260 characters, or if the depth of a
/// tree is limited. The batch writes at the far end first.
#[test]
fn a_deep_tree_and_a_long_path_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut deepest = root.join("tree");
    for _ in 0..120 {
        deepest.push("a-folder");
    }
    assert!(deepest.as_os_str().len() > 1000);
    write_atomic_files_nofollow(&deepest, &[("file", b"deep", 0o600)]).unwrap();
    assert_eq!(fs::read(deepest.join("file")).unwrap(), b"deep");
    write_atomic_files_nofollow(&deepest, &[("file", b"again", 0o600)]).unwrap();
    assert_eq!(fs::read(deepest.join("file")).unwrap(), b"again");

    // The far end alone, with all its empty parents, then a whole deep tree.
    assert!(remove_dir_tree_nofollow(&deepest, root).unwrap());
    assert!(names(root).is_empty());
    write_atomic_files_nofollow(&deepest, &[("file", b"deep", 0o600)]).unwrap();
    assert!(remove_dir_tree_nofollow(&root.join("tree"), root).unwrap());
    assert!(names(root).is_empty());
}

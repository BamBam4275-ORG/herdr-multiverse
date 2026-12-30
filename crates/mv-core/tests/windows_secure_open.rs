//! No-reparse reading through directory handles. These tests run in the
//! Windows MSVC mv-core/mv-win job, including --all-features.
#![cfg(windows)]

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;

use mv_core::{atomic, secure_open};

fn error<T>(result: io::Result<T>) -> io::Error {
    match result {
        Ok(_) => panic!("unsafe path was accepted"),
        Err(error) => error,
    }
}

fn text(root: &Path, path: &str) -> String {
    let mut reader = secure_open::open_regular(root, Path::new(path), "test").unwrap();
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    text
}

fn junction(root: &Path, name: &str, target: &str) {
    // All arguments are fixed test names, relative to a temporary folder.
    // mklink /J uses a mount-point reparse buffer and needs no symlink privilege.
    let output = Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J", name, target])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "mklink failed: {output:?}");
}

/// Fails if either ordinary C:\ paths or canonicalize's \\?\C:\ paths are
/// rejected, if a component loses its parent handle, or if the read is empty.
#[test]
fn reads_plain_files_with_drive_and_verbatim_roots() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/file"), "hello\n").unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let plain = canonical.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
    assert_eq!(text(&canonical, "sub/file"), "hello\n");
    assert_eq!(text(Path::new(plain), r"sub\file"), "hello\n");
}

/// Fails if checks cover only the relative path: the planted junction is
/// tested above the supplied root, as the root, at both intermediate depths,
/// and in the final position. The marker proves that each junction works.
#[test]
fn refuses_junctions_above_root_at_root_and_at_every_relative_depth() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("target/sub/deep")).unwrap();
    fs::write(root.join("target/sub/deep/file"), "outside marker").unwrap();
    junction(root, "alias", "target");
    assert_eq!(
        fs::read(root.join("alias/sub/deep/file")).unwrap(),
        b"outside marker"
    );
    for (base, relative) in [
        (root.join("alias/sub"), "deep/file"),
        (root.join("alias"), "sub/deep/file"),
        (root.to_owned(), "alias/sub/deep/file"),
        (root.join("target"), "sub/alias/file"),
        (root.to_owned(), "alias"),
    ] {
        if relative == "sub/alias/file" {
            junction(root, r"target\sub\alias", r"target\sub\deep");
        }
        let refused = error(secure_open::open_regular(
            &base,
            Path::new(relative),
            "test",
        ));
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "{base:?}/{relative}: {refused}"
        );
        assert!(refused.to_string().contains("test"), "{refused}");
    }
    assert_eq!(
        fs::read(root.join("target/sub/deep/file")).unwrap(),
        b"outside marker"
    );
}

/// Fails if a file symlink, a directory symlink, or a dangling symlink is
/// followed. Creation requires Developer Mode or privilege; it fails visibly
/// without either. Hosted elevated CI cannot prove creation works unprivileged.
#[test]
fn refuses_file_directory_and_dangling_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("target")).unwrap();
    fs::write(dir.path().join("target/file"), "outside").unwrap();
    std::os::windows::fs::symlink_file(
        dir.path().join("target/file"),
        dir.path().join("file-link"),
    )
    .unwrap();
    std::os::windows::fs::symlink_dir(dir.path().join("target"), dir.path().join("dir-link"))
        .unwrap();
    std::os::windows::fs::symlink_file(dir.path().join("absent"), dir.path().join("dangling"))
        .unwrap();
    for name in ["file-link", "dir-link/file", "dangling"] {
        let refused = error(secure_open::open_regular(
            dir.path(),
            Path::new(name),
            "test",
        ));
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "{name}: {refused}"
        );
    }
}

/// Fails if the link count is skipped or queried by a name other than the
/// opened handle. Both names are refused; the original bytes stay unchanged.
#[test]
fn refuses_a_second_hard_link() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("original"), "keep").unwrap();
    fs::hard_link(dir.path().join("original"), dir.path().join("second")).unwrap();
    for name in ["original", "second"] {
        let refused = error(secure_open::open_regular(
            dir.path(),
            Path::new(name),
            "test",
        ));
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(refused.to_string(), "refusing a hard-linked file");
        assert_eq!(
            error(atomic::open_owned_regular(&dir.path().join(name))).kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    assert_eq!(fs::read(dir.path().join("original")).unwrap(), b"keep");
}

/// Fails if the NT namespace gets an unchecked stream/device/dot name. This
/// checks the actual open surface too, not just the portable text validator.
#[test]
fn refuses_ambiguous_names_in_the_root_and_relative_path() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a"), "keep").unwrap();
    for name in [
        "a:b", "NUL", "nul.txt", "a.", "a ", "a\0b", "a?", ".", "..", "./a", "a/../a", "",
    ] {
        assert_eq!(
            error(secure_open::open_regular(
                dir.path(),
                Path::new(name),
                "test"
            ))
            .kind(),
            io::ErrorKind::InvalidInput,
            "{name:?}"
        );
        if !matches!(name, "" | "a/../a") {
            let mut bad_root = dir.path().as_os_str().to_owned();
            bad_root.push("\\");
            bad_root.push(name);
            assert_eq!(
                error(secure_open::open_regular(
                    Path::new(&bad_root),
                    Path::new("a"),
                    "test"
                ))
                .kind(),
                io::ErrorKind::InvalidInput,
                "root {name:?}"
            );
        }
    }
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"keep");
}

/// Fails if any namespace bypass, drive-relative form, or rooted relative
/// path is sent to Windows. The paths need not exist to be invalid input.
#[test]
fn refuses_network_device_and_drive_relative_paths() {
    for root in [
        r"\\server\share",
        r"\\?\UNC\server\share",
        r"\\.\NUL",
        r"\\.\pipe\secure-open-test",
        r"\\?\GLOBALROOT\Device",
        r"C:foo",
        r"C:",
        r"\rooted",
        "relative",
    ] {
        assert_eq!(
            error(secure_open::open_regular(
                Path::new(root),
                Path::new("file"),
                "test"
            ))
            .kind(),
            io::ErrorKind::InvalidInput,
            "{root}"
        );
    }
    let dir = tempfile::tempdir().unwrap();
    for relative in [r"C:\file", r"C:file", r"\file", r"\\server\share\file"] {
        assert_eq!(
            error(secure_open::open_regular(
                dir.path(),
                Path::new(relative),
                "test"
            ))
            .kind(),
            io::ErrorKind::InvalidInput,
            "{relative}"
        );
    }
}

/// Fails if genuine NotFound is replaced by a policy error, or if a folder
/// passes as the final regular file or an ordinary file passes as a folder.
#[test]
fn preserves_missing_and_wrong_kind_errors() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("folder")).unwrap();
    fs::write(dir.path().join("file"), "x").unwrap();
    assert_eq!(
        error(secure_open::open_regular(
            dir.path(),
            Path::new("absent"),
            "test"
        ))
        .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        error(secure_open::open_regular(
            dir.path(),
            Path::new("folder"),
            "test"
        ))
        .to_string(),
        "refusing a non-regular file"
    );
    assert_eq!(
        error(secure_open::open_regular(
            dir.path(),
            Path::new("file/child"),
            "test"
        ))
        .to_string(),
        "refusing a non-directory in the test path"
    );
}

/// Fails if FILE_SHARE_DELETE is missing or the reader reopens a path. The
/// replacing rename must succeed with the reader open, then its old bytes remain
/// readable while a new reader sees the new file under the original name.
#[test]
fn replacement_while_open_keeps_the_old_reader() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), "old text").unwrap();
    let mut reader = secure_open::open_regular(dir.path(), Path::new("file"), "test").unwrap();
    // FILE_READ_DATA | FILE_WRITE_DATA | DELETE, with all three share flags.
    // This open tests sharing independently of the rename implementation's
    // POSIX flags. It neither writes nor deletes anything.
    let other = fs::OpenOptions::new()
        .access_mode(0x0001_0003)
        .share_mode(7)
        .open(dir.path().join("file"))
        .unwrap();
    drop(other);
    fs::write(dir.path().join("replacement"), "new text").unwrap();
    fs::rename(dir.path().join("replacement"), dir.path().join("file")).unwrap();
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "old text");
    assert_eq!(text(dir.path(), "file"), "new text");
}

/// Fails if an inherited/public read grant is mistaken for a write grant,
/// or the stored ACL is never inspected. No access-denial probe is used, because
/// elevated CI could bypass it. SDDL is stored and inspected on the handle.
#[test]
fn owned_reader_checks_the_stored_acl_and_allows_public_reading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    atomic::create_owner_read_write_only(&path, b"owned").unwrap();
    let mut content = String::new();
    atomic::open_owned_regular(&path)
        .unwrap()
        .read_to_string(&mut content)
        .unwrap();
    assert_eq!(content, "owned");
    for (grant, accepted) in [
        ("FRFX", true),
        ("GRGX", true),
        ("FW", false),
        ("FA", false),
        ("NULL", false),
    ] {
        let script = r#"$ErrorActionPreference='Stop'; $p=$env:MV_TEST_FILE; $u=[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; $a=New-Object System.Security.AccessControl.FileSecurity; $s="O:${u}D:P(A;;FA;;;${u})(A;;$env:MV_TEST_GRANT;;;WD)"; if ($env:MV_TEST_GRANT -eq 'NULL') { $s="O:${u}D:NO_ACCESS_CONTROL" }; $a.SetSecurityDescriptorSddlForm($s); [System.IO.File]::SetAccessControl($p,$a)"#;
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("MV_TEST_FILE", &path)
            .env("MV_TEST_GRANT", grant)
            .output()
            .unwrap();
        assert!(output.status.success(), "setting ACL failed: {output:?}");
        assert_eq!(
            atomic::open_owned_regular(&path).is_ok(),
            accepted,
            "{grant}"
        );
    }
}

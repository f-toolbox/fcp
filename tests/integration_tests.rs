use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fcp_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn file(&self, relative: &str, content: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = File::create(&path).unwrap();
        file.write_all(content).unwrap();
        path
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let path = self.path.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run(args: &[&str], cwd: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fcp"))
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("failed to execute fcp")
}

fn run_with_input(args: &[&str], cwd: &Path, input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fcp"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn fcp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input)
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                Ok(())
            } else {
                Err(error)
            }
        })
        .expect("failed to write stdin");
    child.wait_with_output().expect("failed to wait for fcp")
}

fn set_mtime(path: &Path, seconds: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn json_events(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("stdout line is not JSON"))
        .collect()
}

fn cross_device_target() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/fcp-cross-test")
}

fn cross_device_available(source: &Path, target: &Path) -> bool {
    let required = std::env::var_os("FCP_REQUIRE_CROSS_DEVICE").is_some();
    let source_dev = fs::metadata(source).unwrap().dev();
    let target_dev = match fs::metadata(target) {
        Ok(meta) => meta.dev(),
        Err(error) => {
            assert!(
                !required,
                "cross-device target '{}' is unavailable: {error}",
                target.display()
            );
            return false;
        }
    };
    if source_dev == target_dev {
        assert!(
            !required,
            "cross-device tests need '{}' and '{}' on different filesystems",
            source.display(),
            target.display()
        );
        return false;
    }
    true
}

fn set_xattr(path: &Path, name: &str, value: &[u8]) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let name = CString::new(name).unwrap();
    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}

fn get_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let name = CString::new(name).unwrap();
    let length = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    if length < 0 {
        return None;
    }
    let mut value = vec![0u8; length as usize];
    if length > 0 {
        let got = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        assert_eq!(got, length);
    }
    Some(value)
}

fn acl_blob() -> Vec<u8> {
    let mut blob = Vec::new();
    blob.extend_from_slice(&2u32.to_le_bytes());
    for (tag, perm, id) in [
        (0x01u16, 6u16, u32::MAX),
        (0x02, 4, 65534),
        (0x04, 4, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 4, u32::MAX),
    ] {
        blob.extend_from_slice(&tag.to_le_bytes());
        blob.extend_from_slice(&perm.to_le_bytes());
        blob.extend_from_slice(&id.to_le_bytes());
    }
    blob
}

#[test]
fn json_reports_copy_and_summary() {
    let dir = TestDir::new("json_copy");
    dir.file("a.txt", b"a");

    let output = run(&["--json", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "copied");
    assert_eq!(events[0]["source"], "a.txt");
    assert_eq!(events[0]["destination"], "b.txt");
    assert_eq!(events.last().unwrap()["event"], "summary");
    assert_eq!(events.last().unwrap()["copied"], 1);
    assert_eq!(events.last().unwrap()["failed"], 0);
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"a");
    assert_eq!(fs::read(dir.path.join("a.txt")).unwrap(), b"a");
}

#[test]
fn json_reports_skipped_destination() {
    let dir = TestDir::new("json_skip");
    dir.file("a.txt", b"source");
    dir.file("b.txt", b"destination");

    let output = run(&["--json", "-n", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "skipped");
    assert_eq!(events[0]["reason"], "exists");
    assert_eq!(events.last().unwrap()["skipped"], 1);
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"destination");
}

#[test]
fn dry_run_reports_without_changing_files() {
    let dir = TestDir::new("dry_run");
    dir.file("a.txt", b"a");

    let output = run(&["--json", "--dry-run", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "would_copy");
    assert_eq!(events.last().unwrap()["dry_run"], true);
    assert!(dir.path.join("a.txt").exists());
    assert!(!dir.path.join("b.txt").exists());
}

#[test]
fn dry_run_respects_no_clobber() {
    let dir = TestDir::new("dry_run_noclobber");
    dir.file("a.txt", b"source");
    dir.file("b.txt", b"destination");

    let output = run(&["--json", "--dry-run", "-n", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "would_skip");
    assert_eq!(events[0]["reason"], "exists");
    assert_eq!(events.last().unwrap()["skipped"], 1);
}

#[test]
fn dry_run_directory_requires_recursive() {
    let dir = TestDir::new("dry_run_dir");
    dir.file("tree/a", b"a");

    let output = run(&["--dry-run", "tree", "dest"], &dir.path);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("-r not specified"), "{stderr}");
    assert!(!dir.path.join("dest").exists());
}

#[test]
fn verbose_reports_copy() {
    let dir = TestDir::new("verbose");
    dir.file("a.txt", b"a");

    let output = run(&["-v", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("copied 'a.txt' -> 'b.txt'"));
}

#[test]
fn interactive_declines_overwrite() {
    let dir = TestDir::new("interactive_no");
    dir.file("a.txt", b"source");
    dir.file("b.txt", b"destination");

    let output = run_with_input(&["--json", "-i", "a.txt", "b.txt"], &dir.path, b"n\n");
    assert!(!output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "skipped");
    assert_eq!(events[0]["reason"], "declined");
    assert_eq!(events.last().unwrap()["declined"], 1);
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"destination");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("overwrite 'b.txt'"), "{stderr}");
}

#[test]
fn interactive_accepts_overwrite() {
    let dir = TestDir::new("interactive_yes");
    dir.file("a.txt", b"source");
    dir.file("b.txt", b"destination");

    let output = run_with_input(&["-i", "a.txt", "b.txt"], &dir.path, b"y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"source");
}

#[test]
fn update_copies_only_newer_sources() {
    let dir = TestDir::new("update");
    let source = dir.file("a.txt", b"new");
    let destination = dir.file("b.txt", b"old");
    set_mtime(&source, 1_600_000_000);
    set_mtime(&destination, 1_700_000_000);

    let output = run(&["-u", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&destination).unwrap(), b"old");

    set_mtime(&source, 1_800_000_000);
    let output = run(&["-u", "a.txt", "b.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&destination).unwrap(), b"new");

    let source = dir.file("c.txt", b"same");
    let destination = dir.file("d.txt", b"keep");
    set_mtime(&source, 1_700_000_000);
    set_mtime(&destination, 1_700_000_000);
    let output = run(&["-u", "c.txt", "d.txt"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&destination).unwrap(), b"keep");
}

#[test]
fn recursive_copy_into_existing_directory() {
    let dir = TestDir::new("recursive_into_dir");
    dir.file("src/a", b"a");
    dir.dir("dest");

    let output = run(&["-r", "src", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/src/a")).unwrap(), b"a");
    assert!(dir.path.join("src/a").exists());
}

#[test]
fn recursive_merge_into_existing_destination() {
    let dir = TestDir::new("recursive_merge");
    dir.file("src/a", b"new");
    dir.file("src/sub/b", b"b");
    dir.file("dest/keep", b"keep");
    dir.file("dest/a", b"old");

    let output = run(&["-rT", "src", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/a")).unwrap(), b"new");
    assert_eq!(fs::read(dir.path.join("dest/sub/b")).unwrap(), b"b");
    assert_eq!(fs::read(dir.path.join("dest/keep")).unwrap(), b"keep");
}

#[test]
fn recursive_no_clobber_skips_existing_child_and_copies_new() {
    let dir = TestDir::new("recursive_noclobber");
    dir.file("src/a", b"new");
    dir.file("src/b", b"new");
    dir.file("dest/a", b"old");

    let output = run(&["-rT", "-n", "src", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/a")).unwrap(), b"old");
    assert_eq!(fs::read(dir.path.join("dest/b")).unwrap(), b"new");
}

#[test]
fn copies_symlink_as_symlink() {
    let dir = TestDir::new("symlink");
    dir.file("target", b"payload");
    symlink("target", dir.path.join("link")).unwrap();

    let output = run(&["link", "copied"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    let meta = fs::symlink_metadata(dir.path.join("copied")).unwrap();
    assert!(meta.is_symlink());
    assert_eq!(
        fs::read_link(dir.path.join("copied")).unwrap(),
        PathBuf::from("target")
    );
}

#[test]
fn copies_into_read_only_directory_across_devices() {
    let dir = TestDir::new("cross_read_only");
    let target_root = cross_device_target();
    fs::create_dir_all(&target_root).unwrap();
    if !cross_device_available(&dir.path, &target_root) {
        return;
    }

    let source_tree = dir.dir("tree");
    dir.file("tree/sub/file.bin", b"hi");
    let source_sub = source_tree.join("sub");
    fs::set_permissions(&source_sub, fs::Permissions::from_mode(0o555)).unwrap();

    let target = target_root.join(format!("fcp_readonly_{}", std::process::id()));
    let _ = fs::remove_dir_all(&target);

    let output = run(
        &[
            "-r",
            source_tree.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(target.join("sub/file.bin")).unwrap(), b"hi");
    assert_eq!(
        fs::metadata(target.join("sub"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o555
    );

    fs::set_permissions(&source_sub, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(target.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(target).unwrap();
}

#[test]
fn preserves_xattrs_and_acls_across_devices() {
    let dir = TestDir::new("cross_xattr");
    let target_root = cross_device_target();
    fs::create_dir_all(&target_root).unwrap();
    if !cross_device_available(&dir.path, &target_root) {
        return;
    }
    let id = std::process::id();
    let target = target_root.join(format!("fcp_xattr_{id}"));
    let _ = fs::remove_dir_all(&target);

    let source_tree = dir.dir("tree");
    let source_file = dir.file("tree/file.bin", b"payload");
    let acl = acl_blob();
    set_xattr(&source_file, "user.fmv_test", b"hello");
    set_xattr(&source_file, "system.posix_acl_access", &acl);
    set_xattr(&source_tree, "user.fmv_dir", b"directory");

    let output = run(
        &[
            "-r",
            source_tree.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    assert!(source_tree.join("file.bin").exists());
    assert_eq!(
        get_xattr(&target.join("file.bin"), "user.fmv_test"),
        Some(b"hello".to_vec())
    );
    assert_eq!(
        get_xattr(&target.join("file.bin"), "system.posix_acl_access"),
        Some(acl)
    );
    assert_eq!(
        get_xattr(&target, "user.fmv_dir"),
        Some(b"directory".to_vec())
    );
    assert_eq!(
        fs::metadata(target.join("file.bin")).unwrap().mode() & 0o7777,
        0o644
    );
    fs::remove_dir_all(target).unwrap();
}

#[test]
fn preserve_option_can_select_attributes() {
    let dir = TestDir::new("cross_preserve");
    let target_root = cross_device_target();
    fs::create_dir_all(&target_root).unwrap();
    if !cross_device_available(&dir.path, &target_root) {
        return;
    }
    let id = std::process::id();
    let target = target_root.join(format!("fcp_preserve_{id}"));
    let _ = fs::remove_file(&target);

    let source = dir.file("source.bin", b"payload");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    set_mtime(&source, 1_600_000_000);
    set_xattr(&source, "user.fmv_test", b"hello");

    let output = run(
        &[
            "--preserve=timestamps",
            source.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    let meta = fs::metadata(&target).unwrap();
    assert_eq!(meta.mtime(), 1_600_000_000);
    assert_ne!(meta.permissions().mode() & 0o7777, 0o640);
    assert_eq!(get_xattr(&target, "user.fmv_test"), None);
    fs::remove_file(&target).unwrap();

    let source = dir.file("source2.bin", b"payload");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    set_mtime(&source, 1_600_000_000);
    set_xattr(&source, "user.fmv_test", b"hello");
    let output = run(
        &[
            "--preserve=mode,xattr",
            source.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    let meta = fs::metadata(&target).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o640);
    assert_ne!(meta.mtime(), 1_600_000_000);
    assert_eq!(get_xattr(&target, "user.fmv_test"), Some(b"hello".to_vec()));
    fs::remove_file(&target).unwrap();
}

#[test]
fn preserves_hardlinks_by_default_and_can_disable() {
    let dir = TestDir::new("cross_hardlinks");
    let target_root = cross_device_target();
    fs::create_dir_all(&target_root).unwrap();
    if !cross_device_available(&dir.path, &target_root) {
        return;
    }
    let id = std::process::id();
    let target = target_root.join(format!("fcp_links_{id}"));
    let _ = fs::remove_dir_all(&target);
    let tree = dir.dir("tree");
    let first = dir.file("tree/a.bin", b"payload");
    fs::hard_link(&first, tree.join("b.bin")).unwrap();

    let output = run(
        &["-r", tree.to_str().unwrap(), target.to_str().unwrap()],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    let first_meta = fs::metadata(target.join("a.bin")).unwrap();
    let second_meta = fs::metadata(target.join("b.bin")).unwrap();
    assert_eq!(first_meta.ino(), second_meta.ino());
    assert_eq!(first_meta.nlink(), 2);
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"payload");
    fs::remove_dir_all(&target).unwrap();

    let target = target_root.join(format!("fcp_nolinks_{id}"));
    let _ = fs::remove_dir_all(&target);
    let source_tree = dir.dir("tree2");
    let first = dir.file("tree2/a.bin", b"payload");
    fs::hard_link(&first, source_tree.join("b.bin")).unwrap();
    let output = run(
        &[
            "-r",
            "--preserve=mode,timestamps",
            source_tree.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    let first_meta = fs::metadata(target.join("a.bin")).unwrap();
    let second_meta = fs::metadata(target.join("b.bin")).unwrap();
    assert_ne!(first_meta.ino(), second_meta.ino());
    assert_eq!(first_meta.nlink(), 1);
    assert_eq!(second_meta.nlink(), 1);
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"payload");
    assert_eq!(fs::read(target.join("b.bin")).unwrap(), b"payload");
    fs::remove_dir_all(target).unwrap();
}

#[test]
fn hardlinks_replace_existing_destination_files() {
    let dir = TestDir::new("hardlink_overwrite");
    let tree = dir.dir("src");
    let first = dir.file("src/a", b"payload");
    fs::hard_link(&first, tree.join("b")).unwrap();
    dir.file("dest/a", b"old a");
    dir.file("dest/b", b"old b");

    let output = run(&["-rT", "src", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/a")).unwrap(), b"payload");
    assert_eq!(fs::read(dir.path.join("dest/b")).unwrap(), b"payload");
    let first_meta = fs::metadata(dir.path.join("dest/a")).unwrap();
    let second_meta = fs::metadata(dir.path.join("dest/b")).unwrap();
    assert_eq!(first_meta.ino(), second_meta.ino());
    assert_eq!(first_meta.nlink(), 2);
}

#[test]
fn backup_honors_environment_and_dry_run_leaves_tree_alone() {
    let dir = TestDir::new("backup_env");
    dir.file("a.txt", b"source");
    dir.file("b.txt", b"destination");

    let output = Command::new(env!("CARGO_BIN_EXE_fcp"))
        .args(["--dry-run", "-b", "a.txt", "b.txt"])
        .current_dir(&dir.path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!dir.path.join("b.txt~").exists());
    assert_eq!(fs::read(dir.path.join("a.txt")).unwrap(), b"source");
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"destination");

    let output = Command::new(env!("CARGO_BIN_EXE_fcp"))
        .args(["-b", "a.txt", "b.txt"])
        .env("VERSION_CONTROL", "numbered")
        .current_dir(&dir.path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"source");
    assert_eq!(
        fs::read(dir.path.join("b.txt.~1~")).unwrap(),
        b"destination"
    );

    dir.file("c.txt", b"new");
    dir.file("b.txt", b"older");
    let output = Command::new(env!("CARGO_BIN_EXE_fcp"))
        .args(["--backup=simple", "c.txt", "b.txt"])
        .env("SIMPLE_BACKUP_SUFFIX", ".old")
        .current_dir(&dir.path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("b.txt.old")).unwrap(), b"older");
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"new");
}

#[test]
fn backup_rejects_no_clobber_combination() {
    let dir = TestDir::new("backup_noclobber");
    dir.file("a.txt", b"source");
    dir.file("b.txt", b"destination");

    let output = run(&["-b", "-n", "a.txt", "b.txt"], &dir.path);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot combine"), "{stderr}");
    assert_eq!(fs::read(dir.path.join("b.txt")).unwrap(), b"destination");
}

#[test]
fn rejects_copying_directory_into_itself() {
    let dir = TestDir::new("self_copy");
    dir.dir("tree/nested");

    let output = run(&["-r", "tree", "tree/nested"], &dir.path);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("into itself"), "{stderr}");
}

#[test]
fn rejects_copying_directory_through_symlink_into_itself() {
    let dir = TestDir::new("self_copy_symlink");
    dir.dir("tree/sub");
    symlink("tree/sub", dir.path.join("link")).unwrap();

    let output = run(&["-r", "tree", "link"], &dir.path);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("into itself"), "{stderr}");
    assert!(!dir.path.join("tree/sub/tree").exists());
}

#[test]
fn reflink_modes_copy_content_and_never_leaves_partial_files() {
    let dir = TestDir::new("reflink_modes");
    let payload: Vec<u8> = (0..65536).map(|i| (i % 251) as u8).collect();
    let source = dir.file("source.bin", &payload);
    set_mtime(&source, 1_600_000_000);
    let destination = dir.path.join("no-reflink.bin");

    let output = run(
        &[
            "--reflink=never",
            source.to_str().unwrap(),
            destination.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&destination).unwrap(), payload);
    assert_eq!(fs::metadata(&destination).unwrap().mtime(), 1_600_000_000);

    let auto_dest = dir.path.join("auto-reflink.bin");
    let output = run(
        &[
            "--reflink=auto",
            source.to_str().unwrap(),
            auto_dest.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&auto_dest).unwrap(), payload);

    let always_dest = dir.path.join("always-reflink.bin");
    let output = run(
        &[
            "--reflink=always",
            source.to_str().unwrap(),
            always_dest.to_str().unwrap(),
        ],
        &dir.path,
    );
    if output.status.success() {
        assert_eq!(fs::read(&always_dest).unwrap(), payload);
    } else {
        assert!(!always_dest.exists());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("cannot copy"), "{stderr}");
    }

    let leftovers: Vec<_> = fs::read_dir(&dir.path)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fmv-tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
}

#[test]
fn reflink_always_fails_cleanly_across_devices() {
    let dir = TestDir::new("reflink_cross");
    let target_root = cross_device_target();
    fs::create_dir_all(&target_root).unwrap();
    if !cross_device_available(&dir.path, &target_root) {
        return;
    }
    let source = dir.file("source.bin", b"payload");
    let target = target_root.join(format!("reflink_cross_{}.bin", std::process::id()));
    let _ = fs::remove_file(&target);

    let output = run(
        &[
            "--reflink=always",
            source.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(!output.status.success(), "{output:?}");
    assert!(!target.exists());
    let leftovers: Vec<_> = fs::read_dir(&target_root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fmv-tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
}

const SPARSE_CHUNK: usize = 1024 * 1024;

fn allocated_bytes(path: &Path) -> u64 {
    fs::metadata(path).unwrap().blocks() * 512
}

fn holes_supported(dir: &Path) -> bool {
    let probe = dir.join("hole-probe.bin");
    let file = File::create(&probe).unwrap();
    file.set_len(4 * SPARSE_CHUNK as u64).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let supported = allocated_bytes(&probe) < SPARSE_CHUNK as u64;
    fs::remove_file(&probe).unwrap();
    supported
}

fn data_block(seed: u8) -> Vec<u8> {
    (0..SPARSE_CHUNK)
        .map(|i| ((i % 251) as u8 ^ seed) | 1)
        .collect()
}

fn dense_payload_with_zero_runs() -> Vec<u8> {
    let mut payload = data_block(3);
    payload.extend(std::iter::repeat_n(0u8, 6 * SPARSE_CHUNK));
    payload.extend(data_block(7));
    payload.extend(std::iter::repeat_n(0u8, 4 * SPARSE_CHUNK));
    payload
}

fn write_sparse_source(path: &Path) -> Vec<u8> {
    let head = data_block(11);
    let tail = data_block(13);
    let mut file = File::create(path).unwrap();
    file.write_all(&head).unwrap();
    file.set_len(9 * SPARSE_CHUNK as u64).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, &tail, 9 * SPARSE_CHUNK as u64).unwrap();
    file.sync_all().unwrap();
    let mut payload = head;
    payload.extend(std::iter::repeat_n(0u8, 8 * SPARSE_CHUNK));
    payload.extend(tail);
    payload
}

fn copy_with_sparse(dir: &TestDir, mode: &str, source: &Path, name: &str) -> PathBuf {
    let destination = dir.path.join(name);
    let output = run(
        &[
            mode,
            source.to_str().unwrap(),
            destination.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    File::open(&destination).unwrap().sync_all().unwrap();
    destination
}

#[test]
fn sparse_always_punches_holes_in_zero_runs() {
    let dir = TestDir::new("sparse_always");
    if !holes_supported(&dir.path) {
        return;
    }
    let payload = dense_payload_with_zero_runs();
    let source = dir.file("dense.bin", &payload);
    File::open(&source).unwrap().sync_all().unwrap();
    let source_allocated = allocated_bytes(&source);
    if source_allocated < payload.len() as u64 {
        return;
    }

    let destination = copy_with_sparse(&dir, "--sparse=always", &source, "always.bin");
    assert_eq!(fs::read(&destination).unwrap(), payload);
    let destination_allocated = allocated_bytes(&destination);
    assert!(
        destination_allocated <= 4 * SPARSE_CHUNK as u64,
        "expected holes: source {source_allocated} bytes, destination {destination_allocated} bytes"
    );
}

#[test]
fn sparse_never_fully_allocates_destination() {
    let dir = TestDir::new("sparse_never");
    if !holes_supported(&dir.path) {
        return;
    }
    let source = dir.path.join("sparse.bin");
    let payload = write_sparse_source(&source);
    assert!(allocated_bytes(&source) < payload.len() as u64);

    let destination = copy_with_sparse(&dir, "--sparse=never", &source, "never.bin");
    assert_eq!(fs::read(&destination).unwrap(), payload);
    let destination_allocated = allocated_bytes(&destination);
    assert!(
        destination_allocated >= payload.len() as u64,
        "expected full allocation of {} bytes, got {destination_allocated}",
        payload.len()
    );
}

#[test]
fn sparse_auto_keeps_source_holes() {
    let dir = TestDir::new("sparse_auto");
    if !holes_supported(&dir.path) {
        return;
    }
    let source = dir.path.join("sparse.bin");
    let payload = write_sparse_source(&source);

    for (mode, name) in [("--sparse=auto", "auto.bin"), ("-v", "default.bin")] {
        let destination = copy_with_sparse(&dir, mode, &source, name);
        assert_eq!(fs::read(&destination).unwrap(), payload);
        let destination_allocated = allocated_bytes(&destination);
        assert!(
            destination_allocated <= 4 * SPARSE_CHUNK as u64,
            "{mode}: holes lost, destination has {destination_allocated} bytes allocated"
        );
    }
}

#[test]
fn sparse_mode_conflicts_with_reflink_always() {
    let dir = TestDir::new("sparse_reflink_conflict");
    let source = dir.file("source.bin", b"payload");
    let destination = dir.path.join("dest.bin");
    let output = run(
        &[
            "--reflink=always",
            "--sparse=never",
            source.to_str().unwrap(),
            destination.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--reflink=always can be used only with --sparse=auto"),
        "{stderr}"
    );
    assert!(!destination.exists());
}

fn snapshot(root: &Path) -> Vec<String> {
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().display().to_string();
            let meta = fs::symlink_metadata(&path).unwrap();
            let mode = meta.permissions().mode() & 0o7777;
            if meta.is_symlink() {
                let link = fs::read_link(&path).unwrap();
                entries.push(format!("{relative} link {}", link.display()));
            } else if meta.is_dir() {
                entries.push(format!("{relative} dir {mode:o} {}", meta.mtime()));
                pending.push(path);
            } else {
                let content = fs::read(&path).unwrap();
                entries.push(format!(
                    "{relative} file {mode:o} {} {} {}",
                    meta.mtime(),
                    meta.nlink(),
                    String::from_utf8_lossy(&content)
                ));
            }
        }
    }
    entries.sort();
    entries
}

fn set_dir_mtime(path: &Path, seconds: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    File::open(path).unwrap().set_modified(time).unwrap();
}

fn build_wide_tree(dir: &TestDir) -> PathBuf {
    let tree = dir.dir("wide");
    for d in 0..50 {
        let sub = tree.join(format!("d{d}"));
        fs::create_dir(&sub).unwrap();
        for f in 0..100 {
            let path = sub.join(format!("f{f}"));
            fs::write(&path, format!("{d}/{f}")).unwrap();
            set_mtime(&path, 1_500_000_000 + f);
        }
        if d % 10 == 0 {
            symlink(format!("f{d}"), sub.join("link")).unwrap();
        }
        set_dir_mtime(&sub, 1_450_000_000 + d);
    }
    tree
}

fn assert_wide_tree_copies_identically(dir: &TestDir, target: &Path) {
    let tree = build_wide_tree(dir);
    let expected = snapshot(&tree);
    assert_eq!(expected.len(), 50 * 100 + 50 + 5);

    let mut outputs = Vec::new();
    for threads in ["1", "2", "8", "8"] {
        let _ = fs::remove_dir_all(target);
        let output = run(
            &[
                "-a",
                "--json",
                "-j",
                threads,
                tree.to_str().unwrap(),
                target.to_str().unwrap(),
            ],
            &dir.path,
        );
        assert!(output.status.success(), "{output:?}");
        assert_eq!(snapshot(target), expected, "-j {threads}");
        outputs.push(output);
    }
    assert!(
        outputs
            .windows(2)
            .all(|pair| pair[0].stdout == pair[1].stdout)
    );
    let events = json_events(&outputs[0]);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["event"], "copied");
    assert_eq!(events[1]["copied"], 1);
    assert_eq!(events[1]["failed"], 0);
    fs::remove_dir_all(target).unwrap();
}

#[test]
fn large_tree_copies_identically_across_thread_counts() {
    let dir = TestDir::new("wide_same_fs");
    let target = dir.path.join("copy");
    assert_wide_tree_copies_identically(&dir, &target);
}

#[test]
fn large_tree_copies_identically_across_thread_counts_across_devices() {
    let dir = TestDir::new("wide_cross");
    let target_root = cross_device_target();
    fs::create_dir_all(&target_root).unwrap();
    if !cross_device_available(&dir.path, &target_root) {
        return;
    }
    let target = target_root.join(format!("wide_{}", std::process::id()));
    assert_wide_tree_copies_identically(&dir, &target);
}

#[test]
fn merge_into_existing_tree_respects_no_clobber_and_update() {
    let dir = TestDir::new("merge_existing_tree");
    for d in 0..20 {
        for f in 0..50 {
            let source = dir.file(&format!("src/d{d}/f{f}"), b"new");
            set_mtime(&source, 1_600_000_000);
            if f % 2 == 0 {
                let existing = dir.file(&format!("dest/d{d}/f{f}"), b"old");
                let seconds = if f % 4 == 0 {
                    1_500_000_000
                } else {
                    1_700_000_000
                };
                set_mtime(&existing, seconds);
            }
        }
    }

    let output = run(
        &["-rn", "-j", "8", "--json", "-T", "src", "dest"],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "copied");
    assert_eq!(events[1]["copied"], 1);
    for d in 0..20 {
        for f in 0..50 {
            let content = fs::read(dir.path.join(format!("dest/d{d}/f{f}"))).unwrap();
            let expected: &[u8] = if f % 2 == 0 { b"old" } else { b"new" };
            assert_eq!(content, expected, "-n d{d}/f{f}");
        }
    }

    for d in 0..20 {
        for f in (1..50).step_by(2) {
            fs::remove_file(dir.path.join(format!("dest/d{d}/f{f}"))).unwrap();
        }
    }
    let output = run(&["-ru", "-j", "8", "-T", "src", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    for d in 0..20 {
        for f in 0..50 {
            let content = fs::read(dir.path.join(format!("dest/d{d}/f{f}"))).unwrap();
            let expected: &[u8] = if f % 4 == 2 { b"old" } else { b"new" };
            assert_eq!(content, expected, "-u d{d}/f{f}");
        }
    }

    for d in 0..20 {
        for f in 0..50 {
            fs::write(dir.path.join(format!("dest/d{d}/f{f}")), b"old").unwrap();
            set_mtime(&dir.path.join(format!("dest/d{d}/f{f}")), 1_700_000_000);
        }
    }
    let output = run(&["-ru", "--json", "-T", "src", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    let events = json_events(&output);
    assert_eq!(events[0]["event"], "skipped");
    assert_eq!(events[0]["reason"], "not newer");
}

#[test]
fn overlapping_operands_copy_in_operand_order() {
    let dir = TestDir::new("overlap_order");
    dir.file("a/x/same", b"first");
    dir.file("a/x/only_a", b"a");
    let late = dir.file("b/x/same", b"second");
    dir.file("b/x/only_b", b"b");
    set_mtime(&late, 1_500_000_000);
    dir.dir("dest");

    let output = run(&["-rn", "--json", "a/x", "b/x", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/x/same")).unwrap(), b"first");
    assert_eq!(fs::read(dir.path.join("dest/x/only_b")).unwrap(), b"b");
    let events = json_events(&output);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["source"], "a/x");
    assert_eq!(events[0]["event"], "copied");
    assert_eq!(events[1]["source"], "b/x");
    assert_eq!(events[1]["event"], "copied");
    assert_eq!(events[2]["copied"], 2);

    fs::remove_dir_all(dir.path.join("dest/x")).unwrap();
    let output = run(&["-ru", "a/x", "b/x", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/x/same")).unwrap(), b"first");

    fs::remove_dir_all(dir.path.join("dest/x")).unwrap();
    let output = run(&["-r", "a/x", "b/x", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/x/same")).unwrap(), b"second");
    assert_eq!(fs::read(dir.path.join("dest/x/only_a")).unwrap(), b"a");

    fs::remove_dir_all(dir.path.join("dest/x")).unwrap();
    let output = run_with_input(&["-ri", "a/x", "b/x", "dest"], &dir.path, b"n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("overwrite").count(), 1, "{stderr}");
    assert_eq!(fs::read(dir.path.join("dest/x/same")).unwrap(), b"first");
}

#[test]
fn hardlinked_file_operands_with_same_name_keep_destination() {
    let dir = TestDir::new("overlap_hardlink");
    let first = dir.file("a/f", b"payload");
    dir.dir("c");
    fs::hard_link(&first, dir.path.join("c/f")).unwrap();
    dir.dir("dest");

    let output = run(&["-a", "a/f", "c/f", "dest"], &dir.path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dir.path.join("dest/f")).unwrap(), b"payload");
}

#[test]
fn unreadable_files_report_errors_in_stable_order() {
    let dir = TestDir::new("unreadable_order");
    let target = dir.path.join("copy");

    let mut reports = Vec::new();
    for threads in ["1", "8", "8", "8"] {
        let tree = dir.dir("tree");
        for d in 0..8 {
            for f in 0..80 {
                dir.file(&format!("tree/d{d}/f{f}"), b"data");
            }
            let locked = dir.file(&format!("tree/d{d}/locked"), b"secret");
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        }
        if File::open(tree.join("d0/locked")).is_ok() {
            return;
        }

        let output = run(
            &[
                "-r",
                "-j",
                threads,
                tree.to_str().unwrap(),
                target.to_str().unwrap(),
            ],
            &dir.path,
        );
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(stderr.lines().count(), 8, "{stderr}");
        assert!(
            stderr.lines().all(|line| line.contains("locked")),
            "{stderr}"
        );
        assert_eq!(
            snapshot(&target)
                .iter()
                .filter(|entry| entry.contains(" file "))
                .count(),
            8 * 80
        );
        reports.push(stderr);

        fs::remove_dir_all(&tree).unwrap();
        fs::remove_dir_all(&target).unwrap();
    }
    assert!(reports.windows(2).all(|pair| pair[0] == pair[1]));
}

#[test]
fn read_only_directory_with_many_children_keeps_mode_and_mtime() {
    let dir = TestDir::new("read_only_many");
    let tree = dir.dir("tree");
    let sealed = dir.dir("tree/sealed");
    for f in 0..200 {
        dir.file(&format!("tree/sealed/f{f}"), b"x");
    }
    dir.file("tree/sealed/inner/deep", b"y");
    set_dir_mtime(&sealed, 1_400_000_000);
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();
    let target = dir.path.join("copy");

    let output = run(
        &["-a", tree.to_str().unwrap(), target.to_str().unwrap()],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");

    let copied = target.join("sealed");
    let meta = fs::metadata(&copied).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o555);
    assert_eq!(meta.mtime(), 1_400_000_000);
    assert_eq!(fs::read_dir(&copied).unwrap().count(), 201);
    assert_eq!(fs::read(copied.join("inner/deep")).unwrap(), b"y");

    fs::set_permissions(&copied, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn hardlink_set_spanning_directories_stays_linked() {
    let dir = TestDir::new("hardlink_span");
    let tree = dir.dir("tree");
    for d in 0..20 {
        for f in 0..100 {
            dir.file(&format!("tree/d{d}/f{f}"), b"filler");
        }
    }
    let first = dir.file("tree/d0/shared", b"shared payload");
    for d in 1..20 {
        fs::hard_link(&first, tree.join(format!("d{d}/shared"))).unwrap();
    }
    for d in 0..10 {
        let pair = dir.file(&format!("tree/d{d}/pair"), format!("pair {d}").as_bytes());
        fs::hard_link(&pair, tree.join(format!("d{}/pair", d + 10))).unwrap();
    }
    let target = dir.path.join("copy");

    let output = run(
        &[
            "-a",
            "-j",
            "8",
            tree.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        &dir.path,
    );
    assert!(output.status.success(), "{output:?}");

    let inode = fs::metadata(target.join("d0/shared")).unwrap().ino();
    for d in 0..20 {
        let meta = fs::metadata(target.join(format!("d{d}/shared"))).unwrap();
        assert_eq!(meta.ino(), inode, "d{d}/shared is not linked");
        assert_eq!(meta.nlink(), 20);
    }
    for d in 0..10 {
        let first = fs::metadata(target.join(format!("d{d}/pair"))).unwrap();
        let second = fs::metadata(target.join(format!("d{}/pair", d + 10))).unwrap();
        assert_eq!(first.ino(), second.ino(), "pair {d} is not linked");
        assert_eq!(first.nlink(), 2);
    }
    assert_eq!(
        fs::read(target.join("d7/shared")).unwrap(),
        b"shared payload"
    );
}

#[test]
fn deep_tree_copies_under_low_descriptor_limit() {
    let dir = TestDir::new("deep_chain");
    let tree = dir.dir("deep");
    let mut leaf = tree.clone();
    for _ in 0..400 {
        leaf.push("d");
    }
    fs::create_dir_all(&leaf).unwrap();
    fs::write(leaf.join("leaf"), b"bottom").unwrap();
    let target = dir.path.join("copy");

    let output = Command::new("sh")
        .arg("-c")
        .arg("ulimit -n 64 && exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_fcp"))
        .arg("-r")
        .arg(&tree)
        .arg(&target)
        .current_dir(&dir.path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let mut copied = target.clone();
    for _ in 0..400 {
        copied.push("d");
    }
    assert_eq!(fs::read(copied.join("leaf")).unwrap(), b"bottom");
}

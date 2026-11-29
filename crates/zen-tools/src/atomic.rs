use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_SYMLINK_HOPS: usize = 40;

pub const TEMP_PREFIX: &str = ".zen-tmp-";

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn resolve_write_target(path: &Path) -> io::Result<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                let link = fs::read_link(&cur)?;
                cur = if link.is_absolute() {
                    link
                } else {
                    cur.parent().unwrap_or_else(|| Path::new("")).join(link)
                };
            }
            _ => return Ok(cur),
        }
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links: {}",
        path.display()
    )))
}

fn temp_path(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut file = std::ffi::OsString::from(TEMP_PREFIX);
    file.push(name);
    file.push(format!(".{}.{}", std::process::id(), n));
    dir.join(file)
}

fn create_temp(dir: &Path, name: &std::ffi::OsStr) -> io::Result<(PathBuf, File)> {
    let mut last = None;
    for _ in 0..16 {
        let p = temp_path(dir, name);
        match OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("could not create a temp file")))
}

/// Windows-only: clear the read-only flag on `path` so a rename can
/// replace it. `set_readonly(false)` would make a file world-writable
/// on Unix, so this helper is only *called* on Windows; it is compiled
/// on Linux test builds too so the direct test below can exercise it
/// where the mutants gate runs.
#[cfg(any(windows, test))]
// floor-guard: Windows rename over a read-only destination needs set_readonly(false); the call site is cfg(windows), so Unix files are never touched
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path) {
    if let Ok(m) = fs::metadata(path) {
        let mut perms = m.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

/// Pure decision for the Windows rename retry: the rename failed because
/// the destination is read-only, which surfaces as `PermissionDenied`.
/// The Windows gate lives at the call sites, so this helper is
/// platform-independent and unit-testable on Linux, where the mutants
/// gate runs.
fn is_permission_denied(kind: io::ErrorKind) -> bool {
    kind == io::ErrorKind::PermissionDenied
}

/// Pure decision for the Windows in-place fallback: the rename failed
/// and could not be retried, so on Windows a `PermissionDenied` failure
/// falls back to writing the target in place instead of failing. The
/// Windows gate is a parameter so the decision is unit-testable on
/// Linux, where the mutants gate runs.
fn should_write_in_place(is_windows: bool, kind: io::ErrorKind) -> bool {
    is_windows && is_permission_denied(kind)
}

pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<Option<String>> {
    let target = resolve_write_target(path)?;
    let name = target
        .file_name()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a file path: {}", target.display()),
            )
        })?
        .to_os_string();
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let old_perms = match fs::metadata(&target) {
        Ok(m) if m.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", target.display()),
            ));
        }
        Ok(m) => Some(m.permissions()),
        Err(_) => None,
    };

    let (tmp, mut file) = create_temp(&dir, &name)?;
    let staged = (|| {
        file.write_all(data)?;
        if let Some(p) = &old_perms {
            file.set_permissions(p.clone())?;
        }
        file.sync_all()
    })();
    drop(file);
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    match fs::rename(&tmp, &target) {
        Ok(()) => {
            sync_dir(&dir);
            Ok(None)
        }
        Err(e) => {
            // Windows refuses to rename over a read-only file
            // (ERROR_ACCESS_DENIED): unlike rename(2) on Unix, which
            // only needs the directory to be writable, MoveFileEx
            // requires the destination itself to be writable. Clear
            // the flag and retry the rename once; the replacement
            // file already carries the target's old permissions, so
            // the flag comes back with the rename.
            #[cfg(windows)]
            if is_permission_denied(e.kind()) {
                clear_readonly(&target);
                if fs::rename(&tmp, &target).is_ok() {
                    sync_dir(&dir);
                    return Ok(None);
                }
            }
            let _ = fs::remove_file(&tmp);
            if should_write_in_place(cfg!(windows), e.kind()) {
                fs::write(&target, data)?;
                return Ok(Some(format!(
                    "note: could not replace {} atomically ({}); wrote it in place instead",
                    target.display(),
                    e
                )));
            }
            Err(e)
        }
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

pub async fn write_atomic_async(path: PathBuf, data: Vec<u8>) -> io::Result<Option<String>> {
    tokio::task::spawn_blocking(move || write_atomic(&path, &data))
        .await
        .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "zen-atomic-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(TEMP_PREFIX))
            .collect()
    }

    #[test]
    fn p0_1_writes_new_and_replaces_existing_without_temp_leftovers() {
        let d = tmpdir("basic");
        let f = d.join("a.txt");
        assert_eq!(write_atomic(&f, b"one\n").unwrap(), None);
        assert_eq!(fs::read(&f).unwrap(), b"one\n");
        write_atomic(&f, b"two, longer than one\n").unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"two, longer than one\n");
        write_atomic(&f, b"").unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"");
        assert!(leftovers(&d).is_empty(), "{:?}", leftovers(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn p0_1_error_leaves_no_temp_and_target_untouched() {
        let d = tmpdir("err");

        let sub = d.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("keep.txt"), "keep").unwrap();
        assert!(write_atomic(&sub, b"x").is_err());
        assert_eq!(fs::read_to_string(sub.join("keep.txt")).unwrap(), "keep");

        assert!(write_atomic(&d.join("missing/x.txt"), b"x").is_err());
        assert!(leftovers(&d).is_empty(), "{:?}", leftovers(&d));
        assert!(leftovers(&sub).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn p0_1_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("mode");
        let f = d.join("run.sh");
        fs::write(&f, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic(&f, b"#!/bin/sh\necho new\n").unwrap();
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o755
        );
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&f, b"secret\n").unwrap();
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn p0_1_symlink_is_written_through_not_replaced() {
        let d = tmpdir("link");
        let real = d.join("real.txt");
        let link = d.join("link.txt");
        fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink("real.txt", &link).unwrap();
        write_atomic(&link, b"new").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("real.txt"));
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");

        let link2 = d.join("link2.txt");
        std::os::unix::fs::symlink(&link, &link2).unwrap();
        write_atomic(&link2, b"newer").unwrap();
        assert_eq!(fs::read_to_string(&real).unwrap(), "newer");
        let dangling = d.join("dangling.txt");
        std::os::unix::fs::symlink("born.txt", &dangling).unwrap();
        write_atomic(&dangling, b"born").unwrap();
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(d.join("born.txt")).unwrap(), "born");
        assert!(leftovers(&d).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn p0_1_read_only_dir_errors_and_keeps_old_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("ro");
        let f = d.join("a.txt");
        fs::write(&f, "old").unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();

        let probe = d.join("probe");
        let root = fs::write(&probe, "").is_ok();
        let res = write_atomic(&f, b"new");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        if !root {
            assert!(res.is_err(), "write into a read-only dir must fail");
            assert_eq!(fs::read_to_string(&f).unwrap(), "old");
            assert!(leftovers(&d).is_empty());
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// #400: `write_atomic` must replace a read-only target on
    /// Windows. `std::fs::rename` fails there with Access denied
    /// when the destination is read-only, so the helper clears the
    /// flag and retries the rename. On Unix the rename succeeds
    /// either way, so this test guards the contract on all
    /// platforms and only fails pre-fix on Windows.
    // `set_readonly(false)` below only restores a temp file before
    // deleting it; on Unix it would make the temp file world-writable
    // for a moment, which is harmless here but clippy still flags it.
    // floor-guard: test-only cleanup restores writability before deleting the temp file; harmless on Unix
    #[allow(clippy::permissions_set_readonly_false)]
    #[test]
    fn replaces_readonly_target() {
        let d = tmpdir("readonly");
        let f = d.join("cfg.json");
        write_atomic(&f, b"{\"old\":1}\n").unwrap();
        let mut perms = fs::metadata(&f).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&f, perms).unwrap();
        assert_eq!(write_atomic(&f, b"{\"new\":2}\n").unwrap(), None);
        assert_eq!(fs::read_to_string(&f).unwrap(), "{\"new\":2}\n");
        assert!(leftovers(&d).is_empty(), "{:?}", leftovers(&d));
        let mut perms = fs::metadata(&f).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&f, perms).unwrap();
        let _ = fs::remove_dir_all(&d);
    }

    /// #400: direct test for `clear_readonly` (mutants gate): create a
    /// read-only file, clear the flag, assert it is writable again.
    /// Runs on all platforms so the mutant is killed where the gate runs.
    #[test]
    fn clear_readonly_clears_readonly_flag() {
        let d = tmpdir("clear-ro");
        let f = d.join("cfg.json");
        fs::write(&f, b"old").unwrap();
        let mut perms = fs::metadata(&f).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&f, perms).unwrap();
        assert!(fs::metadata(&f).unwrap().permissions().readonly());
        clear_readonly(&f);
        assert!(!fs::metadata(&f).unwrap().permissions().readonly());
        let _ = fs::remove_dir_all(&d);
    }

    /// #400: the retry decision is `PermissionDenied` only.
    #[test]
    fn is_permission_denied_matches_only_permission_denied() {
        assert!(is_permission_denied(io::ErrorKind::PermissionDenied));
        assert!(!is_permission_denied(io::ErrorKind::NotFound));
        assert!(!is_permission_denied(io::ErrorKind::AlreadyExists));
        assert!(!is_permission_denied(io::ErrorKind::InvalidInput));
    }

    /// #400: the in-place fallback runs on Windows + `PermissionDenied` only.
    #[test]
    fn should_write_in_place_matches_only_windows_permission_denied() {
        assert!(should_write_in_place(true, io::ErrorKind::PermissionDenied));
        assert!(!should_write_in_place(
            false,
            io::ErrorKind::PermissionDenied
        ));
        assert!(!should_write_in_place(true, io::ErrorKind::NotFound));
        assert!(!should_write_in_place(false, io::ErrorKind::NotFound));
    }
}

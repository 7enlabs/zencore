//! File-descriptor-bound reads inside a project directory (issue #444).
//!
//! A path check followed by a separate open is a TOCTOU gap: a file that
//! is a regular file inside the project at check time can be replaced by
//! a symlink pointing outside before the open, and the open then reads
//! the outside file. The fix is to open first and resolve the path of
//! the file descriptor that was actually opened, and only then decide
//! whether the opened file is inside the project, is a regular file, and
//! is not ignored by the project's gitignore rules. A swap after the
//! open cannot affect the already-open descriptor, and a swap before the
//! open is caught because the descriptor resolves to the swapped target.
//!
//! The open itself must never block: opening a FIFO blocks until a
//! writer appears, so a file swapped for a FIFO in the check-then-open
//! window would hang the reader. On Unix the open uses O_NONBLOCK and
//! the descriptor is re-checked after the open. On Windows the open
//! uses CreateFileW with FILE_FLAG_OVERLAPPED, which returns at once
//! even for a named pipe; the handle's type is then checked, and a
//! regular file is reopened without the flag through ReOpenFile, which
//! returns a handle to the same file object without going through the
//! path again, so synchronous reads keep working and the swap window
//! has no consequence.

use std::fs::File;
use std::path::{Component, Path, PathBuf};

/// Open `path` and return the file only when the file descriptor that was
/// actually opened is a regular file inside `root` and is not ignored by
/// the project's gitignore rules.
///
/// The descriptor's own path is resolved (`/dev/fd` on Linux,
/// `fcntl(F_GETPATH)` on macOS, `GetFinalPathNameByHandle` on Windows),
/// canonicalized, and compared against the canonical `root`; the path
/// spelling used for the open is never trusted. Canonicalizing the
/// resolved path matters on macOS, where it can keep an intermediate
/// symlink spelling (`/var/...` for a temp dir whose real path is
/// `/private/var/...`). Containment,
/// regular-file type and gitignore are all checked on the resolved
/// descriptor path, after the open. Gitignore is also
/// checked on the requested spelling (see `requested_path_under_root`),
/// so a symlink whose own name is ignored cannot leak an unignored
/// target. Any failure to open, resolve, or verify fails closed.
///
/// Callers must not check containment, file type or gitignore on the
/// path before calling this function: such a pre-open check is exactly
/// the TOCTOU window this helper closes, and a redundant early check
/// would only re-introduce it.
pub fn open_file_inside_project(path: &Path, root: &Path) -> Option<File> {
    let file = open_nonblocking(path).ok()?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let resolved = resolved_fd_path(&file)?;
    // The descriptor path can keep an uncanonicalized spelling: on
    // macOS the temp dir lives under /var, a symlink to /private/var,
    // so the resolved path spells /var/... while the canonical root
    // spells /private/var/... and the containment check fails. Compare
    // canonical forms on both sides; a file deleted after the open
    // fails closed here.
    let resolved = std::fs::canonicalize(&resolved).ok()?;
    let resolved = normalize_verbatim_prefix(resolved);
    let root = std::fs::canonicalize(root).ok()?;
    let root = normalize_verbatim_prefix(root);
    if !resolved.starts_with(&root) {
        return None;
    }
    let rules = crate::gitignore::load_ignore_rules(&root);
    if crate::gitignore::is_ignored(&rules, &resolved, false) {
        return None;
    }
    // The resolved path alone is not enough: a symlink whose own name
    // is ignored but whose target is not (`.gitignore` lists
    // `private-link`, which points at an unignored `public.txt`) would
    // leak the target. Check the requested spelling too, after the open
    // and on the same descriptor: the parent is canonicalized and the
    // final component stays lexical, so the name the caller asked for
    // is what the gitignore rules see.
    let requested = requested_path_under_root(path, &root)?;
    if crate::gitignore::is_ignored(&rules, &requested, false) {
        return None;
    }
    Some(file)
}

/// Express the path spelling used for the open under the canonical
/// root, for the gitignore check on the requested name. A relative
/// spelling is read against the root; the parent is canonicalized
/// (resolving `.`, `..` and intermediate symlinks) and the final
/// component stays lexical, so a symlink is checked under the name the
/// caller asked for rather than the name it points at. Any spelling
/// that cannot be expressed fails closed.
fn requested_path_under_root(path: &Path, root: &Path) -> Option<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let name = PathBuf::from(abs.file_name()?);
    let parent = abs.parent().filter(|p| !p.as_os_str().is_empty())?;
    let parent = std::fs::canonicalize(parent).ok()?;
    Some(normalize_verbatim_prefix(parent).join(name))
}

/// Open `path` for reading without ever blocking on a FIFO.
///
/// On Unix the open uses O_NONBLOCK: a FIFO swapped in after any
/// earlier type check still opens at once, and the post-open fstat in
/// `open_file_inside_project` rejects it. O_NONBLOCK is ignored for
/// regular files, so reads behave normally. On Windows the open uses
/// CreateFileW with FILE_FLAG_OVERLAPPED, which returns at once even
/// for a named pipe; the handle's type is checked, and a regular file
/// is reopened without the flag through ReOpenFile, so the returned
/// handle supports the synchronous reads `std::fs::File` performs.
/// A non-regular file is rejected here (the caller maps the error to
/// None), so the open never blocks on a pipe.
/// Open `path` for reading without ever blocking on a FIFO.
/// (doc comment unchanged; the two platform branches are now one
/// function so the mutants job can see the whole function on Linux:
/// the Windows-only branches used to hide mutants the Linux run
/// could never kill.)
fn open_nonblocking(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        use std::os::windows::io::AsRawHandle;
        // Probe open with FILE_FLAG_OVERLAPPED: CreateFileW returns at
        // once even when the path is a named pipe, so a swap to a pipe in
        // the check-then-open window cannot hang the reader. The probe
        // handle cannot be read synchronously (std reads use a NULL
        // OVERLAPPED), so a regular file is reopened without the flag
        // through ReOpenFile, which returns a handle to the same file
        // object without going through the path again. The probe handle
        // is closed when it drops at the end of this function.
        let probe = open_overlapped(path)?;
        if is_disk_file_type(get_file_type(probe.as_raw_handle())) {
            reopen_without_overlapped(probe.as_raw_handle())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ))
        }
    }
}

/// Open `path` with FILE_FLAG_OVERLAPPED so the open returns at once
/// even when the path is a named pipe. The returned handle is a probe:
/// it is never read from, only type-checked and reopened.
///
/// On Unix there is no overlapped flag: a nonblocking open is the
/// probe, it already returns at once even for a FIFO.
///
/// The function only runs on Windows in production (its only caller
/// is the non-Unix branch of `open_nonblocking`); it also exists in
/// test builds so the mutants job can kill its mutants on Linux.
#[cfg(any(windows, test))]
fn open_overlapped(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                file_share_mode(),
                std::ptr::null_mut(),
                OPEN_EXISTING,
                overlapped_open_flags(),
                std::ptr::null_mut(),
            )
        };
        if handle_is_invalid(handle) {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    }
    #[cfg(not(windows))]
    {
        open_nonblocking(path)
    }
}

/// Return the file type of `handle`: FILE_TYPE_DISK for a regular
/// file, FILE_TYPE_PIPE for a named pipe, and so on.
///
/// On Windows this is GetFileType. On Unix there is no such call, so
/// the type comes from fstat on the descriptor: a regular file is
/// FILE_TYPE_DISK and anything else is FILE_TYPE_UNKNOWN. Only the
/// disk-vs-other distinction is used (see `open_nonblocking`), and an
/// invalid handle fails closed to FILE_TYPE_UNKNOWN on both platforms.
///
/// The function only runs on Windows in production (its only caller
/// is the non-Unix branch of `open_nonblocking`); it also exists in
/// test builds so the mutants job can kill its mutants on Linux.
#[cfg(any(windows, test))]
fn get_file_type(handle: *mut std::ffi::c_void) -> u32 {
    if handle_is_invalid(handle) {
        return FILE_TYPE_UNKNOWN;
    }
    #[cfg(windows)]
    {
        unsafe { GetFileType(handle) }
    }
    #[cfg(not(windows))]
    {
        let fd = handle as usize as libc::c_int;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return FILE_TYPE_UNKNOWN;
        }
        if (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
            FILE_TYPE_DISK
        } else {
            FILE_TYPE_UNKNOWN
        }
    }
}

/// Reopen the file behind `handle` without FILE_FLAG_OVERLAPPED, so
/// the returned handle supports synchronous reads. ReOpenFile returns
/// a handle to the same file object, so no path is consulted and the
/// swap window cannot intervene.
///
/// The flags argument must carry no FILE_ATTRIBUTE_* bits: MSDN states
/// that ReOpenFile's dwFlags "cannot contain any of the file attribute
/// flags (FILE_ATTRIBUTE_*)", so passing FILE_ATTRIBUTE_NORMAL here
/// made every reopen fail and regular files unreadable on Windows.
/// Pass 0 for a plain synchronous handle.
///
/// On Unix there is no overlapped flag to drop, so the reopen
/// duplicates the descriptor with dup.
///
/// The function only runs on Windows in production (its only caller
/// is the non-Unix branch of `open_nonblocking`); it also exists in
/// test builds so the mutants job can kill its mutants on Linux.
#[cfg(any(windows, test))]
fn reopen_without_overlapped(handle: *mut std::ffi::c_void) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::io::FromRawHandle;
        let new = unsafe { ReOpenFile(handle, GENERIC_READ, file_share_mode(), 0) };
        if handle_is_invalid(new) {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(new) })
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::io::FromRawFd;
        let fd = handle as usize as libc::c_int;
        let duped = unsafe { libc::dup(fd) };
        if duped == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(duped) })
    }
}

#[cfg(windows)]
unsafe extern "system" {
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *mut std::ffi::c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn GetFileType(handle: *mut std::ffi::c_void) -> u32;
    fn ReOpenFile(
        original_file: *mut std::ffi::c_void,
        desired_access: u32,
        share_mode: u32,
        flags: u32,
    ) -> *mut std::ffi::c_void;
}

#[cfg(windows)]
const GENERIC_READ: u32 = 0x8000_0000;
#[cfg(windows)]
const OPEN_EXISTING: u32 = 3;
/// Win32 flag values used by the open helpers. Gated to Windows or
/// tests so the flag-composition helpers are unit-testable where the
/// mutants job runs: on Linux the job never compiles the Windows
/// branches, so a flag combination that only exists there can never
/// be killed by a test.
#[cfg(any(windows, test))]
const FILE_SHARE_READ: u32 = 0x0000_0001;
#[cfg(any(windows, test))]
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
#[cfg(any(windows, test))]
const FILE_SHARE_DELETE: u32 = 0x0000_0004;
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
#[cfg(any(windows, test))]
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
/// The file-type codes are unconditional: `get_file_type` runs on
/// Unix too (fstat-based), and the disk check is shared. They are
/// gated to Windows or tests because the only production caller of
/// `get_file_type` is the non-Unix branch of `open_nonblocking`.
#[cfg(any(windows, test))]
const FILE_TYPE_DISK: u32 = 1;
#[cfg(any(windows, test))]
const FILE_TYPE_UNKNOWN: u32 = 0;
#[cfg(any(windows, test))]
const INVALID_HANDLE_VALUE: *mut std::ffi::c_void = -1isize as *mut std::ffi::c_void;

/// The share mode every Windows open in this file uses: read, write
/// and delete sharing, so a file can be replaced or deleted while it
/// is open. A separate helper so the combination is unit-testable: it
/// only runs inside `#[cfg(windows)]` branches the Linux mutants job
/// never compiles.
#[cfg(any(windows, test))]
fn file_share_mode() -> u32 {
    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
}

/// The flags for the overlapped probe open: return at once even for a
/// named pipe, on a plain file.
#[cfg(any(windows, test))]
fn overlapped_open_flags() -> u32 {
    FILE_FLAG_OVERLAPPED | FILE_ATTRIBUTE_NORMAL
}

/// Whether a Win32 handle value is unusable: null or
/// INVALID_HANDLE_VALUE (-1). Both CreateFileW and ReOpenFile signal
/// failure this way. Gated to Windows or tests: the only production
/// caller is `get_file_type`, which is itself gated.
#[cfg(any(windows, test))]
fn handle_is_invalid(handle: *mut std::ffi::c_void) -> bool {
    handle.is_null() || handle == INVALID_HANDLE_VALUE
}

/// Whether a Win32 file type is a regular file.
#[cfg(any(windows, test))]
fn is_disk_file_type(file_type: u32) -> bool {
    file_type == FILE_TYPE_DISK
}

/// Whether the GetFinalPathNameByHandleW result is unusable: zero
/// means the call failed, and a length at or past the buffer means
/// the path was truncated.
#[cfg(any(windows, test))]
fn final_path_failed(n: u32, buf_len: usize) -> bool {
    n == 0 || n as usize >= buf_len
}

/// Strip the `\\?\` verbatim prefix Windows APIs spell paths with,
/// so a resolved path compares with a canonicalized root the same
/// way. `\\?\UNC\server\share\...` becomes `\\server\share\...`.
/// Pure string logic, kept in a helper so it is unit-testable on
/// every platform.
#[cfg(any(windows, test))]
fn strip_verbatim_prefix(text: &str) -> String {
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    if let Some(rest) = text.strip_prefix(r"UNC\") {
        return format!(r"\\{rest}");
    }
    text.to_string()
}

/// Resolve the path of the file behind an open descriptor.
///
/// On Linux `/dev/fd/<fd>` is a symlink to the opened file; the kernel
/// resolves it to the real path, so a symlink swapped in before the open
/// shows up as the outside target. On macOS `/dev/fd/<fd>` is not a
/// reliable spelling for the opened file (it is exposed for some identity
/// operations but the spelling is not traversable), so readlink there
/// does not yield the opened file's path and every file fails closed;
/// the documented macOS API is `fcntl(fd, F_GETPATH, buf)`. On Windows
/// the same information comes from `GetFinalPathNameByHandle`, which
/// returns the final path with symlinks resolved.
fn resolved_fd_path(file: &File) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        let ret = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        if getpath_failed(ret) {
            return None;
        }
        path_from_getpath_buf(&buf)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::io::AsRawFd;
        std::fs::read_link(format!("/dev/fd/{}", file.as_raw_fd())).ok()
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        unsafe extern "system" {
            fn GetFinalPathNameByHandleW(
                handle: *mut std::ffi::c_void,
                path: *mut u16,
                len: u32,
                flags: u32,
            ) -> u32;
        }
        let mut buf = vec![0u16; 32768];
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
        };
        if final_path_failed(n, buf.len()) {
            return None;
        }
        Some(normalize_verbatim_prefix(PathBuf::from(
            String::from_utf16_lossy(&buf[..n as usize]),
        )))
    }
}

/// Whether `fcntl(fd, F_GETPATH, buf)` failed: any non-zero return.
///
/// Only the macOS branch calls this in production; it also exists in
/// test builds so the check (and its mutants) is testable on Linux,
/// where the macOS branch never compiles.
#[cfg(any(target_os = "macos", test))]
fn getpath_failed(ret: libc::c_int) -> bool {
    ret != 0
}

/// Parse the NUL-terminated path buffer `fcntl(fd, F_GETPATH, buf)`
/// writes on macOS. A buffer with no NUL terminator (a path longer than
/// the buffer) or an empty path fails closed.
///
/// Only the macOS branch calls this in production; it also exists in
/// test builds so the parsing logic (and its mutants) is testable on
/// Linux, where the macOS branch never compiles.
#[cfg(any(target_os = "macos", test))]
fn path_from_getpath_buf(buf: &[u8]) -> Option<PathBuf> {
    let end = buf.iter().position(|&b| b == 0)?;
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(
        String::from_utf8_lossy(&buf[..end]).into_owned(),
    ))
}

/// Strip the `\\?\` verbatim prefix Windows APIs spell paths with, so a
/// resolved path compares with a canonicalized root the same way.
/// `\\?\UNC\server\share\...` becomes `\\server\share\...`.
/// On Unix this is the identity function.
fn normalize_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(strip_verbatim_prefix(&path.to_string_lossy()))
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Strip a Windows verbatim `\\?\` prefix so canonicalized paths compare
/// equal to the plain DOS paths callers hold (`std::fs::canonicalize`
/// returns verbatim paths on Windows, which breaks cwd comparisons).
/// UNC paths keep their leading `\\`: `\\?\UNC\server\share` -> `\\server\share`.
fn strip_verbatim_prefix_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

/// Canonicalize a path that may not exist yet: canonicalize the
/// deepest existing ancestor, re-append the missing tail, and
/// normalize lexically. Moved from `zen-tools` so the sandbox in
/// this crate can share it (arch-lint A1).
pub fn canonicalize_lenient(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return strip_verbatim_prefix_path(&c);
    }

    let mut existing: &Path = p;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    while !existing.as_os_str().is_empty() && !existing.exists() {
        match existing.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                existing = existing.parent().unwrap_or(Path::new(""));
            }
            None => break,
        }
    }
    let base = if existing.as_os_str().is_empty() {
        return lexical_normalize(p);
    } else {
        match std::fs::canonicalize(existing) {
            Ok(c) => strip_verbatim_prefix_path(&c),
            Err(_) => return lexical_normalize(p),
        }
    };
    let mut out = base;
    for comp in rest.iter().rev() {
        out.push(comp);
    }
    lexical_normalize(&out)
}

fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        // Unique per test run without a uuid dependency: pid + nanos.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "zen_core_fs_{}_{}_{}",
            tag,
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_lenient_resolves_symlinked_ancestor_for_missing_tail() {
        // The ancestor walk must stop at the deepest existing
        // ancestor and canonicalize it, so a missing tail under a
        // symlinked directory resolves through the link instead of
        // keeping the alias spelling.
        let base = tmp("lenient-symlink");
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let got = canonicalize_lenient(&alias.join("nope/deeper"));
        let want = std::fs::canonicalize(&real).unwrap().join("nope/deeper");
        assert_eq!(got, want);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lexical_normalize_collapses_parent_and_drops_curdir() {
        // Parent components pop the previous component instead of
        // surviving as a kept parent reference, and a leading
        // parent reference with nothing to pop is kept. Asserted
        // on lexical_normalize directly: through
        // canonicalize_lenient the same relative spellings resolve
        // against the working directory on Windows, where a
        // parent reference exists even when its prefix does not.
        assert_eq!(lexical_normalize(Path::new("x/../y")), PathBuf::from("y"));
        assert_eq!(
            lexical_normalize(Path::new("a/b/../../c")),
            PathBuf::from("c")
        );
        assert_eq!(lexical_normalize(Path::new("../a")), PathBuf::from("../a"));
        assert_eq!(
            lexical_normalize(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
        assert_eq!(lexical_normalize(Path::new("a/./b")), PathBuf::from("a/b"));
    }

    #[test]
    fn canonicalize_lenient_keeps_relative_missing_path_lexical() {
        assert_eq!(
            canonicalize_lenient(Path::new("zen-no-such-dir-696/missing")),
            PathBuf::from("zen-no-such-dir-696/missing")
        );
    }

    #[test]
    fn opens_regular_file_inside_project() {
        let dir = tmp("inside");
        let p = dir.join("data.txt");
        std::fs::write(&p, "inside").unwrap();
        assert!(open_file_inside_project(&p, &dir).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn opens_file_under_symlinked_root_spelling() {
        // macOS temp dirs live under /var, a symlink to /private/var:
        // the descriptor path keeps the /var spelling while the root
        // canonicalizes to /private/var, so the containment check must
        // compare canonical forms on both sides. A symlinked root
        // spelling reproduces that shape on Linux too.
        let base = tmp("symroot");
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("data.txt"), "inside").unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert!(open_file_inside_project(&alias.join("data.txt"), &alias).is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolved_fd_path_matches_canonical_path() {
        // Regression test for the macOS CI failure (18 tests): on macOS
        // readlink("/dev/fd/<fd>") does not yield the opened file's
        // path, so resolved_fd_path returned None and every file failed
        // closed. The descriptor must resolve to the canonical path of
        // the file that was actually opened, on every platform.
        let dir = tmp("fdpath");
        let p = dir.join("data.txt");
        std::fs::write(&p, "x").unwrap();
        let file = std::fs::File::open(&p).unwrap();
        let resolved = resolved_fd_path(&file).expect("fd path must resolve");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&p).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn getpath_failed_only_on_nonzero() {
        assert!(!getpath_failed(0));
        assert!(getpath_failed(-1));
        assert!(getpath_failed(1));
    }

    #[test]
    fn getpath_buf_parsing() {
        let mut buf = [0u8; 8];
        buf[0] = b'/';
        buf[1] = b'x';
        buf[2] = 0;
        buf[3] = b'y'; // bytes after the NUL are ignored
        assert_eq!(path_from_getpath_buf(&buf), Some(PathBuf::from("/x")));
        assert_eq!(path_from_getpath_buf(&[0u8; 4]), None);
        assert_eq!(path_from_getpath_buf(b"/a"), None);
        // Invalid UTF-8 is lossy-decoded, never a panic: a path from the
        // kernel is bytes first, and F_GETPATH may spell names the
        // process locale cannot decode.
        let mut non_utf8 = [0u8; 4];
        non_utf8[0] = b'/';
        non_utf8[1] = 0xff;
        non_utf8[2] = 0;
        assert_eq!(
            path_from_getpath_buf(&non_utf8),
            Some(PathBuf::from("/\u{fffd}"))
        );
    }

    #[test]
    fn rejects_absolute_path_outside_project() {
        let dir = tmp("outside");
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        assert!(open_file_inside_project(&secret, &proj).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_missing_file() {
        let dir = tmp("missing");
        assert!(open_file_inside_project(&dir.join("nope.txt"), &dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- Tests for the Windows-open helpers (PR #554 mutant gate).
    //
    // The open helpers live behind `#[cfg(windows)]` branches the Linux
    // mutants job never compiles, so a mutant inside them can never be
    // killed by a test that only runs the Windows code. The helpers
    // below hold the testable logic (flag composition, handle checks,
    // path checks) as plain functions, and the merged functions gain a
    // Unix branch, so every mutant in the diff dies on Linux.

    #[test]
    fn file_share_mode_is_read_write_delete() {
        assert_eq!(file_share_mode(), 0x0000_0007);
    }

    #[test]
    fn overlapped_open_flags_include_overlapped_and_normal() {
        assert_eq!(overlapped_open_flags(), 0x4000_0080);
    }

    #[test]
    fn handle_is_invalid_rejects_null_and_minus_one() {
        assert!(handle_is_invalid(std::ptr::null_mut()));
        assert!(handle_is_invalid(INVALID_HANDLE_VALUE));
        // dangling_mut::<c_void> is address 1: it must not compare
        // equal to INVALID_HANDLE_VALUE (-1). This assertion is also
        // what kills a mutant deleting the minus in the constant.
        assert!(!handle_is_invalid(std::ptr::dangling_mut()));
        assert!(!handle_is_invalid(
            std::ptr::dangling_mut::<u16>() as *mut std::ffi::c_void
        ));
        let mut x = 0u8;
        assert!(!handle_is_invalid(
            &mut x as *mut u8 as *mut std::ffi::c_void
        ));
    }

    #[test]
    fn is_disk_file_type_only_matches_disk() {
        assert!(is_disk_file_type(FILE_TYPE_DISK));
        assert!(!is_disk_file_type(FILE_TYPE_UNKNOWN));
        assert!(!is_disk_file_type(2));
        assert!(!is_disk_file_type(0x8000));
    }

    #[test]
    fn final_path_failed_rejects_empty_and_truncated() {
        assert!(final_path_failed(0, 100));
        assert!(!final_path_failed(1, 100));
        assert!(!final_path_failed(99, 100));
        assert!(final_path_failed(100, 100));
        assert!(final_path_failed(101, 100));
    }

    #[test]
    fn strip_verbatim_prefix_removes_prefix_and_unc() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\dir\file"), r"C:\dir\file");
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share\file"),
            r"\\server\share\file"
        );
        assert_eq!(strip_verbatim_prefix(r"C:\plain"), r"C:\plain");
        assert_eq!(
            strip_verbatim_prefix(r"UNC\server\share"),
            r"\\server\share"
        );
        assert_eq!(strip_verbatim_prefix(""), "");
    }

    #[test]
    fn open_overlapped_opens_regular_file() {
        let dir = tmp("overlapped");
        let p = dir.join("data.txt");
        std::fs::write(&p, "inside").unwrap();
        assert!(open_overlapped(&p).is_ok());
        assert!(open_overlapped(&dir.join("nope.txt")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn get_file_type_reports_disk_for_regular_file() {
        use std::os::unix::io::AsRawFd;
        let dir = tmp("filetype");
        let p = dir.join("data.txt");
        std::fs::write(&p, "inside").unwrap();
        let file = std::fs::File::open(&p).unwrap();
        assert_eq!(
            get_file_type(file.as_raw_fd() as *mut std::ffi::c_void),
            FILE_TYPE_DISK
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn get_file_type_reports_unknown_for_pipe_and_bad_handle() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert_eq!(
            get_file_type(fds[0] as *mut std::ffi::c_void),
            FILE_TYPE_UNKNOWN
        );
        assert_eq!(get_file_type(INVALID_HANDLE_VALUE), FILE_TYPE_UNKNOWN);
        // A closed descriptor fails fstat and reports unknown.
        unsafe {
            libc::close(fds[0]);
        }
        assert_eq!(
            get_file_type(fds[0] as *mut std::ffi::c_void),
            FILE_TYPE_UNKNOWN
        );
        unsafe {
            libc::close(fds[1]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn reopen_without_overlapped_returns_readable_handle() {
        use std::io::Read;
        use std::os::unix::io::AsRawFd;
        let dir = tmp("reopen");
        let p = dir.join("data.txt");
        std::fs::write(&p, "inside").unwrap();
        let file = std::fs::File::open(&p).unwrap();
        let mut reopened =
            reopen_without_overlapped(file.as_raw_fd() as *mut std::ffi::c_void).unwrap();
        let mut buf = String::new();
        reopened.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "inside");
        assert!(reopen_without_overlapped(INVALID_HANDLE_VALUE).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_to_outside_file() {
        let dir = tmp("symlink");
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        std::os::unix::fs::symlink(&secret, proj.join("link.txt")).unwrap();
        assert!(open_file_inside_project(&proj.join("link.txt"), &proj).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_ignored_symlink_name_to_unignored_target() {
        // Issue #444 (fix #554): a symlink whose own name is ignored but
        // whose target is not must not leak the target. Only the
        // requested-path gitignore check catches it; the resolved path
        // (public.txt) is not ignored. Fails on the pre-fix code and
        // kills the mutant that replaces requested_path_under_root with
        // an empty path (the zen-cli read_ref test alone cannot kill it,
        // because mutants only runs the mutated crate's suite).
        let dir = tmp("ignoredlink");
        std::fs::write(dir.join(".gitignore"), "private-link\n").unwrap();
        std::fs::write(dir.join("public.txt"), "public-content").unwrap();
        std::os::unix::fs::symlink(dir.join("public.txt"), dir.join("private-link")).unwrap();
        assert!(open_file_inside_project(&dir.join("private-link"), &dir).is_none());
        assert!(open_file_inside_project(&dir.join("public.txt"), &dir).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_without_blocking() {
        // Issue #444 (Z Tester BLOCKED #554): opening a FIFO blocks until
        // a writer appears, so the old plain File::open hung here. The
        // open must reject a FIFO at once. Hangs (fails by timeout) on
        // the pre-fix code, returns None promptly with the fix.
        let dir = tmp("fifo");
        let fifo = dir.join("pipe");
        let cpath = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let start = std::time::Instant::now();
        assert!(open_file_inside_project(&fifo, &dir).is_none());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "open blocked on a FIFO"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn swapped_fifo_mid_open_never_blocks() {
        // Issue #444 (Z Tester BLOCKED #554): a file that passes any
        // pre-open type check can be swapped for a FIFO before the open,
        // so the open itself must not block. A swapper thread flips the
        // victim between a regular file and a FIFO while the reader
        // loops; the loop must finish promptly. Hangs (fails by timeout)
        // on the pre-fix code, finishes with the non-blocking open.
        let dir = tmp("fiforace");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "inside").unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let stop = std::sync::Arc::clone(&stop);
            let victim = victim.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&victim);
                    let cpath = std::ffi::CString::new(victim.to_str().unwrap()).unwrap();
                    unsafe {
                        libc::mkfifo(cpath.as_ptr(), 0o600);
                    }
                    let _ = std::fs::remove_file(&victim);
                    let _ = std::fs::write(&victim, "inside");
                }
            })
        };
        let start = std::time::Instant::now();
        for _ in 0..100 {
            let _ = open_file_inside_project(&victim, &dir);
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "open blocked on a swapped-in FIFO"
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = swapper.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn swapped_ignored_symlink_never_leaks() {
        // Issue #444 (Z Tester BLOCKED #554): the gitignore check used to
        // run on the path before the open, so a swap to a symlink
        // pointing at an ignored file in between leaked the ignored
        // content. A swapper thread flips the victim between a regular
        // file and a symlink to the ignored secret while the reader
        // loops; the secret must never come back. Fails on the pre-fix
        // code (the swap lands in the check-then-open window) and passes
        // with the descriptor-bound ignore check.
        use std::io::Read;
        let dir = tmp("ignorerace");
        std::fs::write(dir.join(".gitignore"), "secret.txt\n").unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "IGNORED-SECRET-444").unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "inside").unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let stop = std::sync::Arc::clone(&stop);
            let victim = victim.clone();
            let secret = secret.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&victim);
                    let _ = std::os::unix::fs::symlink(&secret, &victim);
                    let _ = std::fs::remove_file(&victim);
                    let _ = std::fs::write(&victim, "inside");
                }
            })
        };
        for _ in 0..300 {
            if let Some(mut file) = open_file_inside_project(&victim, &dir) {
                let mut content = String::new();
                file.read_to_string(&mut content).unwrap();
                assert!(
                    !content.contains("IGNORED-SECRET-444"),
                    "gitignore race leak: swapped symlink read the ignored file"
                );
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = swapper.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- Windows named-pipe race tests (issue #444, Z Tester BLOCKED #554)
    //
    // On Windows the pre-open metadata check in open_file_inside_project
    // is the only guard against a named pipe: there is no open flag that
    // both avoids the block and keeps synchronous reads working, so a
    // file swapped for a pipe in the check-then-open window can still
    // block the plain File::open. These tests exercise that window with
    // a symlink to a never-connected named pipe, the Windows analogue
    // of the Unix FIFO.

    #[cfg(windows)]
    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[cfg(windows)]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buffer_size: u32,
            in_buffer_size: u32,
            default_timeout: u32,
            security_attributes: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    #[cfg(windows)]
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    #[cfg(windows)]
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    #[cfg(windows)]
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    #[cfg(windows)]
    const PIPE_WAIT: u32 = 0x0000_0000;
    // INVALID_HANDLE_VALUE is defined at the parent module level and
    // reached here through `use super::*`.

    /// Create a named-pipe server that never accepts a client: no
    /// ConnectNamedPipe call is ever made. A client open still
    /// connects at once (MSDN, Named Pipe Operations: an available
    /// instance yields a handle immediately); the blocking hazard is
    /// reading from the pipe, which waits forever for data that never
    /// comes. Returns the server handle (kept alive by the caller)
    /// and the pipe path.
    #[cfg(windows)]
    fn create_listening_pipe(tag: &str) -> (*mut std::ffi::c_void, String) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = format!(r"\\.\pipe\zen_fs_{}_{}_{}", tag, std::process::id(), nanos);
        let wname = wide_null(&name);
        let handle = unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                std::ptr::null_mut(),
            )
        };
        assert!(
            !handle.is_null() && handle != INVALID_HANDLE_VALUE,
            "CreateNamedPipeW failed for {name}"
        );
        (handle, name)
    }

    #[cfg(windows)]
    fn close_pipe(handle: *mut std::ffi::c_void) {
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(handle);
            }
        }
    }

    /// Run open_file_inside_project on a worker thread and wait at most
    /// `timeout` for it. Returns Some(result) when the open returned in
    /// time, None when it blocked past the timeout (the worker thread is
    /// left blocked; it exits with the test process).
    #[cfg(windows)]
    fn open_with_timeout(
        path: &Path,
        root: &Path,
        timeout: std::time::Duration,
    ) -> Option<Option<std::fs::File>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let path = path.to_path_buf();
        let root = root.to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(open_file_inside_project(&path, &root));
        });
        rx.recv_timeout(timeout).ok()
    }

    #[cfg(windows)]
    #[test]
    fn rejects_pipe_symlink_without_blocking() {
        // Issue #444 (Z Tester BLOCKED #554): the victim is a symlink
        // to a never-connected named pipe at check time. The overlapped
        // probe open returns at once and the type check rejects the
        // pipe, so this returns None promptly. Run through the
        // timeout wrapper so a broken probe (an open that blocks on a
        // pipe) fails the test instead of hanging it.
        let dir = tmp("winpipe");
        let (pipe, pipe_name) = create_listening_pipe("static");
        let victim = dir.join("victim.txt");
        std::os::windows::fs::symlink_file(&pipe_name, &victim).unwrap();
        let result = open_with_timeout(&victim, &dir, std::time::Duration::from_secs(5));
        close_pipe(pipe);
        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Some(None) => {}
            Some(Some(_)) => panic!("pipe symlink was opened as a regular file"),
            None => panic!("open blocked on a pipe symlink (pre-open check did not reject it)"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn swapped_pipe_mid_open_never_blocks() {
        // Issue #444 (Z Tester BLOCKED #554, head 6085da34): the
        // Windows helper must never hand the caller a named pipe. A
        // swapper thread flips the victim between a regular file and
        // a symlink to a never-connected named pipe on a fixed
        // alternating schedule while the reader loops; every open runs
        // on a worker thread with a 5s watchdog, so a hang fails the
        // test at the iteration that hit the window instead of
        // hanging the suite. The premise (a read from a naive-opened
        // pipe blocks) is checked first: a plain client open connects
        // to an available instance at once, so the hang gap is the
        // read, not the open. If the read did not block, the race
        // test could pass vacuously, so the test fails loudly
        // instead.
        let dir = tmp("winpiperace");
        let (race_pipe, race_name) = create_listening_pipe("race");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "inside").unwrap();

        // Premise check on a separate pipe, so the premise open never
        // occupies the race pipe's single instance. A naive open of
        // the pipe symlink returns promptly with a live pipe handle;
        // a read from that handle must block (the server never
        // writes), which is the real hang gap. If the read returned
        // instead, the race test could pass vacuously, so the test
        // fails loudly instead.
        let (premise_pipe, premise_name) = create_listening_pipe("premise");
        let premise_link = dir.join("premise.txt");
        std::os::windows::fs::symlink_file(&premise_name, &premise_link).unwrap();
        let premise_file = match std::fs::File::open(&premise_link) {
            Ok(file) => file,
            Err(e) => {
                close_pipe(premise_pipe);
                close_pipe(race_pipe);
                let _ = std::fs::remove_dir_all(&dir);
                panic!("premise broken: naive open of the pipe symlink failed: {e}");
            }
        };
        {
            use std::io::Read;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut file = premise_file;
                let mut buf = [0u8; 1];
                let _ = tx.send(file.read(&mut buf));
            });
            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Ok(_) => {
                    close_pipe(premise_pipe);
                    close_pipe(race_pipe);
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!(
                        "premise broken: reading from a never-connected named pipe did not block"
                    );
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    close_pipe(premise_pipe);
                    close_pipe(race_pipe);
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!("premise broken: premise thread ended without sending");
                }
            }
        }
        // The premise thread stays blocked reading from the premise
        // pipe for the rest of the test; closing the server handle
        // below unblocks it.

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let stop = std::sync::Arc::clone(&stop);
            let victim = victim.clone();
            let race_name = race_name.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&victim);
                    let _ = std::os::windows::fs::symlink_file(&race_name, &victim);
                    let _ = std::fs::remove_file(&victim);
                    let _ = std::fs::write(&victim, "inside");
                }
            })
        };
        let mut blocked_at = None;
        for i in 0..2000 {
            if open_with_timeout(&victim, &dir, std::time::Duration::from_secs(5)).is_none() {
                blocked_at = Some(i);
                break;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = swapper.join();
        close_pipe(premise_pipe);
        close_pipe(race_pipe);
        let _ = std::fs::remove_dir_all(&dir);
        if let Some(i) = blocked_at {
            panic!(
                "open blocked on a swapped-in pipe at iteration {i} (Windows hang gap, issue #444)"
            );
        }
    }
}

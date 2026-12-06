//! Safe wrappers around Linux mount/hostname/euid syscalls, /proc/self/mountinfo,
//! and CSPRNG bytes from /dev/urandom.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const MS_RDONLY: u64 = 1;
const MS_REMOUNT: u64 = 32;
const MS_BIND: u64 = 4096;
const MNT_DETACH: i32 = 2;

unsafe extern "C" {
    fn mount(
        source: *const libc_char,
        target: *const libc_char,
        filesystemtype: *const libc_char,
        mountflags: u64,
        data: *const core::ffi::c_void,
    ) -> i32;
    fn umount2(target: *const libc_char, flags: i32) -> i32;
    fn geteuid() -> u32;
    fn sethostname(name: *const libc_char, len: usize) -> i32;
    fn gethostname(name: *mut libc_char, len: usize) -> i32;
}

#[allow(non_camel_case_types)]
type libc_char = core::ffi::c_char;

/// Returns true if running as root (effective UID 0).
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and never fails.
    unsafe { geteuid() == 0 }
}

/// Fill `buf` with cryptographically secure random bytes from `/dev/urandom`.
pub fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(buf)
}

/// Current kernel hostname.
pub fn current_hostname() -> io::Result<String> {
    let mut buf = [0u8; 256];
    // SAFETY: valid writable buffer with exact length.
    let rc = unsafe { gethostname(buf.as_mut_ptr().cast::<libc_char>(), buf.len()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..nul]).into_owned())
}

/// Set the live kernel (transient) hostname without modifying `/etc/hostname`.
pub fn set_live_hostname(name: &str) -> io::Result<()> {
    let bytes = name.as_bytes();
    // SAFETY: valid pointer and exact byte length.
    let rc = unsafe { sethostname(bytes.as_ptr().cast::<libc_char>(), bytes.len()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Parse `/proc/self/mountinfo` and return every currently mounted target path.
pub fn active_mount_targets() -> io::Result<HashSet<PathBuf>> {
    let text = fs::read_to_string("/proc/self/mountinfo")?;
    Ok(parse_mountinfo(&text))
}

/// Pure parser for `/proc/self/mountinfo` (field 5 is the mount point, octal-escaped).
pub fn parse_mountinfo(text: &str) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    for line in text.lines() {
        let mut fields = line.split(' ');
        // mount_id, parent_id, major:minor, root, mount_point
        let Some(mp) = fields.nth(4) else { continue };
        out.insert(PathBuf::from(unescape_mount_path(mp)));
    }
    out
}

fn unescape_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let (Some(a), Some(b), Some(c)) = (
                oct(bytes[i + 1]),
                oct(bytes[i + 2]),
                oct(bytes[i + 3]),
            ) {
                out.push((a << 6) | (b << 3) | c);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn oct(b: u8) -> Option<u8> {
    if (b'0'..=b'7').contains(&b) {
        Some(b - b'0')
    } else {
        None
    }
}

fn path_to_cstring(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

/// Resolve symlinks on a mount target (e.g. `/sys/class/dmi/id/product_uuid` ->
/// `/sys/devices/virtual/dmi/id/product_uuid`) so it matches `/proc/self/mountinfo`.
pub fn canonical_target(target: &Path) -> PathBuf {
    fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())
}

/// Bind-mount `source` file over `target` file and remount it read-only.
/// If `target` already has any active bind-mounts, they are all unmounted first to avoid stacking.
pub fn bind_mount_readonly(source: &Path, target: &Path) -> io::Result<()> {
    let canon = canonical_target(target);
    unmount_all(&canon)?;

    // Match the original target's permissions (e.g. 0400 for serials/UUID, 0444 for model strings)
    // so masking never exposes root-only attributes to unprivileged users.
    if let Ok(meta) = fs::metadata(&canon) {
        let mode = meta.permissions().mode() & 0o444;
        let _ = fs::set_permissions(source, fs::Permissions::from_mode(mode));
    }

    let src = path_to_cstring(source)?;
    let dst = path_to_cstring(&canon)?;
    let empty = CStr::from_bytes_with_nul(b"\0").unwrap();

    // SAFETY: valid NUL-terminated C strings passed to Linux mount(2).
    let rc = unsafe {
        mount(
            src.as_ptr(),
            dst.as_ptr(),
            empty.as_ptr(),
            MS_BIND,
            core::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    // Lock the bind mount read-only.
    // SAFETY: valid NUL-terminated C string passed to Linux mount(2).
    let rc_ro = unsafe {
        mount(
            core::ptr::null(),
            dst.as_ptr(),
            empty.as_ptr(),
            MS_BIND | MS_REMOUNT | MS_RDONLY,
            core::ptr::null(),
        )
    };
    if rc_ro != 0 {
        let err = io::Error::last_os_error();
        let _ = unmount_path(&canon);
        return Err(err);
    }

    Ok(())
}

/// Unmount every stacked bind-mount at `target`, returning how many layers were removed.
pub fn unmount_all(target: &Path) -> io::Result<usize> {
    let canon = canonical_target(target);
    let mut removed = 0usize;
    // Cap at 32 iterations as a safety guard against unexpected mount table anomalies.
    for _ in 0..32 {
        let active = active_mount_targets()?;
        if !active.contains(&canon) {
            break;
        }
        unmount_path(&canon)?;
        removed += 1;
    }
    Ok(removed)
}

/// Unmount a bind-mounted target path (uses lazy MNT_DETACH fallback if busy).
pub fn unmount_path(target: &Path) -> io::Result<()> {
    let dst = path_to_cstring(target)?;
    // SAFETY: valid NUL-terminated C string passed to Linux umount2(2).
    let rc = unsafe { umount2(dst.as_ptr(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let first_err = io::Error::last_os_error();
    // If busy (EBUSY = 16), retry with MNT_DETACH so restore still succeeds cleanly.
    if first_err.raw_os_error() == Some(16) {
        let rc2 = unsafe { umount2(dst.as_ptr(), MNT_DETACH) };
        if rc2 == 0 {
            return Ok(());
        }
        return Err(io::Error::last_os_error());
    }
    Err(first_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountinfo_targets_and_octal_escapes() {
        let sample = "\
25 1 0:21 / /sys rw,nosuid,nodev,noexec,relatime shared:6 - sysfs sysfs rw
412 25 0:24 /idmask/dmi/product_uuid /sys/class/dmi/id/product_uuid ro,nosuid,nodev shared:18 - tmpfs tmpfs rw
413 25 0:24 /idmask/my\\040file /mnt/my\\040mount ro - tmpfs tmpfs rw
";
        let set = parse_mountinfo(sample);
        assert!(set.contains(Path::new("/sys/class/dmi/id/product_uuid")));
        assert!(set.contains(Path::new("/mnt/my mount")));
        assert!(!set.contains(Path::new("/etc/machine-id")));
    }
}

//! Gives the machine what belongs to one start of the app: the time, fresh randomness, the home disk and the
//! workspace. All of it comes with the app's first request, so that a machine saved before that fits every start.
//! System calls instead of starting `date`, `mount`, `mkdir` and `ln`: under the phone's interpreter every
//! started program costs some 70 ms.
use std::ffi::{c_void, CString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::ptr::null;
use std::thread::sleep;
use std::time::Duration;

use libc::{c_ulong, MS_NODEV, MS_RDONLY, MS_REMOUNT};

type Done<T = ()> = Result<T, String>;

#[repr(C)]
struct Entropy {
    bits: i32,
    size: i32,
    bytes: [u8; 64],
}

const RNDADDENTROPY: i32 = 0x4008_5203;
const RNDRESEEDCRNG: i32 = 0x5207;
pub const WORKSPACE: &str = "/root/workspace";
/// The phone's workspace folder over virtio 9p, with names, attributes and file contents cached
/// (cache=0x3: file and metadata caching, no write-back, so writes and name changes still reach the
/// phone before they return). Larger msize means fewer 9p round trips. The kernel never learns what
/// the phone side changes, so workspace.rs renews the mount between requests.
const WORKSPACE_OPTIONS: &str = "trans=virtio,version=9p2000.L,cache=0x3";

/// A loaded machine has the random generator of the moment it was saved: until the kernel next
/// reseeds by itself, every start from that state would hand out the same numbers.
fn reseed(seed: &[u8]) -> Done {
    let mut entropy = Entropy { bits: 0, size: 0, bytes: [0; 64] };
    let size = seed.len().min(entropy.bytes.len());
    if size == 0 {
        return Ok(());
    }
    entropy.bytes[..size].copy_from_slice(&seed[..size]);
    entropy.size = size as i32;
    entropy.bits = entropy.size * 8;
    let mut pool = OpenOptions::new().write(true).open("/dev/urandom").map_err(|_| "random device")?;
    let credited = size >= 32
        && unsafe { libc::ioctl(pool.as_raw_fd(), RNDADDENTROPY as _, &entropy as *const Entropy) } == 0
        && unsafe { libc::ioctl(pool.as_raw_fd(), RNDRESEEDCRNG as _) } == 0;
    // Mixed in uncredited at least.
    if !credited {
        pool.write_all(&entropy.bytes[..size]).map_err(|_| "random device")?;
    }
    Ok(())
}

fn c(text: &str) -> CString {
    // Without what follows a zero byte, as the kernel would read it.
    CString::new(text.split('\0').next().unwrap_or_default()).unwrap_or_default()
}

fn mount_fs(source: &str, target: &str, fstype: &str, flags: c_ulong, data: &str) -> bool {
    let (source, target, fstype, data) = (c(source), c(target), c(fstype), c(data));
    unsafe { libc::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, data.as_ptr() as *const c_void) == 0 }
}

/// `mount -o remount,rw /` or `remount,ro`.
fn remount_root(read_only: bool) -> Done {
    let target = c("/");
    let flags = MS_REMOUNT | if read_only { MS_RDONLY } else { 0 };
    if unsafe { libc::mount(null(), target.as_ptr(), null(), flags, null()) } != 0 {
        return Err("remount /".into());
    }
    Ok(())
}

/// Whether something is mounted at `path` (`mountpoint -q`).
pub fn mountpoint(path: &str) -> bool {
    let Ok(table) = fs::read_to_string("/proc/self/mountinfo") else { return false };
    table.lines().any(|line| line.split(' ').nth(4) == Some(path))
}

fn exists(path: &str) -> bool {
    fs::metadata(path).is_ok()
}

fn is_link(path: &str) -> bool {
    fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false)
}

fn make_dirs(path: &str) -> Done {
    fs::create_dir_all(path).map_err(|_| path.into())
}

/// The block device whose serial QEMU set to `serial`.
fn disk(serial: &str) -> Option<String> {
    let mut found = None;
    for entry in fs::read_dir("/sys/block").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("vd") {
            continue;
        }
        let text = fs::read_to_string(format!("/sys/block/{name}/serial")).unwrap_or_default();
        if text.lines().next() == Some(serial) {
            found = Some(format!("/dev/{name}"));
        }
    }
    found
}

/// The home folder: a disk of its own that the app keeps between starts (installed tools, npm's
/// global packages, settings in dot folders). Mounted here and not at boot, so a saved machine never
/// holds any of its contents in memory. Without it /root stays the read-only folder of the system disk.
fn mount_home() -> Done {
    let Some(home) = disk("dsh-home") else { return Ok(()) };
    if mountpoint("/root") || !mount_fs(&home, "/root", "ext4", MS_NODEV, "noinit_itable,errors=remount-ro") {
        return Ok(());
    }
    if !exists("/root/.profile") {
        let _ = Command::new("/bin/cp").args(["-a", "/etc/skel/.", "/root/"]).status();
        if fs::set_permissions("/root", fs::Permissions::from_mode(0o700)).is_err() {
            return Err("/root".into());
        }
    }
    make_dirs(WORKSPACE)?;
    make_dirs("/root/.local/bin")?;
    // npm -g puts packages and their commands under ~/.local (on PATH), its cache beside them on this
    // disk rather than in the workspace. The user file wins over the system disk's global npmrc.
    // The app can be ended at any moment: what is written waits 5 s in memory, not Linux's usual 30.
    for (setting, value) in [("dirty_expire_centisecs", "500\n"), ("dirty_writeback_centisecs", "100\n")] {
        if fs::write(format!("/proc/sys/vm/{setting}"), value).is_err() {
            return Err(setting.into());
        }
    }
    if !exists("/root/.npmrc") && fs::write("/root/.npmrc", "prefix=/root/.local\ncache=/root/.npm\n").is_err() {
        return Err("/root/.npmrc".into());
    }
    Ok(())
}

/// Makes `alias`, the phone's own path of the workspace, a link to it. True when that took writing
/// to the system disk.
fn link_alias(alias: &str, written: bool) -> Done<bool> {
    if is_link(alias) {
        if fs::read_link(alias).ok().as_deref() != Some(Path::new(WORKSPACE)) {
            return Err("workspace link".into());
        }
        return Ok(false);
    }
    let parent = Path::new(alias).parent().and_then(Path::to_str).unwrap_or("/");
    let in_memory = ["/private/", "/var/mobile/", "/Users/"].iter().any(|p| alias.starts_with(p));
    if in_memory && (!alias.starts_with("/Users/") || mountpoint("/Users")) {
        // In memory: nothing of the system disk changes.
        make_dirs(parent)?;
        if symlink(WORKSPACE, alias).is_err() {
            return Err("workspace link".into());
        }
        return Ok(false);
    }
    if !written {
        remount_root(false)?;
    }
    make_dirs(parent)?;
    if fs::metadata(alias).map(|m| m.is_dir()).unwrap_or(false) && fs::remove_dir(alias).is_err() {
        return Err("workspace link".into());
    }
    if symlink(WORKSPACE, alias).is_err() {
        return Err("workspace link".into());
    }
    Ok(true)
}

fn mount_workspace() -> bool {
    let options = WORKSPACE_OPTIONS;
    mount_fs("workspace", WORKSPACE, "9p", 0, &format!("{options},msize=524288")) || mount_fs("workspace", WORKSPACE, "9p", 0, options)
}

/// Has the kernel drop the names it caches for the workspace that nothing holds: a remount that
/// changes nothing, which shrinks that one mount's dentry cache. Its inodes stay, with attributes and
/// contents, and a later lookup takes one again only if the phone reports the same 9p version for the
/// file (modification second and size).
pub fn forget() -> bool {
    let target = c(WORKSPACE);
    unsafe { libc::mount(null(), target.as_ptr(), null(), MS_REMOUNT, null()) == 0 }
}

/// How many times a mount table lists the workspace.
fn workspace_mounts(table: &str) -> usize {
    table.lines().filter(|line| line.split(" - ").nth(1).is_some_and(|rest| rest.starts_with("9p workspace "))).count()
}

/// Whether unmounting the workspace frees its 9p channel for a new mount: it is mounted once here, and
/// no other mount namespace (a sandboxed command still ending) holds a copy of it. The kernel's
/// devtmpfs thread has a namespace of its own, without the workspace.
fn sole_mount() -> bool {
    let Ok(table) = fs::read_to_string("/proc/self/mountinfo") else { return false };
    let (Ok(own), Ok(entries)) = (fs::read_link("/proc/self/ns/mnt"), fs::read_dir("/proc")) else { return false };
    if workspace_mounts(&table) != 1 {
        return false;
    }
    let mut clear = vec![own];
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // Nothing to read: the process has ended meanwhile, and with it its hold on any mount.
        let Ok(ns) = fs::read_link(entry.path().join("ns/mnt")) else { continue };
        if clear.contains(&ns) {
            continue;
        }
        match fs::read_to_string(entry.path().join("mountinfo")) {
            Ok(table) if workspace_mounts(&table) == 0 => clear.push(ns),
            Ok(_) => return false,
            Err(_) => continue,
        }
    }
    true
}

/// Mounts the workspace anew, so names, attributes and contents are all read from the phone again.
/// While something still uses the mount, only forgets the names. Answers f (mounted anew), b (in use:
/// names forgotten), e (could not forget), E (not mounted).
pub fn renew() -> u8 {
    if !mountpoint(WORKSPACE) {
        return if mount_workspace() { b'f' } else { b'E' };
    }
    // A command that has just ended may still be leaving its namespace.
    let mut unmounted = false;
    for _ in 0..20 {
        if sole_mount() && unsafe { libc::umount2(c(WORKSPACE).as_ptr(), 0) } == 0 {
            unmounted = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    if !unmounted {
        return if forget() { b'b' } else { b'e' };
    }
    // The channel is free once the old mount is gone.
    for _ in 0..100 {
        if mount_workspace() {
            return b'f';
        }
        sleep(Duration::from_millis(10));
    }
    b'E'
}

/// Brings the machine to this start of the app. `workspace` is the phone's own path of the workspace. True when
/// the system disk had to be written, which outdates a saved machine.
pub fn resume(now: i64, workspace: &str, seed: &[u8]) -> Done<bool> {
    const SUFFIX: &str = "/Documents/workspace";
    if !workspace.starts_with('/') || !workspace.ends_with(SUFFIX) || workspace.len() <= SUFFIX.len() {
        return Err("workspace".into());
    }
    reseed(seed)?;
    // A machine loaded from a saved state still has the clock of the moment it was saved.
    set_clock(now)?;
    mount_home()?;
    // Mounted already when an earlier request got this far and no further.
    if !mountpoint(WORKSPACE) && !mount_workspace() {
        return Err("workspace mount".into());
    }
    // The sandbox makes the root read-only and grants the canonical workspace mount.
    // Bind aliases can retain the read-only flag. Symlinks resolve to one mount.
    let alternate = if let Some(rest) = workspace.strip_prefix("/private").filter(|r| r.starts_with("/var/")) {
        Some(rest.to_string())
    } else if workspace.starts_with("/var/") {
        Some(format!("/private{workspace}"))
    } else {
        None
    };
    let mut written = false;
    for alias in std::iter::once(workspace).chain(alternate.as_deref()) {
        written |= link_alias(alias, written)?;
    }
    if written {
        remount_root(true)?;
    }
    Ok(written)
}

pub fn set_clock(now: i64) -> Done {
    let time = libc::timespec { tv_sec: now, tv_nsec: 0 };
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
        return Err("clock".into());
    }
    Ok(())
}

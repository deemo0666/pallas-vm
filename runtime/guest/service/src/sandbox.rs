//! What a command may touch, and the process that sees to it. A command gets the machine's own files read-only
//! with the allowed folders writable in them, a `/tmp`, `/dev` and `/proc` of its own, and none of the other
//! processes in sight. The same profile the DSH engine's own sandbox (dsh-sandbox-local) has bubblewrap build
//! on Linux, narrowed for this machine, where commands run as root.
//!
//! This service builds it with system calls instead of starting bwrap for every command, which under the phone's
//! interpreter took longer than bash itself. Nothing of it is kept between commands: a mount namespace that
//! lasted would hold on to the workspace, which workspace.rs mounts anew between requests.
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::{Error, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::ptr::{null, null_mut};

use libc::{c_char, c_ulong, c_void, MS_BIND, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY};
use serde_json::{json, Value};

use crate::Failure;

/// The capabilities file work needs. With the rest root could remount the read-only root, load modules or read
/// other processes: CHOWN, DAC_OVERRIDE, DAC_READ_SEARCH, FOWNER, FSETID, KILL, SETGID, SETUID, NET_BIND_SERVICE,
/// SYS_CHROOT.
const KEPT: u32 = 0b1111_1111 | 1 << 10 | 1 << 18;
/// Folders of the home disk that no command sees.
const HIDDEN: [&str; 0] = [];
/// What root may change about the whole machine through a `/proc` of its own.
const SETTINGS: [&str; 4] = ["/proc/sys", "/proc/sysrq-trigger", "/proc/irq", "/proc/bus"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

impl Mode {
    pub fn named(name: &str) -> Option<Mode> {
        [Mode::ReadOnly, Mode::WorkspaceWrite, Mode::FullAccess].into_iter().find(|mode| mode.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::ReadOnly => "read-only",
            Mode::WorkspaceWrite => "workspace-write",
            Mode::FullAccess => "danger-full-access",
        }
    }
}

fn real(path: &str) -> Option<String> {
    fs::canonicalize(path).ok().and_then(|found| found.into_os_string().into_string().ok())
}

/// The folders a command may write to; everything else is read-only.
pub struct Sandbox {
    writable: Vec<String>,
}

impl Sandbox {
    pub fn read_only() -> Sandbox {
        Sandbox { writable: Vec::new() }
    }

    /// `roots` may be written besides `workspace`: folders that exist, named by their real path, so that a link
    /// cannot stand for another folder than the one that was allowed. None: no sandbox.
    pub fn of(mode: Mode, workspace: &str, roots: &[String]) -> Result<Option<Sandbox>, Failure> {
        let mut writable: Vec<String> = Vec::new();
        match mode {
            Mode::FullAccess => return Ok(None),
            Mode::ReadOnly => {}
            Mode::WorkspaceWrite => {
                writable.push(real(workspace).unwrap_or_else(|| workspace.to_string()));
                for root in roots {
                    if real(root).as_ref() != Some(root) || !Path::new(root).is_dir() {
                        return Err(Failure::new("guest_writable_folder").with("subject", json!(root)));
                    }
                    writable.push(root.clone());
                }
                // One inside another comes with it.
                writable.sort();
                writable.dedup_by(|next, kept| Path::new(next).starts_with(&*kept));
            }
        }
        Ok(Some(Sandbox { writable }))
    }

    /// Starts `argv` in the sandbox. The process that is returned is the first of a process namespace: when it
    /// ends, the kernel has ended everything else in there. It ends as `argv` does, with 128 + n for signal n.
    pub fn start(&self, argv: &[String], cwd: &str, env: Vec<(String, String)>, stdio: [RawFd; 3]) -> Result<i32, Failure> {
        let not_started = |why: String| Failure::new("guest_not_started").with("subject", json!(why));
        let Some(cwd) = real(cwd).filter(|cwd| Path::new(cwd).is_dir()) else {
            return Err(Failure::new("guest_no_folder").with("subject", json!(cwd)));
        };
        let mut plan = Plan::new(&self.writable, argv, cwd, env).map_err(|_| not_started("nul byte found in provided data".into()))?;
        let (mut said, says) = std::io::pipe().map_err(|error| not_started(error.to_string()))?;
        let pid = crate::run::own(|| match unsafe { libc::syscall(libc::SYS_clone, libc::CLONE_NEWNS | libc::CLONE_NEWPID | libc::SIGCHLD, 0, 0, 0, 0) } {
            0 => unsafe { plan.first(stdio, says.as_raw_fd()) },
            pid => pid as i32,
        });
        if pid < 0 {
            return Err(not_started(Error::last_os_error().to_string()));
        }
        drop(says);
        // Ends without a word when the program has been started.
        let mut trouble = [0u8; 8];
        if said.read_exact(&mut trouble).is_err() {
            return Ok(pid);
        }
        crate::run::disown(pid);
        let number = |at: usize| i32::from_ne_bytes([trouble[at], trouble[at + 1], trouble[at + 2], trouble[at + 3]]);
        let (step, error) = (number(0) as usize, Error::from_raw_os_error(number(4)).to_string());
        if step == Step::Program as usize {
            return Err(not_started(error));
        }
        Err(Failure::new("guest_sandbox_failed").with("subject", json!(format!("{}: {error}", STEPS[step]))))
    }
}

#[derive(Clone, Copy)]
enum Step {
    Root,
    Devices,
    Processes,
    Folders,
    Scratch,
    Hidden,
    Rights,
    Program,
}

const STEPS: [&str; 8] = ["read-only root", "/dev", "/proc", "writable folders", "/tmp", "hidden folders", "rights", "program"];

#[repr(C)]
struct MountAttr {
    set: u64,
    clear: u64,
    propagation: u64,
    userns: u64,
}

// The same on every architecture; the libc crate has them only for some.
const SYS_OPEN_TREE: libc::c_long = 428;
const SYS_MOVE_MOUNT: libc::c_long = 429;
const SYS_CLOSE_RANGE: libc::c_long = 436;
const SYS_MOUNT_SETATTR: libc::c_long = 442;
const OPEN_TREE_CLONE: i32 = 1;
const MOVE_MOUNT_F_EMPTY_PATH: i32 = 4;
const AT_RECURSIVE: i32 = 0x8000;
const ATTR_RDONLY: u64 = 1;
const ATTR_NOSUID: u64 = 2;
const ATTR_NODEV: u64 = 4;
const SAYS: RawFd = 3;

/// All the new process needs, made before there is one: it is a copy of this service with one thread, so between
/// its start and its program it makes system calls and nothing else, no allocation above all.
struct Plan {
    /// A writable folder, and the copy of its mounts.
    writable: Vec<(CString, RawFd)>,
    hidden: Vec<CString>,
    settings: Vec<CString>,
    /// Where the program is looked for.
    programs: Vec<CString>,
    argv: Vec<*const c_char>,
    env: Vec<*const c_char>,
    /// Where it runs: the first of these that is there, and PWD for each. `/tmp` is empty in the sandbox.
    places: Vec<(CString, CString)>,
    /// What the pointers above point to.
    _text: Vec<CString>,
}

impl Plan {
    fn new(writable: &[String], argv: &[String], cwd: String, env: Vec<(String, String)>) -> Result<Plan, std::ffi::NulError> {
        let text = |all: &[&str]| all.iter().map(|one| CString::new(*one)).collect::<Result<Vec<_>, _>>();
        // The last of two of the same name counts.
        let mut env: BTreeMap<String, String> = env.into_iter().collect();
        env.remove("PWD");
        let program = argv[0].as_str();
        let programs = if program.contains('/') { vec![CString::new(program)?] } else {
            let path = env.get("PATH").map_or("/usr/bin:/bin", String::as_str);
            path.split(':').map(|folder| CString::new(format!("{folder}/{program}"))).collect::<Result<_, _>>()?
        };
        let places = [cwd.as_str(), env.get("HOME").map_or("/", String::as_str), "/"].into_iter()
            .map(|place| Ok((CString::new(place)?, CString::new(format!("PWD={place}"))?))).collect::<Result<_, _>>()?;
        let mut held = argv.iter().map(|part| CString::new(part.as_str())).collect::<Result<Vec<_>, _>>()?;
        for (name, value) in &env {
            held.push(CString::new(format!("{name}={value}"))?);
        }
        let mut pointers: Vec<*const c_char> = held.iter().map(|text| text.as_ptr()).collect();
        // PWD goes first, once it is known.
        let mut env = vec![null()];
        env.extend(pointers.drain(argv.len()..));
        env.push(null());
        pointers.push(null());
        Ok(Plan {
            writable: writable.iter().map(|root| Ok((CString::new(root.as_str())?, -1))).collect::<Result<_, _>>()?,
            hidden: text(&HIDDEN)?, settings: text(&SETTINGS)?, programs, argv: pointers, env, places, _text: held,
        })
    }

    /// The namespace's first process: builds the sandbox, starts the program, and waits for it.
    unsafe fn first(&mut self, stdio: [RawFd; 3], says: RawFd) -> ! {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        // This is a copy of the service, the launch key included: not for the program to look into, which is root
        // as well. It has fewer rights than this process, which alone would be enough.
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
        libc::setsid();
        for (at, fd) in stdio.into_iter().enumerate() {
            libc::dup2(fd, at as RawFd);
        }
        libc::dup3(says, SAYS, libc::O_CLOEXEC);
        // Other requests' connections and pipes, which would not end while a copy is open.
        libc::syscall(SYS_CLOSE_RANGE, SAYS + 1, libc::c_uint::MAX, 0);
        // As Rust set them for the service.
        for signal in [libc::SIGPIPE, libc::SIGSEGV, libc::SIGBUS] {
            libc::signal(signal, libc::SIG_DFL);
        }
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, null_mut());
        let mask = libc::umask(0);
        self.build();
        libc::umask(mask);
        let program = libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0) as i32;
        if program == 0 {
            self.program();
        }
        if program < 0 {
            fail(Step::Program);
        }
        libc::syscall(SYS_CLOSE_RANGE, 0, libc::c_uint::MAX, 0);
        loop {
            let mut status = 0;
            let ended = libc::waitpid(-1, &mut status, 0);
            if ended == program {
                libc::_exit(if libc::WIFSIGNALED(status) { 128 + libc::WTERMSIG(status) } else { libc::WEXITSTATUS(status) });
            }
        }
    }

    unsafe fn build(&mut self) {
        // Copied before all is read-only, so each mount in there stays as writable as it was.
        for (root, copy) in &mut self.writable {
            *copy = libc::syscall(SYS_OPEN_TREE, libc::AT_FDCWD, root.as_ptr(), OPEN_TREE_CLONE | AT_RECURSIVE | libc::O_CLOEXEC) as RawFd;
            check(*copy, Step::Folders);
            check(attributes(*copy, c"".as_ptr(), libc::AT_EMPTY_PATH | AT_RECURSIVE, ATTR_NOSUID | ATTR_NODEV), Step::Folders);
        }
        check(attributes(libc::AT_FDCWD, c"/".as_ptr(), AT_RECURSIVE, ATTR_RDONLY | ATTR_NOSUID | ATTR_NODEV), Step::Root);

        // Without the disks, which root could read and write past every mount.
        check(mount(c"tmpfs".as_ptr(), c"/dev".as_ptr(), MS_NOSUID, c"mode=755".as_ptr()), Step::Devices);
        for (path, major, minor) in [(c"/dev/null", 1, 3), (c"/dev/zero", 1, 5), (c"/dev/full", 1, 7), (c"/dev/random", 1, 8),
            (c"/dev/urandom", 1, 9), (c"/dev/tty", 5, 0)] {
            check(libc::mknod(path.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(major, minor)), Step::Devices);
        }
        for (path, target) in [(c"/dev/fd", c"/proc/self/fd"), (c"/dev/stdin", c"/proc/self/fd/0"), (c"/dev/stdout", c"/proc/self/fd/1"),
            (c"/dev/stderr", c"/proc/self/fd/2"), (c"/dev/core", c"/proc/kcore"), (c"/dev/ptmx", c"pts/ptmx")] {
            check(libc::symlink(target.as_ptr(), path.as_ptr()), Step::Devices);
        }
        for path in [c"/dev/shm", c"/dev/pts"] {
            check(libc::mkdir(path.as_ptr(), 0o755), Step::Devices);
        }
        check(mount(c"devpts".as_ptr(), c"/dev/pts".as_ptr(), MS_NOSUID | MS_NOEXEC, c"newinstance,ptmxmode=0666,mode=620".as_ptr()), Step::Devices);

        check(mount(c"proc".as_ptr(), c"/proc".as_ptr(), MS_NOSUID | MS_NODEV | MS_NOEXEC, null()), Step::Processes);
        for path in &self.settings {
            if there(libc::mount(path.as_ptr(), path.as_ptr(), null(), MS_BIND, null()), Step::Processes) {
                check(attributes(libc::AT_FDCWD, path.as_ptr(), 0, ATTR_RDONLY), Step::Processes);
            }
        }

        for (root, copy) in &self.writable {
            check(libc::syscall(SYS_MOVE_MOUNT, *copy, c"".as_ptr(), libc::AT_FDCWD, root.as_ptr(), MOVE_MOUNT_F_EMPTY_PATH) as i32, Step::Folders);
            libc::close(*copy);
        }
        // After the writable folders, which can include /root.
        check(mount(c"tmpfs".as_ptr(), c"/tmp".as_ptr(), MS_NOSUID | MS_NODEV, c"mode=755".as_ptr()), Step::Scratch);
        for path in &self.hidden {
            there(mount(c"tmpfs".as_ptr(), path.as_ptr(), MS_NOSUID | MS_NODEV | MS_RDONLY, c"mode=755".as_ptr()), Step::Hidden);
        }
    }

    unsafe fn program(&mut self) -> ! {
        // Without this, starting any program would give root its rights back.
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), Step::Rights);
        const VERSION_3: u32 = 0x2008_0522;
        let (header, rights) = ([VERSION_3, 0], [KEPT, KEPT, KEPT, 0, 0, 0]);
        check(libc::syscall(libc::SYS_capset, header.as_ptr(), rights.as_ptr()) as i32, Step::Rights);
        for (place, pwd) in &self.places {
            if libc::chdir(place.as_ptr()) == 0 {
                self.env[0] = pwd.as_ptr();
                break;
            }
        }
        // As a shell looks for it: a folder that does not have it is passed over.
        let mut error = libc::ENOENT;
        for program in &self.programs {
            libc::execve(program.as_ptr(), self.argv.as_ptr(), self.env.as_ptr());
            match *libc::__errno_location() {
                libc::ENOENT | libc::ENOTDIR => {}
                libc::EACCES => error = libc::EACCES,
                other => {
                    error = other;
                    break;
                }
            }
        }
        *libc::__errno_location() = error;
        fail(Step::Program)
    }
}

unsafe fn mount(fstype: *const c_char, target: *const c_char, flags: c_ulong, data: *const c_char) -> i32 {
    libc::mount(fstype, target, fstype, flags, data as *const c_void)
}

/// Adds to a mount's restrictions, and cuts it off from the one it was copied from.
unsafe fn attributes(folder: RawFd, path: *const c_char, flags: i32, set: u64) -> i32 {
    let wanted = MountAttr { set, clear: 0, propagation: libc::MS_PRIVATE as u64, userns: 0 };
    libc::syscall(SYS_MOUNT_SETATTR, folder, path, flags, &wanted as *const MountAttr, size_of::<MountAttr>()) as i32
}

unsafe fn check(result: i32, step: Step) {
    if result < 0 {
        fail(step);
    }
}

/// Whether there was anything to mount over.
unsafe fn there(result: i32, step: Step) -> bool {
    if result < 0 && *libc::__errno_location() != libc::ENOENT {
        fail(step);
    }
    result == 0
}

/// Tells the service what went wrong. Whatever has been built ends with this process.
unsafe fn fail(step: Step) -> ! {
    let said = [step as i32, *libc::__errno_location()];
    libc::write(SAYS, said.as_ptr() as *const c_void, 8);
    libc::_exit(1)
}

/// What the engine is told about the sandbox a command ran in; it offers the person a wider one when the
/// command was denied something.
pub fn verdict(mode: Mode, exit: Option<i32>, stderr: &str) -> Value {
    if mode == Mode::FullAccess {
        return json!({ "mode": mode.name(), "denied": false });
    }
    let lowered = if exit.is_some_and(|code| code != 0) { stderr.to_lowercase() } else { String::new() };
    let denied = ["read-only file system", "permission denied"].iter().any(|sign| lowered.contains(sign));
    json!({ "mode": mode.name(), "denied": denied, "enforcement": "full" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_folders_that_exist_by_their_real_name_become_writable() {
        let here = real(".").unwrap();
        let writable = |mode, roots: &[String]| Sandbox::of(mode, &here, roots).map(|sandbox| sandbox.map(|sandbox| sandbox.writable));
        assert_eq!(writable(Mode::WorkspaceWrite, &[here.clone(), format!("{here}/src")]).unwrap().unwrap(), [here.clone()]);
        let above = Path::new(&here).parent().unwrap().to_str().unwrap().to_string();
        assert_eq!(writable(Mode::WorkspaceWrite, &[above.clone()]).unwrap().unwrap(), [above]);
        for wrong in ["/no/such/folder", "/dev/null", &format!("{here}/../{}", here.rsplit('/').next().unwrap())] {
            assert!(writable(Mode::WorkspaceWrite, &[wrong.to_string()]).is_err(), "{wrong}");
        }
        assert!(writable(Mode::ReadOnly, &["/no".into()]).unwrap().unwrap().is_empty());
        assert!(writable(Mode::FullAccess, &[]).unwrap().is_none());
    }

    #[test]
    fn a_denial_is_told_from_another_failure() {
        let read_only = "touch: cannot touch '/x': Read-only file system";
        assert_eq!(verdict(Mode::ReadOnly, Some(1), read_only)["denied"], true);
        assert_eq!(verdict(Mode::ReadOnly, Some(0), read_only)["denied"], false);
        assert_eq!(verdict(Mode::ReadOnly, None, read_only)["denied"], false);
        assert_eq!(verdict(Mode::ReadOnly, Some(1), "no such file")["denied"], false);
        assert_eq!(verdict(Mode::FullAccess, Some(1), read_only)["denied"], false);
    }
}

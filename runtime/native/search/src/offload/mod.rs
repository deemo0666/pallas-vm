//! Commands typed in the Linux guest's bash, run here instead when everything they touch is in
//! the workspace (guest/offload stands in for them and asks the engine, which calls this).
//!
//! Each tool reproduces its guest program exactly for the command lines it accepts and declines
//! the rest; a declined command runs in Linux as if nothing had happened. Declining is always
//! safe, so anything not known to match (an unusual flag, a path outside the workspace, input
//! from a pipe) is declined rather than approximated.
use std::ffi::{c_char, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

mod find;
mod fnmatch;
mod grep;
mod hash;
mod rg;

/// What the engine sends: the command as the guest saw it and where the workspace is on both sides.
#[derive(Clone)]
pub struct Request {
    pub tool: String,
    pub argv: Vec<String>,
    /// The guest's working directory.
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub stdin_tty: bool,
    /// Standard output: "tty", "null", "pipe", or the guest path of a regular file.
    pub stdout: String,
    /// Standard input: "tty", "null", "file", "fifo", "socket" or "other".
    pub stdin: String,
    /// The guest has a global git ignore file (ripgrep would read it).
    pub global_git_ignores: bool,
    /// Guest path prefix → the same folder on the phone.
    pub roots: Vec<(String, PathBuf)>,
    /// Output beyond this many bytes is declined (the command then runs in Linux).
    pub limit: usize,
}

pub enum Answer {
    Declined(String),
    Done { code: i32, stdout: Vec<u8>, stderr: Vec<u8> },
}

pub type Cancel<'a> = &'a (dyn Fn() -> bool + Send + Sync);

pub fn decline<T>(why: impl Into<String>) -> Result<T, Answer> {
    Err(Answer::Declined(why.into()))
}

impl Request {
    pub fn env(&self, key: &str) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The guest path of the regular file standard output goes to, if it does.
    pub fn stdout_file(&self) -> Option<&str> {
        self.stdout.starts_with('/').then_some(self.stdout.as_str())
    }

    /// The C/POSIX locale, which is what the guest's programs run in unless told otherwise.
    pub fn c_locale(&self) -> bool {
        let pick = self.env("LC_ALL").filter(|v| !v.is_empty())
            .or_else(|| self.env("LC_CTYPE").filter(|v| !v.is_empty()))
            .or_else(|| self.env("LANG").filter(|v| !v.is_empty()));
        matches!(pick, None | Some("C") | Some("POSIX"))
    }

    /// The phone's path for a guest path inside the workspace roots, if it is in one.
    fn map(&self, parts: &[String]) -> Option<PathBuf> {
        let absolute = format!("/{}", parts.join("/"));
        for (guest, phone) in &self.roots {
            let rest = if absolute == *guest {
                Some("")
            } else {
                absolute.strip_prefix(guest.as_str()).and_then(|r| r.strip_prefix('/'))
            };
            if let Some(rest) = rest {
                return Some(if rest.is_empty() { phone.clone() } else { phone.join(rest) });
            }
        }
        None
    }

    /// Whether a guest path is above a workspace root (a folder on the way to it).
    fn above_root(&self, parts: &[String]) -> bool {
        let absolute = format!("/{}/", parts.join("/"));
        self.roots.iter().any(|(guest, _)| guest.starts_with(&absolute) || absolute == "//")
    }

    /// A path as the guest command named it, resolved the way the guest's kernel does (links
    /// included, the last one only when `follow`), to the phone's path and the type the guest
    /// sees there (None: does not exist). Declined when it leaves the workspace.
    pub fn resolve(&self, named: &str, follow: bool) -> Result<(PathBuf, Option<Kind>), Answer> {
        if named.is_empty() {
            return decline("empty path");
        }
        let joined = if named.starts_with('/') { named.to_string() } else { format!("{}/{}", self.cwd, named) };
        // A trailing slash or "/." asks for the directory behind a last link.
        let follow = follow || joined.ends_with('/') || joined.ends_with("/.");
        let mut todo: std::collections::VecDeque<String> = joined.split('/').map(str::to_string).collect();
        let mut current: Vec<String> = Vec::new();
        let mut links = 0;
        while let Some(part) = todo.pop_front() {
            match part.as_str() {
                "" | "." => continue,
                ".." => {
                    current.pop();
                    continue;
                }
                _ => {}
            }
            current.push(part);
            let last = todo.iter().all(|p| p.is_empty() || p == ".");
            let Some(phone) = self.map(&current) else {
                if !last && self.above_root(&current) {
                    continue;
                }
                return decline(format!("{named} is outside the workspace"));
            };
            match guest_type(&phone) {
                Some(Kind::Link) if !last || follow => {
                    links += 1;
                    if links > 40 {
                        return decline("too many links");
                    }
                    let Some(target) = link_target(&phone) else { return decline("unreadable link") };
                    current.pop();
                    if target.starts_with('/') {
                        current.clear();
                    }
                    for (i, piece) in target.split('/').enumerate() {
                        todo.insert(i, piece.to_string());
                    }
                }
                Some(Kind::Dir) => {}
                None if last => return Ok((phone, None)),
                None => return Ok((phone, None)),
                Some(kind) if last => return Ok((phone, Some(kind))),
                Some(_) => return decline("not a directory on the way"),
            }
        }
        match self.map(&current) {
            Some(phone) => {
                let kind = guest_type(&phone);
                Ok((phone, kind))
            }
            None => decline(format!("{named} is outside the workspace")),
        }
    }
}

/// Where a link points: a link the guest made is a plain file holding the target.
pub fn link_target(path: &Path) -> Option<String> {
    let meta = path.symlink_metadata().ok()?;
    if meta.file_type().is_symlink() {
        return std::fs::read_link(path).ok()?.to_str().map(str::to_string);
    }
    if meta.len() > 4096 {
        return None;
    }
    String::from_utf8(std::fs::read(path).ok()?).ok()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Dir,
    Link,
    /// Device, pipe or socket node the guest made (kept as a plain file with its mode in an attribute).
    Other,
}

const S_IFMT: u32 = 0o170000;

/// The type the guest sees. QEMU's 9p server (security_model=mapped-xattr) keeps what the guest
/// made that the phone cannot (links, nodes) as plain files with the real mode in
/// `user.virtfs.mode`, little-endian, as wide as the host's mode_t (two bytes on Darwin).
pub fn guest_type(path: &Path) -> Option<Kind> {
    let meta = path.symlink_metadata().ok()?;
    if meta.file_type().is_symlink() {
        return Some(Kind::Link);
    }
    if meta.is_file() {
        if let Some(mode) = virtfs_mode(path) {
            return Some(match mode & S_IFMT {
                0o120000 => Kind::Link,
                0o100000 | 0 => Kind::File,
                0o040000 => Kind::Dir,
                _ => Kind::Other,
            });
        }
        return Some(Kind::File);
    }
    if meta.is_dir() {
        return Some(Kind::Dir);
    }
    Some(Kind::Other)
}

pub fn virtfs_mode(path: &Path) -> Option<u32> {
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn getxattr(path: *const c_char, name: *const c_char, value: *mut u8, size: usize, position: u32, options: i32) -> isize;
        }
        const XATTR_NOFOLLOW: i32 = 1;
        let mut c = path.as_os_str().as_bytes().to_vec();
        c.push(0);
        let mut value = [0u8; 8];
        let got = unsafe {
            getxattr(c.as_ptr() as *const c_char, b"user.virtfs.mode\0".as_ptr() as *const c_char, value.as_mut_ptr(), value.len(), 0, XATTR_NOFOLLOW)
        };
        if got <= 0 {
            return None;
        }
        let mut mode = 0u32;
        for (i, byte) in value.iter().take(got.min(4) as usize).enumerate() {
            mode |= (*byte as u32) << (8 * i);
        }
        return Some(mode);
    }
    #[allow(unreachable_code)]
    {
        let _ = path;
        None
    }
}

/// Collects a command's output, giving up (declining) past the request's limit.
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    limit: usize,
}

impl Output {
    pub fn new(limit: usize) -> Self {
        Output { stdout: Vec::new(), stderr: Vec::new(), limit }
    }
    pub fn out(&mut self, bytes: &[u8]) -> Result<(), Answer> {
        self.stdout.extend_from_slice(bytes);
        if self.stdout.len() > self.limit {
            return decline("output too large");
        }
        Ok(())
    }
    pub fn err(&mut self, text: &str) {
        self.stderr.extend_from_slice(text.as_bytes());
    }
    pub fn done(self, code: i32) -> Result<Answer, Answer> {
        Ok(Answer::Done { code, stdout: self.stdout, stderr: self.stderr })
    }
}

pub fn run(request: &Request, cancel: Cancel) -> Answer {
    if request.argv.iter().any(|a| a.contains('\0')) {
        return Answer::Declined("NUL in argument".into());
    }
    // Colour and line buffering follow a terminal; the guest's commands run without one.
    if request.stdout == "tty" {
        return Answer::Declined("terminal output".into());
    }
    let result = match request.tool.as_str() {
        "sha256sum" | "sha1sum" | "sha512sum" | "md5sum" => hash::run(request, cancel),
        "find" => find::run(request, cancel),
        "grep" => grep::run(request, cancel),
        "rg" => rg::run(request, cancel),
        other => decline(format!("{other} is not run here")),
    };
    match result {
        Ok(answer) | Err(answer) => answer,
    }
}

fn parse_request(text: &[u8]) -> Option<Request> {
    let value: serde_json::Value = serde_json::from_slice(text).ok()?;
    let strings = |v: &serde_json::Value| -> Option<Vec<String>> {
        v.as_array()?.iter().map(|x| x.as_str().map(str::to_string)).collect()
    };
    Some(Request {
        tool: value["tool"].as_str()?.to_string(),
        argv: strings(&value["argv"])?,
        cwd: value["cwd"].as_str()?.to_string(),
        env: value["env"].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default(),
        stdin_tty: value["stdinTty"].as_bool().unwrap_or(false),
        stdout: value["stdout"].as_str().unwrap_or("pipe").to_string(),
        stdin: value["stdin"].as_str().unwrap_or("other").to_string(),
        global_git_ignores: value["gitGlobal"].as_bool().unwrap_or(true),
        roots: value["roots"].as_array()?.iter().filter_map(|pair| {
            Some((pair[0].as_str()?.trim_end_matches('/').to_string(), PathBuf::from(pair[1].as_str()?)))
        }).collect(),
        limit: value["limit"].as_u64().unwrap_or(8 << 20) as usize,
    })
}

/// The answer as one buffer: `D` + reason, or `X` + exit status (i32 BE) + stdout length (u32 BE)
/// + stdout + stderr.
pub fn encode(answer: &Answer) -> Vec<u8> {
    match answer {
        Answer::Declined(why) => [b"D".as_slice(), why.as_bytes()].concat(),
        Answer::Done { code, stdout, stderr } => {
            let mut out = Vec::with_capacity(9 + stdout.len() + stderr.len());
            out.push(b'X');
            out.extend_from_slice(&code.to_be_bytes());
            out.extend_from_slice(&(stdout.len() as u32).to_be_bytes());
            out.extend_from_slice(stdout);
            out.extend_from_slice(stderr);
            out
        }
    }
}

pub fn run_json(text: &[u8], cancel: Cancel) -> Vec<u8> {
    let answer = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match parse_request(text) {
        Some(request) => run(&request, cancel),
        None => Answer::Declined("bad request".into()),
    })) {
        Ok(answer) => answer,
        Err(_) => Answer::Declined("native run failed".into()),
    };
    encode(&answer)
}

/// C entry for the app's native module. `request` is the JSON above; `cancel` points at a byte
/// that turns non-zero when the caller gives up. Returns the encoded answer (length in `size`),
/// released with `dsh_offload_free`.
#[no_mangle]
pub unsafe extern "C" fn dsh_offload(request: *const c_char, cancel: *const AtomicU8, size: *mut usize) -> *mut u8 {
    let cancel_addr = cancel as usize;
    let cancelled = move || cancel_addr != 0 && unsafe { (*(cancel_addr as *const AtomicU8)).load(Ordering::Relaxed) != 0 };
    let answer = run_json(CStr::from_ptr(request).to_bytes(), &cancelled).into_boxed_slice();
    *size = answer.len();
    Box::into_raw(answer) as *mut u8
}

#[no_mangle]
pub unsafe extern "C" fn dsh_offload_free(answer: *mut u8, size: usize) {
    if !answer.is_null() {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(answer, size)));
    }
}

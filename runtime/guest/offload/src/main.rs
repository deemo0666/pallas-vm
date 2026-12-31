//! dsh-offload: stands in for a few system commands in the Linux guest and has the app run them
//! natively when everything they touch is in the workspace, which the phone can read directly.
//!
//! Installed as links named after the commands in a directory of their own (/opt/dsh-tools/offload),
//! first on PATH; the real program is the next one PATH finds.
//! It takes over only when:
//! - the program it would otherwise run is the system's own (`REAL` below; not a script, not
//!   something the person put earlier on PATH, not a path typed out in full),
//! - NO_OFFLOAD is not 1,
//! - the engine gave this command a callback (DSH_OFFLOAD=host:port/token), and
//! - the app accepts the command line. The app declines anything it does not reproduce exactly
//!   (unknown flags, paths outside the workspace, reading standard input ...), and then, as on any
//!   failure to reach it, the real program runs as if this were not here.
use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};
use std::time::Duration;

/// The programs each name stands for. Whatever PATH finds first must be one of these.
const REAL: &[(&str, &[&str])] = &[
    ("rg", &["/opt/dsh-tools/bin/rg"]),
    ("grep", &["/usr/bin/grep", "/bin/grep"]),
    ("find", &["/usr/bin/find", "/bin/find"]),
    ("sha256sum", &["/usr/bin/sha256sum", "/bin/sha256sum"]),
    ("sha1sum", &["/usr/bin/sha1sum", "/bin/sha1sum"]),
    ("sha512sum", &["/usr/bin/sha512sum", "/bin/sha512sum"]),
    ("md5sum", &["/usr/bin/md5sum", "/bin/md5sum"]),
];

/// Environment the app needs to reproduce the command (locale, configuration files).
const PASSED_ENV: &[&str] = &[
    "HOME", "XDG_CONFIG_HOME", "RIPGREP_CONFIG_PATH", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LANG",
    "LANGUAGE", "POSIXLY_CORRECT", "GREP_COLOR", "GREP_COLORS", "TERM", "NO_COLOR",
];

extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn isatty(fd: i32) -> i32;
}

/// What standard input is: "tty", "null", "file", "fifo", "socket" or "other".
fn stdin_kind() -> &'static str {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if unsafe { isatty(0) } == 1 {
        return "tty";
    }
    let Ok(meta) = std::fs::metadata("/proc/self/fd/0") else { return "other" };
    let kind = meta.file_type();
    if kind.is_char_device() {
        let null = std::fs::metadata("/dev/null").map(|n| n.rdev() == meta.rdev()).unwrap_or(false);
        return if null { "null" } else { "other" };
    }
    if kind.is_file() {
        "file"
    } else if kind.is_fifo() {
        "fifo"
    } else if kind.is_socket() {
        "socket"
    } else {
        "other"
    }
}

/// Whether ripgrep would read a global git ignore file here: core.excludesFile in ~/.gitconfig,
/// or $XDG_CONFIG_HOME/git/ignore (~/.config/git/ignore).
fn git_global() -> bool {
    let home = env::var_os("HOME").map(PathBuf::from);
    let xdg = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    if xdg.is_some_and(|x| x.join("git/ignore").exists()) {
        return true;
    }
    match home.map(|h| std::fs::read(h.join(".gitconfig"))) {
        Some(Ok(text)) => String::from_utf8_lossy(&text).to_ascii_lowercase().contains("excludesfile"),
        Some(Err(error)) => error.kind() != io::ErrorKind::NotFound,
        None => false,
    }
}

/// Where standard output goes: "tty", "null", the path of a regular file, or "pipe".
fn stdout_kind() -> String {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if unsafe { isatty(1) } == 1 {
        return "tty".into();
    }
    let Ok(meta) = std::fs::metadata("/proc/self/fd/1") else { return "pipe".into() };
    if meta.file_type().is_char_device() {
        let null = std::fs::metadata("/dev/null").map(|n| n.rdev() == meta.rdev()).unwrap_or(false);
        return if null { "null".into() } else { "tty".into() };
    }
    if meta.is_file() {
        if let Ok(target) = std::fs::read_link("/proc/self/fd/1") {
            if let Some(text) = target.to_str() {
                if text.starts_with('/') && !text.ends_with(" (deleted)") {
                    return text.into();
                }
            }
        }
        return "tty".into();
    }
    "pipe".into()
}
const SIGPIPE: i32 = 13;
const SIG_DFL: usize = 0;

fn debug(message: &str) {
    if env::var_os("DSH_OFFLOAD_DEBUG").is_some_and(|v| v == "1") {
        let _ = writeln!(io::stderr(), "dsh-offload: {message}");
    }
}

/// The program PATH would run if this one were not there.
fn real_program(name: &str) -> Option<PathBuf> {
    let own = env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let path = env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    for dir in env::split_paths(&path) {
        let same = own.as_ref().is_some_and(|own| dir.canonicalize().is_ok_and(|d| d == *own));
        if dir.as_os_str().is_empty() || same {
            continue;
        }
        let candidate = dir.join(name);
        if let Ok(meta) = candidate.metadata() {
            use std::os::unix::fs::PermissionsExt;
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_real(name: &str, invoked: &OsString, real: Option<PathBuf>, args: &[OsString]) -> ! {
    let Some(real) = real else {
        let _ = writeln!(io::stderr(), "{name}: command not found");
        exit(127);
    };
    let error = Command::new(&real).arg0(invoked).args(args).exec();
    let _ = writeln!(io::stderr(), "{name}: {error}");
    exit(126);
}

fn json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Why it declined, or the outcome once it has started writing output.
enum Offload {
    Declined(String),
    Exited(i32),
}

fn offload(name: &str, callback: &str, args: &[String]) -> Offload {
    let Some((address, token)) = callback.split_once('/') else { return Offload::Declined("bad DSH_OFFLOAD".into()) };
    let Ok(cwd) = env::current_dir() else { return Offload::Declined("no working directory".into()) };
    let Some(cwd) = cwd.to_str() else { return Offload::Declined("working directory is not UTF-8".into()) };
    let mut request = String::from("{\"token\":");
    json_string(&mut request, token);
    request.push_str(",\"tool\":");
    json_string(&mut request, name);
    request.push_str(",\"cwd\":");
    json_string(&mut request, cwd);
    request.push_str(",\"argv\":[");
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            request.push(',');
        }
        json_string(&mut request, arg);
    }
    request.push_str("],\"stdinTty\":");
    request.push_str(if unsafe { isatty(0) } == 1 { "true" } else { "false" });
    request.push_str(",\"stdin\":");
    json_string(&mut request, stdin_kind());
    request.push_str(",\"gitGlobal\":");
    request.push_str(if name == "rg" && git_global() { "true" } else { "false" });
    request.push_str(",\"stdout\":");
    json_string(&mut request, &stdout_kind());
    request.push_str(",\"env\":{");
    let mut first = true;
    for key in PASSED_ENV {
        if let Some(value) = env::var_os(key) {
            let Some(value) = value.to_str() else { return Offload::Declined(format!("{key} is not UTF-8")) };
            if !first {
                request.push(',');
            }
            first = false;
            json_string(&mut request, key);
            request.push(':');
            json_string(&mut request, value);
        }
    }
    request.push_str("}}\n");
    let Some(socket) = address.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        return Offload::Declined("bad address".into());
    };
    let mut stream = match TcpStream::connect_timeout(&socket, Duration::from_millis(1500)) {
        Ok(stream) => stream,
        Err(error) => return Offload::Declined(format!("connect: {error}")),
    };
    let _ = stream.set_nodelay(true);
    if stream.write_all(request.as_bytes()).is_err() {
        return Offload::Declined("send failed".into());
    }
    // Frames: one byte of kind, four of length (big-endian), then the bytes.
    // D declined, 1 standard output, 2 standard error, X exit status (i32).
    let mut started = false;
    let mut stdout = io::stdout().lock();
    loop {
        let mut head = [0u8; 5];
        if let Err(error) = stream.read_exact(&mut head) {
            if !started {
                return Offload::Declined(format!("no answer: {error}"));
            }
            let _ = writeln!(io::stderr(), "{name}: lost the app while running natively (NO_OFFLOAD=1 runs it in Linux)");
            return Offload::Exited(2);
        }
        let size = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0u8; size];
        if stream.read_exact(&mut body).is_err() {
            if !started {
                return Offload::Declined("short answer".into());
            }
            let _ = writeln!(io::stderr(), "{name}: lost the app while running natively (NO_OFFLOAD=1 runs it in Linux)");
            return Offload::Exited(2);
        }
        match head[0] {
            b'D' if !started => return Offload::Declined(String::from_utf8_lossy(&body).into_owned()),
            b'1' => {
                started = true;
                if let Err(error) = stdout.write_all(&body) {
                    // ripgrep ends quietly with success on a closed pipe; the C programs are
                    // ended by SIGPIPE, which the default disposition set in main does.
                    if error.kind() == io::ErrorKind::BrokenPipe {
                        return Offload::Exited(0);
                    }
                    return Offload::Exited(2);
                }
            }
            b'2' => {
                started = true;
                let _ = stdout.flush();
                let _ = io::stderr().write_all(&body);
            }
            b'X' if size == 4 => {
                if stdout.flush().is_err() {
                    return Offload::Exited(if name == "rg" { 0 } else { 2 });
                }
                return Offload::Exited(i32::from_be_bytes([body[0], body[1], body[2], body[3]]));
            }
            _ => {
                if !started {
                    return Offload::Declined("unexpected answer".into());
                }
                return Offload::Exited(2);
            }
        }
    }
}

fn main() {
    let mut argv = env::args_os();
    let invoked = argv.next().unwrap_or_default();
    let args: Vec<OsString> = argv.collect();
    let name = Path::new(&invoked).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let real = real_program(&name);
    if name != "rg" {
        // The C programs die of SIGPIPE on a closed pipe; so does this one while standing in for them.
        unsafe { signal(SIGPIPE, SIG_DFL) };
    }
    let allowed = REAL.iter().find(|(n, _)| *n == name).map(|(_, paths)| *paths).unwrap_or(&[]);
    let eligible = (|| {
        if env::var_os("NO_OFFLOAD").is_some_and(|v| v == "1") {
            return Err("NO_OFFLOAD=1".to_string());
        }
        let callback = env::var("DSH_OFFLOAD").map_err(|_| "no callback".to_string())?;
        let real = real.as_ref().ok_or("no real program")?;
        if !allowed.iter().any(|p| Path::new(p) == real) {
            return Err(format!("{} is not the system's {name}", real.display()));
        }
        // A script in the system's place is somebody's own: it runs.
        let mut magic = [0u8; 4];
        std::fs::File::open(real).and_then(|mut f| f.read_exact(&mut magic)).map_err(|e| e.to_string())?;
        if &magic != b"\x7fELF" {
            return Err(format!("{} is not a program", real.display()));
        }
        let text: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(str::to_owned)).collect();
        Ok((callback, text.ok_or("an argument is not UTF-8")?))
    })();
    match eligible {
        Ok((callback, text)) => match offload(&name, &callback, &text) {
            Offload::Exited(code) => {
                debug("ran natively");
                exit(code)
            }
            Offload::Declined(why) => debug(&format!("declined: {why}")),
        },
        Err(why) => debug(&format!("not offered: {why}")),
    }
    run_real(&name, &invoked, real, &args);
}

//! dsh-service: the Linux machine's one long-running program, and its first process. It runs the commands,
//! file reads and searches the app's engine asks for (Embedded/engine/shell-client.mjs), each in a sandbox.
//!
//! It takes one HTTP request per connection, from the app alone, and answers with rows of JSON as they come.
//! Until the first of them (/resume) it holds nothing of this one start of the app, so the machine can be
//! saved at that point and loaded instead of started the next time.
//!
//! It was a Node program with the DSH engine's own sandbox and process packages until 2026-12-28. Under the
//! phone's interpreter that alone cost some 120 MB of the app's memory and most of a start.
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};

mod run;
mod sandbox;
mod start;
mod workspace;

use run::{Client, Job, Start};
use sandbox::Mode;

/// Enough for a request, whose output lies on the heap; every thread's is memory of the phone's.
pub const STACK: usize = 256 << 10;
const ADDRESS: &str = "10.0.2.15:3080";
/// The app reaches this port through QEMU's forward, which arrives from the gateway address. Anything running
/// inside this machine, a sandboxed command included, has another one.
const APP: &str = "10.0.2.2";
const TOOLS: &str = "/opt/dsh-tools";

/// What went wrong, by name. The engine has the words for it (prompts/linux.cjs).
#[derive(Debug)]
pub struct Failure(Value);

impl Failure {
    pub fn new(code: &str) -> Failure {
        Failure(json!({ "error": code }))
    }

    pub fn with(mut self, name: &str, value: Value) -> Failure {
        self.0[name] = value;
        self
    }
}

/// A thread that panicked while holding a lock has ended one request, not the service.
pub fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn apart(work: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().stack_size(STACK).spawn(work);
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Waiting,
    Resuming,
    Running,
}

/// The launch key is kept only in this process's memory, which commands run in the sandbox cannot read. It is
/// in no file, environment or command line.
static KEY: Mutex<String> = Mutex::new(String::new());
static STAGE: Mutex<Stage> = Mutex::new(Stage::Waiting);

pub fn head(status: u16) -> String {
    format!("HTTP/1.1 {status} -\r\nConnection: close\r\n{}\r\n", if status == 204 { "" } else { "Content-Length: 0\r\n" })
}

fn is_key(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

struct Request {
    method: String,
    path: String,
    key: String,
    body: Vec<u8>,
}

/// One request: a head of at most 16 KB and a body of a stated length, at most 1 MB. Err: the status to refuse it with.
fn request(socket: &mut TcpStream) -> Option<Result<Request, u16>> {
    let mut data = Vec::new();
    let mut part = [0u8; 8192];
    let end = loop {
        if let Some(end) = data.windows(4).position(|four| four == b"\r\n\r\n") {
            break end;
        }
        if data.len() > 16384 {
            return None;
        }
        match socket.read(&mut part) {
            Ok(count) if count > 0 => data.extend_from_slice(&part[..count]),
            _ => return None,
        }
    };
    let text = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let mut words = lines.next()?.split(' ').map(String::from);
    let (method, path) = (words.next()?, words.next().unwrap_or_default());
    let (mut key, mut length, mut chunked) = (String::new(), "0".to_string(), false);
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        match name.to_ascii_lowercase().as_str() {
            "authorization" => key = value.trim().strip_prefix("Bearer ").unwrap_or_default().to_string(),
            "content-length" => length = value.trim().to_string(),
            "transfer-encoding" => chunked = true,
            _ => {}
        }
    }
    let Some(length) = length.parse::<usize>().ok().filter(|&length| length <= 1 << 20 && !chunked) else { return Some(Err(413)) };
    let mut body = data.split_off(end + 4);
    while body.len() < length {
        match socket.read(&mut part) {
            Ok(count) if count > 0 => body.extend_from_slice(&part[..count]),
            _ => return None,
        }
    }
    body.truncate(length);
    Some(Ok(Request { method, path, key, body }))
}

fn serve(mut socket: TcpStream) {
    if socket.peer_addr().map_or(true, |from| from.ip().to_string() != APP) {
        return;
    }
    let _ = socket.set_nodelay(true);
    let Some(request) = request(&mut socket) else { return };
    let request = match request {
        Ok(request) => request,
        Err(status) => {
            let _ = socket.write_all(head(status).as_bytes());
            let _ = socket.shutdown(Shutdown::Write);
            // What still comes of the body: closing over it would take the answer back.
            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = std::io::copy(&mut socket.take(16 << 20), &mut std::io::sink());
            return;
        }
    };
    let mut client = Client::new(socket);
    if request.key != *lock(&KEY) {
        client.status(403);
    } else if let Err(failure) = answer(&request, &mut client) {
        client.send(&failure.0);
    }
    client.finish();
}

fn answer(request: &Request, client: &mut Client) -> Result<(), Failure> {
    let post = request.method == "POST";
    {
        let mut stage = lock(&STAGE);
        if request.method == "GET" && request.path == "/ready" {
            client.status(if *stage == Stage::Running { 204 } else { 409 });
            return Ok(());
        }
        if *stage != Stage::Running {
            if !post || request.path != "/resume" || *stage == Stage::Resuming {
                client.status(409);
                return Ok(());
            }
            *stage = Stage::Resuming;
        }
    }
    let spec = json_of(&request.body);
    match request.path.as_str() {
        "/resume" if post && *lock(&STAGE) == Stage::Resuming => resume(&spec, client),
        "/time" if post => {
            let time = spec["time"].as_f64().filter(|time| *time >= 0.0);
            let set = time.is_some_and(|time| start::set_clock(time as i64).is_ok());
            client.status(if set { 204 } else { 400 });
        }
        "/shell" if post => return shell(&spec, client),
        "/read" if post => return read(&spec, client),
        "/ripgrep" if post => return ripgrep(&spec, client),
        _ => client.status(404),
    }
    Ok(())
}

/// The engine's JSON, or null. JavaScript strings can hold half a character, which JSON.stringify writes as an escape
/// that stands for nothing: it becomes the sign for that, as it would on the way to a program.
fn json_of(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| {
        let text = String::from_utf8_lossy(body);
        let mut units = Vec::new();
        let mut rest = text.as_ref();
        // Whole escapes are taken in turn, so that an escaped backslash before a u is none.
        while let Some(at) = rest.find('\\') {
            units.push(rest[..at].to_string());
            let size = if rest[at..].starts_with("\\u") { 6 } else { 2 };
            let Some(escape) = rest.get(at..at + size) else { return Value::Null };
            units.push(escape.to_string());
            rest = &rest[at + size..];
        }
        units.push(rest.to_string());
        let half = |unit: Option<&String>, range: std::ops::RangeInclusive<u16>| unit.and_then(|unit| unit.strip_prefix("\\u"))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok()).is_some_and(|code| range.contains(&code));
        // Text and escapes alternate: an escape is followed at once by the next when the text between is empty.
        for at in (1..units.len()).step_by(2) {
            let after = units[at + 1].is_empty() && half(units.get(at + 2), 0xdc00..=0xdfff);
            let before = at >= 2 && units[at - 1].is_empty() && half(units.get(at - 2), 0xd800..=0xdbff);
            if half(units.get(at), 0xd800..=0xdbff) && !after || half(units.get(at), 0xdc00..=0xdfff) && !before {
                units[at] = "\\ufffd".into();
            }
        }
        serde_json::from_str(&units.concat()).unwrap_or(Value::Null)
    })
}

fn uptime() -> String {
    fs::read_to_string("/proc/uptime").unwrap_or_default().split(' ').next().unwrap_or_default().to_string()
}

/// Boot stages, for measuring a cold start: cat /run/dsh-boot
fn note(stage: &str) {
    if let Ok(mut file) = fs::OpenOptions::new().append(true).open("/run/dsh-boot") {
        let _ = writeln!(file, "{stage} {}", uptime());
    }
}

/// The app's first request: the new key, the time, where the workspace is, and fresh randomness.
fn resume(spec: &Value, client: &mut Client) {
    let key = spec["key"].as_str().filter(|key| is_key(key));
    let seed: Vec<u8> = spec["seed"].as_str().unwrap_or_default().as_bytes().chunks_exact(2)
        .map_while(|two| u8::from_str_radix(std::str::from_utf8(two).ok()?, 16).ok()).collect();
    let done = match (key, spec["time"].as_f64(), spec["workspace"].as_str()) {
        (Some(key), Some(time), Some(workspace)) => start::resume(time as i64, workspace, &seed).map(|stale| {
            *lock(&KEY) = key.to_string();
            stale
        }),
        _ => Err("request".into()),
    };
    match done {
        Ok(stale) => {
            *lock(&STAGE) = Stage::Running;
            note("resumed");
            client.whole(&json!({ "stale": stale }));
        }
        Err(what) => {
            *lock(&STAGE) = Stage::Waiting;
            eprintln!("DSH_RESUME_FAILED {what}");
            client.status(500);
        }
    }
}

/// This service's environment for a program: without what could be a secret, or is the engine's own.
fn environment() -> Vec<(String, String)> {
    std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))).filter(|(name, _)| {
        let name = name.to_uppercase();
        !name.starts_with("DSH_") && !["KEY", "PASSWORD", "SECRET", "TOKEN"].iter().any(|word| name.contains(word))
    }).collect()
}

/// Whether /root is the home disk rather than the read-only folder of the system disk.
fn mounted_writable(at: &str) -> bool {
    fs::read_to_string("/proc/self/mounts").unwrap_or_default().lines().any(|line| {
        let mut words = line.split(' ').skip(1);
        words.next() == Some(at) && words.nth(1).is_some_and(|options| options == "rw" || options.starts_with("rw,"))
    })
}

/// A number from one of the kernel's tables of names and numbers.
fn count(table: &str, name: &str) -> Option<u64> {
    fs::read_to_string(table).ok()?.lines().find_map(|line| line.strip_prefix(name)?.split_whitespace().next()?.parse().ok())
}

/// Processes the kernel has ended for want of memory since it started.
fn oom_kills() -> u64 {
    count("/proc/vmstat", "oom_kill ").unwrap_or(0)
}

fn shell(spec: &Value, client: &mut Client) -> Result<(), Failure> {
    let policy = &spec["sandboxPolicy"];
    let (Some(mode), Some(command)) = (policy["mode"].as_str().and_then(Mode::named), spec["command"].as_str()) else {
        client.status(400);
        return Ok(());
    };
    let visit = workspace::enter()?;
    let limit = |name: &str| match &spec[name] {
        Value::Null => Ok(None),
        value => value.as_f64().filter(|number| *number > 0.0).map(Some).ok_or_else(|| Failure::new("guest_bad_request").with("subject", json!(name))),
    };
    let timeout = limit("timeoutMs")?.unwrap_or(120_000.0).min(600_000.0);
    let mut roots: Vec<String> = policy["additionalWritableRoots"].as_array().into_iter().flatten()
        .filter_map(|root| root.as_str().map(String::from)).collect();
    // The home folder is a disk of the machine's own (start.rs), not the phone's: a sandboxed command may write
    // there too, which is where installers and npm -g put what they install.
    if mounted_writable("/root") {
        roots.push("/root".into());
    }
    let bash = ["bash", "-c", command];
    let argv = match mode {
        Mode::FullAccess => bash.map(String::from).to_vec(),
        _ => sandbox::confine(&bash, mode, policy["workspaceRoot"].as_str().unwrap_or(start::WORKSPACE), &roots)?,
    };
    let mut env = environment();
    // Colours, pagers and moving cursors would garble what the model reads.
    env.extend([("NO_COLOR", "1"), ("TERM", "dumb"), ("PAGER", "cat"), ("GIT_PAGER", "cat")].map(|(name, value)| (name.into(), value.into())));
    for more in ["env", "dshEnv"] {
        env.extend(spec[more].as_object().into_iter().flatten().filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string()))));
    }
    let killed_before = oom_kills();
    let mut job = Job::start(Start {
        argv,
        cwd: spec["workdir"].as_str().unwrap_or(start::WORKSPACE),
        env,
        stdin: spec["stdin"].as_str().map(|text| text.as_bytes().to_vec()),
        stdout: limit("stdoutMaxBytes")?.unwrap_or(64000.0) as usize,
        stderr: 64000,
        grace: Duration::from_secs(3),
        // The engine keeps the time of most commands itself, and hangs up.
        limit: (spec["onExpiry"].as_str().unwrap_or("kill") == "kill").then(|| Duration::from_millis(timeout as u64)),
    })?;
    client.send(&json!({ "started": true }));
    job.stream(client, visit.watch());
    // The system disk is read-only in every mode. A command with full access can make it writable (mount -o
    // remount,rw /); the app is told, because a saved machine no longer matches the disk then.
    let system_writable = mounted_writable("/");
    // The app can be ended at any moment, which for this machine is a power cut: what a command changed on the
    // system disk is written out now rather than seconds later.
    if system_writable {
        apart(|| unsafe { libc::sync() });
    }
    // The kernel ended a process for want of memory while the command ran: the output alone often does not say
    // so (a pipe hides the exit status, an installer just stops).
    let out_of_memory = oom_kills() > killed_before;
    // What the command wrote to the home disk is written out before it counts as done: the app can be ended any
    // moment after (a program installed seconds before was found cut short on the next start, still in memory
    // when the app was closed).
    if mode != Mode::ReadOnly && mounted_writable("/root") && count("/proc/meminfo", "Dirty:") != Some(0) {
        if let Ok(home) = fs::File::open("/root") {
            unsafe { libc::syncfs(home.as_raw_fd()) };
        }
    }
    let sandbox = sandbox::verdict(mode, job.code(), &job.stderr.text())?;
    client.send(&json!({
        "result": {
            "exitCode": job.code(), "signal": job.signal_name(), "timedOut": job.timed_out, "aborted": job.aborted, "timeoutMs": timeout,
            "stdout": job.stdout.collected(), "stderr": job.stderr.collected(), "sandbox": sandbox,
        },
        "systemWritable": system_writable,
        "outOfMemory": out_of_memory,
    }));
    Ok(())
}

/// A file of the machine's or the workspace's as text, read with a read-only command's rights.
fn read(spec: &Value, client: &mut Client) -> Result<(), Failure> {
    let _visit = workspace::enter()?;
    let path = spec["path"].as_str().unwrap_or_default();
    let script = "if [ -f \"$1\" ]; then exec /bin/cat -- \"$1\"; elif [ -e \"$1\" ]; then exit 3; else exit 4; fi";
    let argv = sandbox::confine(&["/bin/sh", "-c", script, "read", path], Mode::ReadOnly, start::WORKSPACE, &[])?;
    let mut job = Job::start(Start { argv, cwd: start::WORKSPACE, env: environment(), stdin: None, stdout: 0, stderr: 0,
        grace: Duration::from_secs(3), limit: None })?;
    job.pass_on(client);
    if job.code() != Some(0) {
        let code = match job.code() { Some(4) => "FS_NOT_FOUND", Some(3) => "FS_NOT_REGULAR_FILE", _ => "FS_READ_FAILED" };
        return Err(Failure::new(code).with("subject", json!(path)));
    }
    client.send(&json!({ "done": true }));
    Ok(())
}

/// The engine's glob and grep tools: the phone cannot start programs, the workspace is the same here.
fn ripgrep(spec: &Value, client: &mut Client) -> Result<(), Failure> {
    let _visit = workspace::enter()?;
    let mut argv = vec![format!("{TOOLS}/bin/rg")];
    argv.extend(spec["argv"].as_array().into_iter().flatten().filter_map(|part| part.as_str().map(String::from)));
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let most = |name: &str| spec[name].as_u64().unwrap_or(64000) as usize;
    let mut job = Job::start(Start {
        argv: sandbox::confine(&argv, Mode::ReadOnly, start::WORKSPACE, &[])?,
        cwd: spec["cwd"].as_str().unwrap_or(start::WORKSPACE),
        env: environment(),
        stdin: None,
        stdout: most("stdoutMaxBytes"),
        stderr: most("stderrMaxBytes"),
        grace: Duration::from_millis(spec["graceMs"].as_u64().unwrap_or(3000)),
        limit: None,
    })?;
    job.go_on(client, None);
    client.send(&json!({ "outcome": { "exitCode": job.code(), "signal": job.signal_name() }, "stdout": job.stdout.read(), "stderr": job.stderr.read() }));
    Ok(())
}

fn main() {
    let mut key = String::new();
    // Handed over on descriptor 3.
    let _ = unsafe { fs::File::from_raw_fd(3) }.read_to_string(&mut key);
    let key = key.trim();
    assert!(is_key(key), "missing guest launch key");
    *lock(&KEY) = key.to_string();
    // One sandboxed command before listening, so before the machine is saved: bwrap and bash are then read and
    // loaded in the saved state, not by the first command of every later start.
    let warm = sandbox::confine(&["bash", "-c", "true"], Mode::WorkspaceWrite, "/tmp", &[]).unwrap_or_default();
    let warmed = std::process::Command::new(sandbox::RUNNER).args(warm.get(1..).unwrap_or_default()).status();
    if !warmed.as_ref().is_ok_and(|status| status.success()) {
        eprintln!("DSH_GUEST_WARMUP {warmed:?}");
    }
    let listener = loop {
        match TcpListener::bind(ADDRESS) {
            Ok(listener) => break listener,
            Err(error) => eprintln!("DSH_GUEST_LISTEN {error}"),
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    note("listening");
    loop {
        match listener.accept() {
            Ok((socket, _)) => apart(move || serve(socket)),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_a_character_becomes_the_sign_for_one() {
        let read = |text: &str| json_of(text.as_bytes())["a"].as_str().map(String::from);
        assert_eq!(read(r#"{"a":"\ud83d\ude00 \\ud83d \"q\""}"#).unwrap(), "😀 \\ud83d \"q\"");
        assert_eq!(read(r#"{"a":"x\ud83dy"}"#).unwrap(), "x\u{fffd}y");
        assert_eq!(read(r#"{"a":"\ude00\ud83d\ude00\ud83d"}"#).unwrap(), "\u{fffd}😀\u{fffd}");
        assert_eq!(read(r#"{"a":"\\\ud83d"}"#).unwrap(), "\\\u{fffd}");
        assert_eq!(json_of(b"{\"a\":\"\\"), Value::Null);
        assert_eq!(json_of(b"nonsense"), Value::Null);
    }

    #[test]
    fn only_the_launch_key_looks_like_one() {
        assert!(is_key(&"0a".repeat(32)));
        assert!(!is_key(&"0A".repeat(32)) && !is_key(&"0a".repeat(31)) && !is_key(""));
    }
}

//! Runs one program for one request: collects what it prints up to a limit, passes that on while it runs, and
//! ends the program and everything it started when its time is up or the app has gone.
use std::collections::{HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::sandbox::Sandbox;
use crate::{lock, Failure};

/// How long output is held back so that it goes out in fewer, larger rows.
const FLUSH: Duration = Duration::from_millis(50);
/// The engine reads the answer with fetch, which gives up after 300 s without a byte: a quiet command
/// (npm install prints nothing until it is done) would be cut off at five minutes.
const QUIET: Duration = Duration::from_secs(30);

/// The programs started here that have not been waited for.
static OWN: Mutex<Option<HashSet<i32>>> = Mutex::new(None);

/// This is the machine's first process, so what a command leaves running is its child once the command has ended.
/// Takes the ended ones off the process table.
pub fn reap_orphans() {
    let own = lock(&OWN);
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        let pid = if unsafe { libc::waitid(libc::P_ALL, 0, &mut info, flags) } == 0 { unsafe { info.si_pid() } } else { 0 };
        // One of ours is waited for by who started it.
        if pid <= 0 || own.as_ref().is_some_and(|own| own.contains(&pid)) {
            return;
        }
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    }
}

/// Starts a program and notes it as one of ours; `start` gives its number, or a negative one. Held while starting:
/// one that does not start is waited for by who started it, and must not be taken for an orphan.
pub fn own(start: impl FnOnce() -> i32) -> i32 {
    let mut own = lock(&OWN);
    let pid = start();
    if pid > 0 {
        own.get_or_insert_with(HashSet::new).insert(pid);
    }
    pid
}

/// Waits for a program of ours that has ended or is about to.
pub fn disown(pid: i32) -> Option<ExitStatus> {
    let mut status = 0;
    // Taken off the list before another process can have its number.
    let mut own = lock(&OWN);
    let ended = unsafe { libc::waitpid(pid, &mut status, 0) } == pid;
    own.get_or_insert_with(HashSet::new).remove(&pid);
    ended.then(|| ExitStatus::from_raw(status))
}

/// The last `max` bytes of a stream, and how long the stream was.
pub struct Tail {
    kept: VecDeque<u8>,
    max: usize,
    total: u64,
}

impl Tail {
    pub fn new(max: usize) -> Tail {
        Tail { kept: VecDeque::new(), max, total: 0 }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.kept.extend(&bytes[bytes.len().saturating_sub(self.max)..]);
        let excess = self.kept.len().saturating_sub(self.max);
        self.kept.drain(..excess);
    }

    /// What came after the first `offset` bytes, and whether some of that is no longer here.
    fn after(&self, offset: u64) -> (Vec<u8>, bool) {
        let start = self.total - self.kept.len() as u64;
        (self.kept.iter().skip(offset.saturating_sub(start) as usize).copied().collect(), offset < start)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.after(0).0).into_owned()
    }

    /// As the engine has a finished stream.
    pub fn collected(&self) -> Value {
        json!({ "text": self.text(), "truncated": self.after(0).1 })
    }

    /// As the engine reads a stream from its start.
    pub fn read(&self) -> Value {
        json!({ "text": self.text(), "nextOffset": self.total, "lossy": self.after(0).1 })
    }
}

/// How many of these bytes are whole characters: a character may still be on its way.
fn whole(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        let length = match byte { 0xc2..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf4 => 4, 0x80..=0xbf => continue, _ => 1 };
        return if length > back { bytes.len() - back } else { bytes.len() };
    }
    bytes.len()
}

/// The app's end of one request. Rows of JSON go to it, one a line, until the connection ends.
pub struct Client {
    socket: TcpStream,
    waiting: VecDeque<u8>,
    begun: bool,
    sent: Instant,
    pub gone: bool,
}

impl Client {
    pub fn new(socket: TcpStream) -> Client {
        let gone = socket.set_nonblocking(true).is_err();
        Client { socket, waiting: VecDeque::new(), begun: false, sent: Instant::now(), gone }
    }

    pub fn send(&mut self, row: &Value) {
        if self.gone {
            return;
        }
        if !self.begun {
            self.waiting.extend(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-ndjson\r\n\r\n");
            self.begun = true;
        }
        self.waiting.extend(row.to_string().bytes());
        self.waiting.push_back(b'\n');
        self.sent = Instant::now();
        self.write();
    }

    pub fn status(&mut self, code: u16) {
        self.waiting.extend(crate::head(code).bytes());
        self.begun = true;
        self.write();
    }

    /// One answer that is whole at once.
    pub fn whole(&mut self, value: &Value) {
        let text = value.to_string();
        self.waiting.extend(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len()).bytes());
        self.begun = true;
        self.write();
    }

    fn write(&mut self) {
        while !self.waiting.is_empty() && !self.gone {
            match self.socket.write(self.waiting.as_slices().0) {
                Ok(0) => self.gone = true,
                Ok(count) => drop(self.waiting.drain(..count)),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => self.gone = true,
            }
        }
    }

    /// The app sends nothing after its request: the end of its stream means it has given up.
    fn listen(&mut self) {
        let mut scrap = [0u8; 512];
        match self.socket.read(&mut scrap) {
            Ok(0) => self.gone = true,
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(_) => self.gone = true,
        }
    }

    fn events(&self) -> i16 {
        libc::POLLIN | if self.waiting.is_empty() { 0 } else { libc::POLLOUT }
    }

    /// Waits until everything has been handed on, or nobody takes it.
    pub fn finish(mut self) {
        while !self.waiting.is_empty() && !self.gone {
            poll(&[(self.socket.as_raw_fd(), self.events())], None);
            self.listen();
            self.write();
        }
        let _ = self.socket.shutdown(Shutdown::Write);
    }
}

/// Which of these descriptors have something to do.
fn poll(wanted: &[(RawFd, i16)], until: Option<Instant>) -> Vec<bool> {
    let mut fds: Vec<libc::pollfd> = wanted.iter().map(|&(fd, events)| libc::pollfd { fd, events, revents: 0 }).collect();
    // Rounded up, or the last millisecond would be spent asking over and over.
    let left = until.map_or(-1, |until| until.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, left) } > 0;
    fds.iter().map(|fd| ready && fd.revents != 0).collect()
}

pub struct Start<'a> {
    pub argv: Vec<String>,
    pub sandbox: Option<Sandbox>,
    pub cwd: &'a str,
    pub env: Vec<(String, String)>,
    pub stdin: Option<Vec<u8>>,
    /// The most to keep of each stream.
    pub stdout: usize,
    pub stderr: usize,
    /// Between asking the program to end and ending it.
    pub grace: Duration,
    pub limit: Option<Duration>,
}

/// Sends on what it can of the bytes it is given, and takes that out; the last time there is nothing to wait for.
type HandOn = fn(&mut Client, &mut Vec<u8>, bool);

pub struct Job {
    pid: i32,
    sandboxed: bool,
    ended: OwnedFd,
    stdin: Option<(std::fs::File, Vec<u8>, usize)>,
    pipes: [Option<std::fs::File>; 2],
    pub stdout: Tail,
    pub stderr: Tail,
    /// Whether the app sees the output as it comes, and how much of each stream it has.
    live: bool,
    shown: [u64; 2],
    /// Its output goes on to the app instead of being kept, no faster than the app takes it.
    hand_on: Option<HandOn>,
    held: Vec<u8>,
    flushed: Instant,
    grace: Duration,
    limit: Option<Instant>,
    /// Asked to end; and when to stop asking.
    kill_at: Option<Instant>,
    asked: bool,
    drained_by: Option<Instant>,
    exit: Option<ExitStatus>,
    pub timed_out: bool,
    pub aborted: bool,
}

fn nonblocking(fd: RawFd) {
    unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
}

/// Starts a program with every right. In a session of its own, so that everything it starts can be ended with it.
fn start_plain(argv: &[String], cwd: &str, env: Vec<(String, String)>, stdio: [Stdio; 3]) -> Result<i32, Failure> {
    let [stdin, stdout, stderr] = stdio;
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(cwd).env_clear().envs(env).stdin(stdin).stdout(stdout).stderr(stderr);
    unsafe { command.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
    let mut failure = None;
    let pid = own(|| command.spawn().map_or_else(|error| {
        let missing = !std::path::Path::new(cwd).is_dir();
        failure = Some(Failure::new(if missing { "guest_no_folder" } else { "guest_not_started" })
            .with("subject", json!(if missing { cwd.to_string() } else { error.to_string() })));
        -1
    }, |child| child.id() as i32));
    failure.map_or(Ok(pid), Err)
}

impl Job {
    pub fn start(what: Start) -> Result<Job, Failure> {
        reap_orphans();
        let no_pipe = |error: std::io::Error| Failure::new("guest_not_started").with("subject", json!(error.to_string()));
        let file = |end: OwnedFd| std::fs::File::from(end);
        let (stdout, stdout_end) = std::io::pipe().map_err(no_pipe)?;
        let (stderr, stderr_end) = std::io::pipe().map_err(no_pipe)?;
        let (stdin_end, stdin) = match what.stdin {
            Some(data) => {
                let (end, pipe) = std::io::pipe().map_err(no_pipe)?;
                (file(end.into()), Some((file(pipe.into()), data, 0)))
            }
            None => (std::fs::File::open("/dev/null").map_err(no_pipe)?, None),
        };
        let sandboxed = what.sandbox.is_some();
        let pid = match what.sandbox {
            Some(sandbox) => sandbox.start(&what.argv, what.cwd, what.env, [stdin_end.as_raw_fd(), stdout_end.as_raw_fd(), stderr_end.as_raw_fd()])?,
            None => start_plain(&what.argv, what.cwd, what.env, [stdin_end.into(), stdout_end.into(), stderr_end.into()])?,
        };
        let ended = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as RawFd;
        assert!(ended >= 0, "pidfd: {}", std::io::Error::last_os_error());
        let ended = unsafe { OwnedFd::from_raw_fd(ended) };
        let pipes = [Some(file(stdout.into())), Some(file(stderr.into()))];
        for pipe in pipes.iter().flatten().chain(stdin.iter().map(|(pipe, ..)| pipe)) {
            nonblocking(pipe.as_raw_fd());
        }
        let now = Instant::now();
        Ok(Job { pid, sandboxed, ended, stdin, pipes, stdout: Tail::new(what.stdout), stderr: Tail::new(what.stderr), live: false, shown: [0; 2], hand_on: None, held: Vec::new(),
            flushed: now, grace: what.grace, limit: what.limit.map(|limit| now + limit), kill_at: None, asked: false, drained_by: None,
            exit: None, timed_out: false, aborted: false })
    }

    fn signal(&self, signal: i32) -> bool {
        unsafe { libc::kill(-self.pid, signal) == 0 }
    }

    /// Asks the program and all it started to end; what is still there after the grace period is ended.
    fn end(&mut self) {
        if !std::mem::replace(&mut self.asked, true) {
            self.signal(libc::SIGTERM);
            // The sandbox's first process passes over a request. Everything in the sandbox ends with it.
            if self.sandboxed {
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
            }
            self.kill_at = Some(Instant::now() + self.grace);
        }
    }

    /// Whether the program has ended and its output is complete. Something it left running can hold the
    /// output open: that is waited for no longer than the grace period.
    fn over(&self) -> bool {
        self.exit.is_some() && (self.pipes.iter().all(Option::is_none) || self.drained_by.is_some_and(|by| Instant::now() >= by))
    }

    /// Goes on until the program is over or `until`. True while it is not.
    pub fn go_on(&mut self, client: &mut Client, until: Option<Instant>) -> bool {
        loop {
            let now = Instant::now();
            if client.gone && !self.asked {
                self.aborted = true;
                self.end();
            }
            if self.limit.is_some_and(|limit| now >= limit) {
                self.limit = None;
                self.timed_out = !self.asked;
                self.end();
            }
            if self.kill_at.is_some_and(|at| now >= at) {
                self.kill_at = None;
                self.signal(libc::SIGKILL);
            }
            if self.over() {
                self.settle();
                return false;
            }
            if until.is_some_and(|until| now >= until) {
                return true;
            }
            // While the app has not taken the last rows, the output waits here, and only its end is kept.
            let unseen = self.live && self.shown != [self.stdout.total, self.stderr.total] && client.waiting.is_empty();
            if unseen && now >= self.flushed + FLUSH {
                self.show(client, false);
                continue;
            }
            // Output that is handed on stays in the pipe while the app is busy with the last of it.
            let takes = self.hand_on.is_none() || client.waiting.is_empty() || client.gone;
            if !takes && self.exit.is_some() {
                self.drained_by = Some(now + self.grace);
            }
            let next = [until, self.limit, self.kill_at, self.drained_by, unseen.then(|| self.flushed + FLUSH)].into_iter().flatten().min();
            // Closed descriptors are passed as -1, which poll leaves alone.
            let open = |pipe: &Option<std::fs::File>| pipe.as_ref().map_or(-1, |pipe| pipe.as_raw_fd());
            let ready = poll(&[
                (if client.gone { -1 } else { client.socket.as_raw_fd() }, client.events()),
                (if self.exit.is_some() { -1 } else { self.ended.as_raw_fd() }, libc::POLLIN),
                (self.stdin.as_ref().map_or(-1, |(pipe, ..)| pipe.as_raw_fd()), libc::POLLOUT),
                (if takes { open(&self.pipes[0]) } else { -1 }, libc::POLLIN),
                (open(&self.pipes[1]), libc::POLLIN),
            ], next);
            if ready[0] {
                client.listen();
                client.write();
            }
            if ready[2] {
                self.feed();
            }
            if ready[3] {
                match self.hand_on {
                    Some(send) => {
                        take(&mut self.pipes[0], |bytes| self.held.extend_from_slice(bytes));
                        send(client, &mut self.held, self.pipes[0].is_none());
                    }
                    None => take(&mut self.pipes[0], |bytes| self.stdout.push(bytes)),
                }
            }
            if ready[4] {
                take(&mut self.pipes[1], |bytes| self.stderr.push(bytes));
            }
            if ready[1] {
                self.exit = disown(self.pid);
                self.drained_by = Some(Instant::now() + self.grace);
            }
        }
    }

    /// What is left when the program is over but was told to end, and something of it is still there.
    fn settle(&mut self) {
        self.pipes = [None, None];
        self.stdin = None;
        if let Some(at) = self.kill_at.take().filter(|_| self.signal(0)) {
            let group = self.pid;
            let _ = std::thread::Builder::new().stack_size(crate::STACK).spawn(move || {
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
                unsafe { libc::kill(-group, libc::SIGKILL) };
            });
        }
        reap_orphans();
    }

    fn feed(&mut self) {
        let Some((pipe, data, at)) = &mut self.stdin else { return };
        while *at < data.len() {
            match pipe.write(&data[*at..]) {
                Ok(count) if count > 0 => *at += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                // It does not read what it was given.
                _ => break,
            }
        }
        self.stdin = None;
    }

    /// Runs to the end while the app sees the output as it comes. `every` is called at the times it gives.
    pub fn stream(&mut self, client: &mut Client, mut every: impl FnMut() -> Instant) {
        self.live = true;
        let mut next = every();
        while self.go_on(client, Some(next.min(client.sent + QUIET))) {
            let now = Instant::now();
            if now >= client.sent + QUIET {
                client.send(&json!({ "alive": true }));
            }
            if now >= next {
                next = every();
            }
        }
        self.show(client, true);
    }

    /// Runs to the end and hands on all it prints, as rows of text.
    pub fn pass_on(&mut self, client: &mut Client) {
        self.hand_on = Some(|client, held, last| {
            let ready = if last { held.len() } else { whole(held) };
            if ready > 0 {
                client.send(&json!({ "text": String::from_utf8_lossy(&held[..ready]) }));
                held.drain(..ready);
            }
        });
        self.go_on(client, None);
    }

    fn show(&mut self, client: &mut Client, all: bool) {
        for (at, (name, tail)) in [("stdout", &self.stdout), ("stderr", &self.stderr)].into_iter().enumerate() {
            if self.shown[at] == tail.total {
                continue;
            }
            let (mut bytes, lossy) = tail.after(self.shown[at]);
            let held = if all { 0 } else { bytes.len() - whole(&bytes) };
            bytes.truncate(bytes.len() - held);
            if bytes.is_empty() && !lossy {
                continue;
            }
            self.shown[at] = tail.total - held as u64;
            client.send(&json!({ "stream": name, "nextOffset": self.shown[at], "text": String::from_utf8_lossy(&bytes), "lossy": lossy }));
        }
        self.flushed = Instant::now();
    }

    pub fn code(&self) -> Option<i32> {
        self.exit.and_then(|exit| exit.code())
    }

    pub fn signal_name(&self) -> Option<&'static str> {
        const NAMES: [&str; 31] = ["SIGHUP", "SIGINT", "SIGQUIT", "SIGILL", "SIGTRAP", "SIGABRT", "SIGBUS", "SIGFPE", "SIGKILL", "SIGUSR1",
            "SIGSEGV", "SIGUSR2", "SIGPIPE", "SIGALRM", "SIGTERM", "SIGSTKFLT", "SIGCHLD", "SIGCONT", "SIGSTOP", "SIGTSTP", "SIGTTIN",
            "SIGTTOU", "SIGURG", "SIGXCPU", "SIGXFSZ", "SIGVTALRM", "SIGPROF", "SIGWINCH", "SIGIO", "SIGPWR", "SIGSYS"];
        let signal = self.exit.and_then(|exit| exit.signal());
        // What ends a sandbox that was asked to end is not what the program was sent.
        let asked = self.sandboxed && self.asked && signal == Some(libc::SIGKILL);
        signal.map(|signal| if asked { libc::SIGTERM } else { signal }).and_then(|signal| NAMES.get(signal as usize - 1).copied())
    }
}

/// Reads what a pipe has, and closes it at its end.
fn take(pipe: &mut Option<std::fs::File>, mut keep: impl FnMut(&[u8])) {
    let mut part = [0u8; 16384];
    let Some(file) = pipe else { return };
    match file.read(&mut part) {
        Ok(0) => *pipe = None,
        Ok(count) => keep(&part[..count]),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
        Err(_) => *pipe = None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tail_keeps_the_end_and_says_what_is_gone() {
        let mut tail = Tail::new(5);
        tail.push(b"abc");
        assert_eq!(tail.after(1), (b"bc".to_vec(), false));
        assert_eq!(tail.collected(), json!({ "text": "abc", "truncated": false }));
        tail.push(b"defg");
        assert_eq!(tail.after(0), (b"cdefg".to_vec(), true));
        assert_eq!(tail.after(4), (b"efg".to_vec(), false));
        tail.push(b"0123456789");
        assert_eq!(tail.read(), json!({ "text": "56789", "nextOffset": 17, "lossy": true }));
    }

    #[test]
    fn a_character_is_sent_whole() {
        let text = "中😀é".as_bytes();
        for (end, held) in [(1, 0), (2, 0), (3, 3), (4, 3), (6, 3), (7, 7), (8, 7), (9, 9)] {
            assert_eq!(whole(&text[..end]), held, "{end}");
        }
        assert_eq!(whole(b"abc"), 3);
        // Not UTF-8: nothing to wait for.
        assert_eq!(whole(b"\x80\x80\x80\x80"), 4);
        assert_eq!(whole(b"\xff"), 1);
    }
}

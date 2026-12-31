//! sha256sum, sha1sum, sha512sum and md5sum (GNU coreutils 9.4) over files in the workspace:
//! the guest reads them through 9p at a few MB/s, the phone reads them directly.
//!
//! Accepted: -b/--binary, -t/--text, --tag, -z/--zero, -- and file names. Checking (-c) and
//! standard input are declined.
use super::{decline, Answer, Cancel, Kind, Output, Request};
use std::io::Read;

#[allow(non_camel_case_types)]
#[repr(C)]
struct Ctx([u64; 32]);

extern "C" {
    fn CC_MD5_Init(c: *mut Ctx) -> i32;
    fn CC_MD5_Update(c: *mut Ctx, data: *const u8, len: u32) -> i32;
    fn CC_MD5_Final(md: *mut u8, c: *mut Ctx) -> i32;
    fn CC_SHA1_Init(c: *mut Ctx) -> i32;
    fn CC_SHA1_Update(c: *mut Ctx, data: *const u8, len: u32) -> i32;
    fn CC_SHA1_Final(md: *mut u8, c: *mut Ctx) -> i32;
    fn CC_SHA256_Init(c: *mut Ctx) -> i32;
    fn CC_SHA256_Update(c: *mut Ctx, data: *const u8, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, c: *mut Ctx) -> i32;
    fn CC_SHA512_Init(c: *mut Ctx) -> i32;
    fn CC_SHA512_Update(c: *mut Ctx, data: *const u8, len: u32) -> i32;
    fn CC_SHA512_Final(md: *mut u8, c: *mut Ctx) -> i32;
}

#[derive(Clone, Copy)]
enum Algo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algo {
    fn tag(self) -> &'static str {
        match self {
            Algo::Md5 => "MD5",
            Algo::Sha1 => "SHA1",
            Algo::Sha256 => "SHA256",
            Algo::Sha512 => "SHA512",
        }
    }

    fn digest(self, file: &mut std::fs::File, cancel: Cancel) -> std::io::Result<Option<Vec<u8>>> {
        let mut ctx = Ctx([0; 32]);
        let (size, init, update, finish): (usize, unsafe extern "C" fn(*mut Ctx) -> i32,
            unsafe extern "C" fn(*mut Ctx, *const u8, u32) -> i32, unsafe extern "C" fn(*mut u8, *mut Ctx) -> i32) = match self {
            Algo::Md5 => (16, CC_MD5_Init, CC_MD5_Update, CC_MD5_Final),
            Algo::Sha1 => (20, CC_SHA1_Init, CC_SHA1_Update, CC_SHA1_Final),
            Algo::Sha256 => (32, CC_SHA256_Init, CC_SHA256_Update, CC_SHA256_Final),
            Algo::Sha512 => (64, CC_SHA512_Init, CC_SHA512_Update, CC_SHA512_Final),
        };
        unsafe { init(&mut ctx) };
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            if cancel() {
                return Ok(None);
            }
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            unsafe { update(&mut ctx, buffer.as_ptr(), n as u32) };
        }
        let mut out = vec![0u8; size];
        unsafe { finish(out.as_mut_ptr(), &mut ctx) };
        Ok(Some(out))
    }
}

/// Names coreutils prints as they are in its error messages (anything else it quotes).
pub fn plain_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./-+,:@%^=".contains(&b))
}

fn io_message(error: &std::io::Error) -> &'static str {
    match error.raw_os_error() {
        Some(2) => "No such file or directory",
        Some(13) => "Permission denied",
        Some(20) => "Not a directory",
        Some(21) => "Is a directory",
        _ => "",
    }
}

pub fn run(request: &Request, cancel: Cancel) -> Result<Answer, Answer> {
    let algo = match request.tool.as_str() {
        "md5sum" => Algo::Md5,
        "sha1sum" => Algo::Sha1,
        "sha256sum" => Algo::Sha256,
        _ => Algo::Sha512,
    };
    if !request.c_locale() || request.env("POSIXLY_CORRECT").is_some() {
        return decline("locale");
    }
    let (mut binary, mut text, mut tag, mut zero) = (false, false, false, false);
    let mut files: Vec<&str> = Vec::new();
    let mut options = true;
    for arg in &request.argv {
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with("--") {
            match arg.as_str() {
                "--binary" => binary = true,
                "--text" => text = true,
                "--tag" => tag = true,
                "--zero" => zero = true,
                _ => return decline(format!("option {arg}")),
            }
        } else if options && arg.starts_with('-') && arg.len() > 1 {
            for flag in arg[1..].chars() {
                match flag {
                    'b' => binary = true,
                    't' => text = true,
                    'z' => zero = true,
                    _ => return decline(format!("option -{flag}")),
                }
            }
        } else {
            files.push(arg);
        }
    }
    if files.is_empty() || files.iter().any(|f| *f == "-") {
        return decline("reads standard input");
    }
    if tag && (binary || text) {
        return decline("--tag with a mode");
    }
    let mut out = Output::new(request.limit);
    let mut failed = false;
    let program = request.tool.as_str();
    for name in files {
        let (path, kind) = request.resolve(name, true)?;
        match kind {
            Some(Kind::File) => {}
            Some(Kind::Dir) => {
                if !plain_name(name) {
                    return decline("name would be quoted");
                }
                out.err(&format!("{program}: {name}: Is a directory\n"));
                failed = true;
                continue;
            }
            None => {
                if !plain_name(name) {
                    return decline("name would be quoted");
                }
                out.err(&format!("{program}: {name}: No such file or directory\n"));
                failed = true;
                continue;
            }
            Some(_) => return decline("not a regular file"),
        }
        let digest = match std::fs::File::open(&path).and_then(|mut f| algo.digest(&mut f, cancel)) {
            Ok(Some(digest)) => digest,
            Ok(None) => return decline("cancelled"),
            Err(error) => {
                let message = io_message(&error);
                if message.is_empty() || !plain_name(name) {
                    return decline("unusual read error");
                }
                out.err(&format!("{program}: {name}: {message}\n"));
                failed = true;
                continue;
            }
        };
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let escape = !zero && name.bytes().any(|b| b == b'\\' || b == b'\n' || b == b'\r');
        let shown = if escape {
            name.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r")
        } else {
            name.to_string()
        };
        let mut line = String::new();
        if escape {
            line.push('\\');
        }
        if tag {
            line.push_str(&format!("{} ({}) = {}", algo.tag(), shown, hex));
        } else {
            line.push_str(&format!("{} {}{}", hex, if binary && !text { '*' } else if binary && text { if last_mode_binary(&request.argv) { '*' } else { ' ' } } else { ' ' }, shown));
        }
        line.push(if zero { '\0' } else { '\n' });
        out.out(line.as_bytes())?;
    }
    out.done(if failed { 1 } else { 0 })
}

/// With both -b and -t given, the later one counts.
fn last_mode_binary(argv: &[String]) -> bool {
    let mut binary = false;
    for arg in argv {
        if arg == "--" {
            break;
        }
        if arg == "--binary" {
            binary = true;
        } else if arg == "--text" {
            binary = false;
        } else if arg.starts_with('-') && !arg.starts_with("--") {
            for flag in arg[1..].chars() {
                match flag {
                    'b' => binary = true,
                    't' => binary = false,
                    _ => {}
                }
            }
        }
    }
    binary
}

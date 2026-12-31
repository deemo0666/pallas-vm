//! rg typed in the guest's bash: the guest's own ripgrep 15.0.0 (rgcore) run here, on the phone's
//! files, with paths shown as the command named them. rgcore declines what it does not reproduce
//! (see its flags/parse.rs `unsupported`); this declines what depends on the guest's own files
//! outside the workspace (a config file, global git ignores) and reading standard input.
use super::{decline, guest_type, Answer, Cancel, Kind, Request};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

#[derive(Copy, Clone)]
struct CancelPtr(usize, usize);

struct ClearCancel(Arc<RwLock<Option<CancelPtr>>>);

impl Drop for ClearCancel {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.write() {
            *guard = None;
        }
    }
}

pub fn run(request: &Request, cancel: Cancel) -> Result<Answer, Answer> {
    if request.env("RIPGREP_CONFIG_PATH").is_some_and(|v| !v.is_empty()) {
        return decline("ripgrep config file");
    }
    if request.global_git_ignores {
        return decline("global git ignores in the guest");
    }
    let (cwd, kind) = request.resolve(&request.cwd, true)?;
    if kind != Some(Kind::Dir) {
        return decline("working directory");
    }
    let skip = match request.stdout_file() {
        Some(guest) => match request.resolve(guest, true) {
            Ok((phone, _)) => Some(phone),
            Err(_) => None,
        },
        None => None,
    };
    // The cancel callback is only valid during this call; ClearCancel takes the write lock
    // and clears it before `cancel` leaves scope, even if rgcore unwinds.
    let cancel_ptr: *const (dyn Fn() -> bool + Send + Sync + '_) = cancel;
    let cancel_parts: (usize, usize) = unsafe { std::mem::transmute(cancel_ptr) };
    let cancel_slot = Arc::new(RwLock::new(Some(CancelPtr(cancel_parts.0, cancel_parts.1))));
    let _clear_cancel = ClearCancel(cancel_slot.clone());
    let cancel_reader = cancel_slot.clone();
    let stdin_readable = matches!(request.stdin.as_str(), "file" | "fifo" | "socket");
    let resolver = request.clone();
    let context = Arc::new(rgcore::io::Context {
        cwd,
        stdin_readable,
        shown: Mutex::new(Vec::new()),
        resolve: Box::new(move |text| match resolver.resolve(text, true) {
            Ok((phone, _)) => Ok(phone),
            Err(Answer::Declined(why)) => Err(why),
            Err(_) => Err("path".into()),
        }),
        declined: Mutex::new(None),
        skip,
        keep: Box::new(|path| !matches!(guest_type(path), Some(Kind::Link) | Some(Kind::Other))),
        limit: request.limit,
        overflowed: AtomicBool::new(false),
        cancel: Box::new(move || {
            let Ok(guard) = cancel_reader.read() else { return true; };
            let Some(CancelPtr(a, b)) = *guard else { return true; };
            let cancel: *const (dyn Fn() -> bool + Send + Sync) = unsafe { std::mem::transmute((a, b)) };
            unsafe { (*cancel)() }
        }),
        out: Mutex::new(Vec::new()),
        err: Mutex::new(Vec::new()),
    });
    let args = request.argv.iter().map(std::ffi::OsString::from).collect();
    let code = rgcore::run_in(args, context.clone());
    if let Some(why) = context.declined.lock().unwrap().take() {
        return decline(why);
    }
    let stdout = std::mem::take(&mut *context.out.lock().unwrap());
    if context.overflowed.load(Ordering::Relaxed) || stdout.len() >= request.limit {
        return decline("output too large");
    }
    if cancel() {
        return decline("cancelled");
    }
    // Messages from the walk name the phone's paths; show them as the command did.
    let mut stderr = String::from_utf8_lossy(&context.err.lock().unwrap()).into_owned();
    let shown = context.shown.lock().unwrap();
    let mut pairs: Vec<&(std::path::PathBuf, String)> = shown.iter().collect();
    pairs.sort_by_key(|(phone, _)| std::cmp::Reverse(phone.as_os_str().len()));
    for (phone, text) in pairs {
        let phone = phone.to_string_lossy();
        if text.is_empty() {
            stderr = stderr.replace(&format!("{phone}/"), "");
        } else {
            stderr = stderr.replace(&*phone, text);
        }
    }
    Ok(Answer::Done { code: code as i32, stdout, stderr: stderr.into_bytes() })
}

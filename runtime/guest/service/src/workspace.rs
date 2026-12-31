//! Keeps what Linux knows about the workspace in step with the phone.
//!
//! The kernel caches the workspace's names, attributes and file contents (start.rs mounts it with cache=0x3)
//! and never learns what the phone side changes: the app's file tools, the Files app, other apps. So every
//! request starts from a fresh view. Once the last request has ended the workspace is mounted anew, while the
//! model thinks, so the next command seldom waits for it. Dropping only the cached names is not enough: 9p
//! hands back a cached file whenever the phone reports the same version for it (modification second and size),
//! and a change within the same second, or a copy that keeps the date, leaves the old contents. That weaker
//! renewal is used only where a new mount cannot be had: for a request that begins while another still runs,
//! and every two seconds for a command left running (a server, a watcher), so it soon sees what changed on
//! the phone.
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{lock, start, Failure};

struct State {
    visits: usize,
    /// Something may have looked into the workspace since it was last mounted anew.
    seen: bool,
    mounted: bool,
    /// For diagnosis, cat /run/dsh-renew: per kind of renewal and answer, how often, the last and the longest
    /// time in milliseconds.
    renewals: BTreeMap<String, (u64, u64, u64)>,
}

static STATE: Mutex<State> = Mutex::new(State { visits: 0, seen: false, mounted: true, renewals: BTreeMap::new() });

impl State {
    /// `f`: mounted anew. `s`: the cached names dropped.
    fn renew(&mut self, kind: char) {
        let started = Instant::now();
        let answer = if kind == 'f' { start::renew() } else if start::forget() { b's' } else { b'e' } as char;
        let ms = started.elapsed().as_millis() as u64;
        let row = self.renewals.entry(format!("{kind}{answer}")).or_default();
        *row = (row.0 + 1, ms, row.2.max(ms));
        let rows: BTreeMap<&String, Value> = self.renewals.iter()
            .map(|(name, (count, last, longest))| (name, json!({ "count": count, "last": last, "longest": longest }))).collect();
        let _ = std::fs::write("/run/dsh-renew", json!(rows).to_string() + "\n");
        if kind == 'f' {
            self.mounted = answer != 'E';
            self.seen = false;
        }
    }
}

/// One request that may look into the workspace.
pub struct Visit(());

pub fn enter() -> Result<Visit, Failure> {
    let mut state = lock(&STATE);
    if state.visits > 0 {
        // Another request still running may look up names at any moment.
        state.renew('s');
    } else if state.seen {
        state.renew('f');
    }
    // The new mount failed: once more, then the request fails.
    if !state.mounted {
        state.renew('f');
    }
    if !state.mounted {
        return Err(Failure::new("guest_workspace_unmounted"));
    }
    state.visits += 1;
    state.seen = true;
    Ok(Visit(()))
}

impl Visit {
    /// For Job::stream: the first time after ten seconds, then every two.
    pub fn watch(&self) -> impl FnMut() -> Instant {
        let mut wait = Duration::from_secs(10);
        let mut first = true;
        move || {
            if !std::mem::replace(&mut first, false) {
                lock(&STATE).renew('s');
                wait = Duration::from_secs(2);
            }
            Instant::now() + wait
        }
    }
}

impl Drop for Visit {
    fn drop(&mut self) {
        lock(&STATE).visits -= 1;
        // The answer to this request does not wait for it, and a request that comes first does it itself.
        crate::apart(|| {
            let mut state = lock(&STATE);
            if state.visits == 0 && state.seen {
                state.renew('f');
            }
        });
    }
}

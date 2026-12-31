//! What a command may touch, as arguments for bubblewrap. The same profile the DSH engine's own sandbox
//! (dsh-sandbox-local) builds on Linux, narrowed for this machine, where commands run as root.
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use crate::Failure;

pub const RUNNER: &str = "/usr/bin/bwrap";
/// bwrap leaves root every capability: enough to remount the read-only root, load modules or read other
/// processes. These are what file work needs.
const KEPT: [&str; 10] = ["CHOWN", "DAC_OVERRIDE", "DAC_READ_SEARCH", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID",
    "NET_BIND_SERVICE", "SYS_CHROOT"];
/// Folders of the home disk that no command sees.
const HIDDEN: [&str; 0] = [];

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

/// `argv` inside the sandbox of `mode`. `roots` may be written besides `workspace`: folders that exist, named
/// by their real path, so that a link cannot stand for another folder than the one that was allowed.
pub fn confine(argv: &[&str], mode: Mode, workspace: &str, roots: &[String]) -> Result<Vec<String>, Failure> {
    let mut args: Vec<String> = [RUNNER, "--ro-bind", "/", "/", "--dev", "/dev", "--unshare-pid", "--proc", "/proc",
        "--die-with-parent", "--cap-drop", "ALL"].map(String::from).to_vec();
    for name in KEPT {
        args.extend(["--cap-add".into(), format!("CAP_{name}")]);
    }
    if mode == Mode::WorkspaceWrite {
        let mut writable = vec![real(workspace).unwrap_or_else(|| workspace.to_string())];
        for root in roots {
            if real(root).as_ref() != Some(root) || !Path::new(root).is_dir() {
                return Err(Failure::new("guest_writable_folder").with("subject", json!(root)));
            }
            writable.push(root.clone());
        }
        let mut seen = HashSet::new();
        for root in writable.into_iter().filter(|root| seen.insert(root.clone())) {
            args.extend(["--bind".into(), root.clone(), root]);
        }
    }
    // After the writable folders, which can include /root.
    args.extend(["--tmpfs".into(), "/tmp".into()]);
    for path in HIDDEN {
        if Path::new(path).exists() {
            args.extend(["--tmpfs", path, "--remount-ro", path].map(String::from));
        }
    }
    args.push("--".into());
    args.extend(argv.iter().map(|part| part.to_string()));
    Ok(args)
}

/// What the engine is told about the sandbox a command ran in; it offers the person a wider one when the
/// command was denied something. Err when bwrap itself failed, so the command never ran.
pub fn verdict(mode: Mode, exit: Option<i32>, stderr: &str) -> Result<Value, Failure> {
    if mode == Mode::FullAccess {
        return Ok(json!({ "mode": mode.name(), "denied": false }));
    }
    let failed = exit.is_some_and(|code| code != 0);
    let lowered = if failed { stderr.to_lowercase() } else { String::new() };
    if let Some(at) = lowered.lines().position(|line| line.contains("bwrap:")) {
        let detail = stderr.lines().nth(at).unwrap_or_default();
        return Err(Failure::new("guest_sandbox_failed").with("subject", json!(detail)));
    }
    let denied = ["read-only file system", "permission denied"].iter().any(|sign| lowered.contains(sign));
    Ok(json!({ "mode": mode.name(), "denied": denied, "enforcement": "full" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_folders_that_exist_by_their_real_name_become_writable() {
        let here = real(".").unwrap();
        let args = confine(&["true"], Mode::WorkspaceWrite, &here, &[here.clone()]).unwrap();
        assert_eq!(args.iter().filter(|arg| *arg == "--bind").count(), 1);
        let after = |name: &str| args.iter().rposition(|arg| arg == name).unwrap();
        assert!(after("--tmpfs") > after("--bind") && after("--") > after("--tmpfs"));
        for wrong in ["/no/such/folder", "/dev/null", &format!("{here}/../{}", here.rsplit('/').next().unwrap())] {
            assert!(confine(&["true"], Mode::WorkspaceWrite, &here, &[wrong.to_string()]).is_err(), "{wrong}");
        }
        assert!(!confine(&["true"], Mode::ReadOnly, &here, &["/no".into()]).unwrap().contains(&"--bind".to_string()));
    }

    #[test]
    fn a_denial_is_told_from_a_sandbox_that_did_not_start() {
        let read_only = "touch: cannot touch '/x': Read-only file system";
        assert_eq!(verdict(Mode::ReadOnly, Some(1), read_only).unwrap()["denied"], true);
        assert_eq!(verdict(Mode::ReadOnly, Some(0), read_only).unwrap()["denied"], false);
        assert_eq!(verdict(Mode::ReadOnly, None, read_only).unwrap()["denied"], false);
        assert_eq!(verdict(Mode::FullAccess, Some(1), read_only).unwrap()["denied"], false);
        assert!(verdict(Mode::ReadOnly, Some(1), "bwrap: Can't mkdir").is_err());
    }
}

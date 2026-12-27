//! tmux discovery: find panes running coding agents, capture their output,
//! and classify each as running / idle / permission (awaiting approval).

use serde::Serialize;
use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use crate::parser;

#[derive(Debug, Clone, Serialize)]
pub struct AgentSession {
    /// Stable, human-facing ID assigned by the backend for this process lifetime.
    pub session_id: String,
    /// tmux pane id, e.g. "%3" — the handle used for send-keys/capture-pane.
    pub pane_id: String,
    pub session_name: String,
    pub window_index: String,
    pub agent: String,
    pub cwd: String,
    /// "running" | "idle" | "permission" (waiting for the user to approve)
    pub status: String,
    /// Seconds since the pane's output last changed; None while running.
    pub idle_secs: Option<u64>,
    pub tail: Vec<String>,
    /// An approval the overlay can answer for this session (hooks.rs).
    pub approval: Option<crate::hooks::Approval>,
    /// Finished work the user hasn't looked at yet (attention.rs).
    pub finished: bool,
    /// Authoritative action target. Never exposed to the webview.
    #[serde(skip)]
    pub target: SessionTarget,
}

/// A PID alone is reusable. Pair every process-backed target with the kernel's
/// creation value so a stale card can never act on a replacement process.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub enum SessionTarget {
    Tmux {
        pane_id: String,
        agent_pid: u32,
        start_time: u64,
    },
    Process {
        pid: u32,
        start_time: u64,
    },
}

impl SessionTarget {
    pub fn handle(&self) -> String {
        match self {
            Self::Tmux { pane_id, .. } => pane_id.clone(),
            Self::Process { pid, .. } => format!("pid:{pid}"),
        }
    }

    pub fn identity_matches(&self) -> bool {
        let (pid, start_time) = match self {
            Self::Tmux {
                agent_pid,
                start_time,
                ..
            } => (*agent_pid, *start_time),
            Self::Process { pid, start_time } => (*pid, *start_time),
        };
        crate::procscan::identity_matches(pid, start_time)
    }

    pub fn start_time(&self) -> u64 {
        match self {
            Self::Tmux { start_time, .. } | Self::Process { start_time, .. } => *start_time,
        }
    }
}

/// Known agent CLIs, matched against the pane command and its descendants.
const AGENTS: &[(&str, &str)] = &[
    ("claude", "claude"),
    ("codex", "codex"),
    ("gemini", "gemini"),
    ("opencode", "opencode"),
    ("aider", "aider"),
    ("goose", "goose"),
    ("pi", "pi"),
    ("pycli", "pi"),
];

/// A server that many sessions share, rather than a session: codex's
/// `app-server` (codex 0.160+ runs every terminal's thread inside one) and
/// opencode's `serve` (its background service). Neither is a card of its own,
/// and a hook running inside one inherits the environment of whichever
/// terminal started it. Returns the agent it serves.
pub fn shared_server(args: &str) -> Option<&'static str> {
    let lower = args.to_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().map(normalize_token).collect();
    let has = |t: &str| tokens.contains(&t);
    if has("codex") && has("app-server") {
        Some("codex")
    } else if has("opencode") && has("serve") {
        Some("opencode")
    } else {
        None
    }
}

/// Output stability window: if a pane's content changed within this many
/// seconds it counts as running even without a recognized spinner marker.
const ACTIVITY_WINDOW_SECS: u64 = 5;

struct PaneActivity {
    content_hash: u64,
    last_change: Instant,
}

/// Per-pane activity state, shared between the poll loop and commands.
static ACTIVITY: Mutex<Option<HashMap<String, PaneActivity>>> = Mutex::new(None);

fn hash_text(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn tmux(args: &[&str]) -> Option<String> {
    let out = Command::new("tmux").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Map of pid -> (ppid, argv) for the whole system.
///
/// Linux: read /proc directly (no `ps` spawn; this runs every poll tick).
/// Other unix: one `ps` call.
/// Windows: the sysinfo-backed table (ps is unavailable).
#[cfg(target_os = "linux")]
pub fn process_table() -> HashMap<u32, (u32, String)> {
    crate::procscan::process_table_proc()
}

#[cfg(all(not(windows), not(target_os = "linux")))]
pub fn process_table() -> HashMap<u32, (u32, String)> {
    let mut table = HashMap::new();
    let Some(out) = Command::new("ps")
        .args(["-e", "-o", "pid=,ppid=,args="])
        .output()
        .ok()
    else {
        return table;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (it.next(), it.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse(), ppid.parse()) else {
            continue;
        };
        let args: String = it.collect::<Vec<_>>().join(" ");
        table.insert(pid, (ppid, args));
    }
    table
}

#[cfg(windows)]
pub fn process_table() -> HashMap<u32, (u32, String)> {
    crate::procscan::process_table_sysinfo()
}

/// Strip a leading path (either `/` or `\` separated) and any Windows
/// executable/script suffix so tokens like `C:\bin\claude.cmd`, `claude.exe`
/// or `/usr/bin/claude` all reduce to the bare command name for matching.
fn normalize_token(tok: &str) -> &str {
    let base = tok
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(tok);
    for suffix in [".exe", ".cmd", ".ps1", ".bat"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            return stripped;
        }
    }
    base
}

/// Match an argv string against the known agent CLIs
/// ("claude", "/usr/bin/claude", "node .../claude", "claude.cmd",
/// "C:\\...\\claude.exe" etc.).
pub fn agent_from_args(args: &str) -> Option<String> {
    if shared_server(args).is_some() {
        return None;
    }
    let lower = args.to_lowercase();
    for (name, label) in AGENTS {
        if lower
            .split_whitespace()
            .any(|tok| normalize_token(tok) == *name)
        {
            return Some(label.to_string());
        }
    }
    None
}

/// Find which agent (if any) runs inside a pane by walking the process tree
/// rooted at the pane's shell pid. Handles agents that show up as `node`.
/// Returns the agent label and the pid of the agent process itself (needed to
/// look up its per-pid session status), not the pane's shell pid.
fn detect_agent(
    pane_pid: u32,
    pane_cmd: &str,
    table: &HashMap<u32, (u32, String)>,
) -> Option<(String, u32)> {
    for (name, label) in AGENTS {
        if pane_cmd == *name {
            return Some((label.to_string(), pane_pid));
        }
    }
    let mut stack = vec![pane_pid];
    let mut depth = 0;
    while let Some(pid) = stack.pop() {
        depth += 1;
        if depth > 64 {
            break;
        }
        if let Some((_, args)) = table.get(&pid) {
            if let Some(label) = agent_from_args(args) {
                return Some((label, pid));
            }
        }
        for (child, (ppid, _)) in table.iter() {
            if *ppid == pid {
                stack.push(*child);
            }
        }
    }
    None
}

/// Capture the last `lines` of a pane's visible output.
pub fn capture_pane(pane_id: &str, lines: u32) -> String {
    tmux(&[
        "capture-pane",
        "-p",
        "-t",
        pane_id,
        "-S",
        &format!("-{lines}"),
    ])
    .unwrap_or_default()
}

/// Discover agent sessions and return the shell pid of *every* tmux pane
/// (agent or not) so the process scanner can exclude tmux-rooted processes.
pub fn discover_with_pane_pids() -> (Vec<AgentSession>, Vec<u32>) {
    let Some(out) = tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{pane_id}\t#{session_name}\t#{window_index}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_pid}",
    ]) else {
        return (Vec::new(), Vec::new()); // no tmux server running
    };

    let table = process_table();
    let mut sessions = Vec::new();
    let mut pane_pids = Vec::new();
    let mut guard = ACTIVITY.lock().unwrap();
    let activity = guard.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    let mut seen: Vec<String> = Vec::new();

    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() != 6 {
            continue;
        }
        let (pane_id, session_name, window_index, cmd, cwd, pid) =
            (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
        let Ok(pid) = pid.parse::<u32>() else { continue };
        pane_pids.push(pid);
        let Some((agent, agent_pid)) = detect_agent(pid, cmd, &table) else {
            continue;
        };
        let Some(start_time) = crate::procscan::process_start_time(agent_pid) else {
            continue;
        };
        seen.push(pane_id.to_string());

        let text = capture_pane(pane_id, 60);
        let parsed = parser::parse(&text);

        let hash = hash_text(&text);
        let entry = activity.entry(pane_id.to_string()).or_insert(PaneActivity {
            content_hash: hash,
            last_change: now,
        });
        if entry.content_hash != hash {
            entry.content_hash = hash;
            entry.last_change = now;
        }
        let since_change = now.duration_since(entry.last_change).as_secs();

        // Claude's own per-pid status resolves the running/idle ambiguity
        // exactly, and (unlike the pane-content heuristic) doesn't misread a
        // focus/typing repaint as work — nor let a sibling session in the same
        // cwd flip this one to running. Checked lazily, only for claude panes
        // that aren't already pinned by a spinner or approval dialog.
        let claude_status =
            (agent == "claude").then(|| crate::claude_status::status_for_pid(agent_pid)).flatten();
        let (status, idle_secs) = match parsed.status.as_str() {
            "running" => ("running".to_string(), None),
            // An approval dialog blocks the agent even though its output just
            // changed, so this outranks everything below.
            "permission" => ("permission".to_string(), Some(since_change)),
            _ => match claude_status {
                Some(cs) if cs.busy => ("running".to_string(), None),
                Some(cs) => ("idle".to_string(), Some(cs.since_status_secs)),
                // Non-claude agent (or pre-status build): output still moving →
                // running even without a spinner marker.
                None if since_change < ACTIVITY_WINDOW_SECS => {
                    ("running".to_string(), None)
                }
                None => ("idle".to_string(), Some(since_change)),
            },
        };

        sessions.push(AgentSession {
            session_id: String::new(),
            pane_id: pane_id.to_string(),
            session_name: session_name.to_string(),
            window_index: window_index.to_string(),
            agent,
            cwd: cwd.to_string(),
            status,
            idle_secs,
            tail: parsed.tail,
            approval: None,
            finished: false,
            target: SessionTarget::Tmux {
                pane_id: pane_id.to_string(),
                agent_pid,
                start_time,
            },
        });
    }

    activity.retain(|k, _| seen.contains(k));
    (sessions, pane_pids)
}

/// Send literal keys to a pane, optionally followed by Enter.
pub fn send_keys(pane_id: &str, text: &str, enter: bool) -> Result<(), String> {
    let mut args = vec!["send-keys", "-t", pane_id, "-l", text];
    if text.is_empty() {
        args = vec!["send-keys", "-t", pane_id];
    }
    tmux(&args).ok_or_else(|| format!("send-keys to {pane_id} failed"))?;
    if enter {
        tmux(&["send-keys", "-t", pane_id, "Enter"])
            .ok_or_else(|| format!("send Enter to {pane_id} failed"))?;
    }
    Ok(())
}

/// Send one named key (`Escape`, `Enter`, …) to a pane.
pub fn send_key(pane_id: &str, key: &str) -> Result<(), String> {
    tmux(&["send-keys", "-t", pane_id, key])
        .map(|_| ())
        .ok_or_else(|| format!("send {key} to {pane_id} failed"))
}

pub fn kill_pane(pane_id: &str) -> Result<(), String> {
    tmux(&["kill-pane", "-t", pane_id]).ok_or_else(|| format!("kill-pane {pane_id} failed"))?;
    Ok(())
}

/// Launch an agent in a fresh detached tmux session.
pub fn launch(agent: &str, cwd: &str) -> Result<String, String> {
    let name = format!(
        "overlay-{}-{}",
        agent,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() % 100_000)
            .unwrap_or(0)
    );
    tmux(&["new-session", "-d", "-s", &name, "-c", cwd, agent])
        .ok_or_else(|| format!("failed to launch {agent} in {cwd}"))?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The servers agents share are not sessions, and a hook inside one must
    /// not trust the terminal it inherited.
    #[test]
    fn shared_servers_are_not_sessions() {
        let codex_server = "/home/u/.codex/packages/app-server-daemon/releases/0.160.0/bin/codex \
                            app-server --listen unix:// --managed-daemon";
        assert_eq!(shared_server(codex_server), Some("codex"));
        assert_eq!(agent_from_args(codex_server), None);
        assert_eq!(shared_server("/home/u/.opencode/bin/opencode serve --service"), Some("opencode"));
        assert_eq!(agent_from_args("opencode serve --stdio --port 0"), None);

        assert_eq!(shared_server("codex"), None);
        assert_eq!(agent_from_args("codex").as_deref(), Some("codex"));
        assert_eq!(agent_from_args("opencode -s ses_1").as_deref(), Some("opencode"));
        // A session merely working on something called "serve" is still one.
        assert_eq!(agent_from_args("claude serve").as_deref(), Some("claude"));
    }
}

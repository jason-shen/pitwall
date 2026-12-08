//! Filesystem layout. Settings live in `~/.config/pitwall/config.toml`; state
//! (the socket, worktrees, snapshots, logs) under `~/.pitwall`. With
//! `PITWALL_HOME` set, both go there.

use std::path::PathBuf;

pub fn home() -> PathBuf {
    if let Some(p) = std::env::var_os("PITWALL_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".pitwall")
}

pub fn socket() -> PathBuf {
    std::env::var_os("PITWALL_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join("pitwall.sock"))
}

/// The one settings file: the daemon's, the CLI's and both apps'.
/// `$XDG_CONFIG_HOME` is honoured; `PITWALL_CONFIG` names a file outright.
pub fn config() -> PathBuf {
    if let Some(p) = std::env::var_os("PITWALL_CONFIG") {
        return PathBuf::from(p);
    }
    if std::env::var_os("PITWALL_HOME").is_some() {
        return home().join("config.toml");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("pitwall").join("config.toml")
}

/// Before settings moved to ~/.config, the config lived here.
pub fn legacy_config() -> PathBuf {
    home().join("config.toml")
}

/// Move a config from the old place to the new one, once. Comments and
/// all; the old file is left behind renamed so it isn't read by mistake.
pub fn migrate_config() {
    let (new, old) = (config(), legacy_config());
    if new == old || new.exists() || !old.exists() {
        return;
    }
    if let Some(dir) = new.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::copy(&old, &new).is_ok() {
        let _ = std::fs::rename(&old, old.with_extension("toml.moved"));
    }
}
pub fn worktrees() -> PathBuf {
    home().join("worktrees")
}
/// `claude`, `codex` and the rest, each a script running `pitwall wrap`;
/// first on PATH in pitwall's terminals.
pub fn shims() -> PathBuf {
    home().join("shims")
}
/// pitwall's Agent Skill, in the folder the agent CLIs share.
pub fn agent_skill() -> PathBuf {
    expand("~/.agents/skills/pitwall/SKILL.md")
}
/// Startup files that load yours and then put the shims back in front.
pub fn shell_init() -> PathBuf {
    home().join("shell")
}
pub fn snapshots() -> PathBuf {
    home().join("snapshots")
}
pub fn memory_db() -> PathBuf {
    home().join("memory.db")
}
/// Where sessions that learn from transcripts run, so they don't show up
/// among a project's own Claude sessions.
pub fn memory_runs() -> PathBuf {
    home().join("memory-runs")
}
pub fn audit_log() -> PathBuf {
    home().join("audit.jsonl")
}
pub fn runbooks() -> PathBuf {
    home().join("runbooks")
}
pub fn workflows() -> PathBuf {
    home().join("workflows.json")
}
pub fn daemon_log() -> PathBuf {
    home().join("daemon.log")
}

/// Expand a leading `~/`.
pub fn expand(p: &str) -> PathBuf {
    if p == "~" {
        return dirs::home_dir().unwrap_or_default();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(p)
}

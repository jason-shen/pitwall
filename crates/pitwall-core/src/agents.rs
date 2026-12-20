//! Which tasks are agents, and how agents find and talk to each other.

use crate::proto::TaskInfo;

/// Coding-agent CLIs recognised when one is running in a plain terminal.
pub const AGENT_PROGRAMS: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "gemini",
    "aider",
    "goose",
    "amp",
    "cursor-agent",
    "crush",
    "qwen",
    "kimi",
    "droid",
    "copilot",
    "cline",
    "auggie",
    // Antigravity's CLI.
    "agy",
    // Nous Research's Hermes Agent.
    "hermes",
    "openclaw",
];

/// The agent a task runs: the one pitwall started, or one typed into a
/// terminal (`claude` in term-1). None for a terminal running anything else.
pub fn agent_kind(t: &TaskInfo) -> Option<&str> {
    if t.agent != "shell" {
        return Some(&t.agent);
    }
    t.fg.as_deref().filter(|f| AGENT_PROGRAMS.contains(f))
}

pub fn is_agent(t: &TaskInfo) -> bool {
    agent_kind(t).is_some()
}

// What an agent's name looks like in a banner or title, and its program.
const NAMES: &[(&str, &str)] = &[
    ("claude code", "claude"),
    ("openai codex", "codex"),
    ("gemini cli", "gemini"),
    ("opencode", "opencode"),
    ("aider", "aider"),
    ("copilot", "copilot"),
    ("cursor agent", "cursor-agent"),
    ("antigravity", "agy"),
    ("hermes agent", "hermes"),
    ("openclaw", "openclaw"),
];

// Bottom-of-screen text only an agent's own UI shows.
const AGENT_UI: &[&str] = &[
    "esc to interrupt",
    "esc to cancel",
    "ctrl+c to interrupt",
    "? for shortcuts",
    "shift+tab",
    "auto mode on",
    "/model to change",
    ">_ openai codex",
    "ctrl+p commands",
    "do you want to",
    "enter to confirm",
];

/// The agent in an SSH session, read off its screen as keel does: there the
/// foreground process is ssh, so the title and screen are all there is. A
/// leading name in the title counts on its own; a name elsewhere on screen
/// only alongside the agent's UI, so `cat`-ing a README that mentions Claude
/// Code doesn't.
pub fn agent_on_screen(title: &str, bottom: &str, screen: &str) -> Option<&'static str> {
    let t = title
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim()
        .to_lowercase();
    if let Some((_, prog)) = NAMES.iter().find(|(n, _)| t.starts_with(n)) {
        return Some(prog);
    }
    // Claude Code titles itself "✳ <topic>" once it knows the topic.
    if title.trim_start().starts_with('✳') {
        return Some("claude");
    }
    // Shells set the title to the command they're running.
    let cmd = t.split_whitespace().next().unwrap_or("");
    if let Some(p) = AGENT_PROGRAMS.iter().find(|p| **p == cmd) {
        return Some(p);
    }
    let low = bottom.to_lowercase();
    // Claude Code and Codex frame their input box with a rule the pane's width.
    let rule = bottom.lines().any(|l| {
        let l = l.trim();
        let dashes = l.chars().filter(|&c| c == '─').count();
        dashes >= 16 && dashes * 10 >= l.chars().count() * 9
    });
    if !rule && !AGENT_UI.iter().any(|u| low.contains(u)) {
        return None;
    }
    let whole = screen.to_lowercase();
    NAMES
        .iter()
        .find(|(n, _)| whole.contains(n))
        .map(|(_, prog)| *prog)
}

/// How a message from another agent reads in the receiver's prompt. One
/// line: a newline typed into an agent's input box would submit it early.
pub fn message_line(from: Option<&str>, text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match from {
        Some(f) => format!("[message from agent {f}; reply with: pitwall tell {f} \"...\"] {text}"),
        None => text,
    }
}

/// What an agent is told about working alongside the others. Claude Code
/// gets it in its system prompt and Codex in its developer instructions;
/// the rest find it as a skill (`skill()`). Any agent can print it with
/// `pitwall guide`.
pub const GUIDE: &str = "\
You are running inside pitwall, a workspace where several coding agents work side by side. \
Your own task id is in $PITWALL_TASK_ID. You can coordinate with the other agents through the \
`pitwall` command in your shell. When the user mentions another agent, or work going on in another \
repo or folder, run `pitwall agents` to find it by its folder and topic and talk to it with \
`pitwall tell`; it is not in your own tool's session or conversation list. An `@<id>` in what the \
user writes names one of these agents, not a file.
- `pitwall agents` lists every agent and terminal: id, status (working, idle, waiting, exited), \
folder and what it is working on.
- `pitwall tell <id> \"<message>\"` types a message into that agent's prompt and submits it. \
It is told the message came from you and how to answer.
- `pitwall read <id>` prints the last lines of its screen (`-n 80` for more).
- `pitwall wait <id>` blocks until it finishes its turn (`--timeout <secs>`, default 600).
- `pitwall brief` lists the steps of the brief you were handed, if any; `pitwall brief tick <n>` \
marks step n done.
- `pitwall recall \"<words>\"` searches what earlier sessions learned about this project. \
`pitwall remember \"<one fact>\" [--kind decision|convention|gotcha|fact] [--path <file>]` keeps \
something a later session should know: a decision and why, a convention, a trap you fell into \
and the way out. Not what the code, README or git history already say, and never secrets. \
Memories that match the prompt are handed to you as <pitwall-memory> notes.
A message from another agent arrives in your prompt as `[message from agent <id>; reply with: ...] <text>`. \
Answer it with `pitwall tell <id> \"...\"` once you have something to say. Only message other agents \
when the work calls for it: to hand something off, ask for something only they know, or report back.
If you were started in a git worktree under ~/.pitwall/worktrees, it is on a branch made for you and \
pitwall merges that branch when your work is accepted. Commit there, and don't check out or create \
other branches. When asked to work on a branch with a particular name, rename yours with \
`git branch -m <name>` so the work stays where pitwall can see it.";

/// Marks the skill file as pitwall's to rewrite. A SKILL.md without it is
/// yours and left alone.
pub const SKILL_MARK: &str =
    "<!-- Written by pitwall each time it starts. Delete this line to keep your own version. -->";

/// The guide as an Agent Skill in ~/.agents/skills, which Antigravity,
/// Codex, opencode and Kimi read. Most of them have no flag for extra
/// instructions, and a skill's description is what gets an agent to open it
/// when you say "ask my other agent".
pub fn skill() -> String {
    format!(
        "---\n\
         name: pitwall\n\
         description: \"Talk to the other coding agents running beside you in pitwall. Use whenever \
         the user mentions another agent, another terminal or session, or work going on in another \
         repo or folder ('ask my agent in X', 'tell the other agent', 'what is the agent on Y \
         doing'), or you need to hand off, ask or report to another agent. Only applies when \
         $PITWALL_TASK_ID is set.\"\n\
         ---\n\n\
         {SKILL_MARK}\n\n\
         If $PITWALL_TASK_ID isn't set in your environment you aren't running in pitwall, and \
         none of this applies.\n\n\
         {GUIDE}\n"
    )
}

/// `-c developer_instructions=…` for Codex, with the guide added. The
/// override replaces the key outright, so instructions you set in
/// ~/.codex/config.toml are kept in front of it.
pub fn codex_instructions() -> String {
    let home = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")));
    let yours = home
        .and_then(|h| std::fs::read_to_string(h.join("config.toml")).ok())
        .and_then(|s| s.parse::<toml::Table>().ok())
        .and_then(|t| t.get("developer_instructions")?.as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty());
    codex_override(yours.as_deref())
}

fn codex_override(yours: Option<&str>) -> String {
    let text = match yours {
        Some(y) => format!("{y}\n\n{GUIDE}"),
        None => GUIDE.to_string(),
    };
    // A JSON string is a valid TOML basic string.
    format!(
        "developer_instructions={}",
        serde_json::to_string(&text).unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_one_line_and_say_who_sent_them() {
        let m = message_line(Some("fix-auth"), "tests pass\nnow merge  it");
        assert_eq!(
            m,
            "[message from agent fix-auth; reply with: pitwall tell fix-auth \"...\"] tests pass now merge it"
        );
        assert_eq!(message_line(None, "hi\nthere"), "hi there");
    }

    #[test]
    fn codex_gets_the_guide_after_your_own_instructions() {
        let t: toml::Table = codex_override(Some("Be brief.")).parse().unwrap();
        let s = t["developer_instructions"].as_str().unwrap();
        assert!(s.starts_with("Be brief.\n\n"));
        assert!(s.ends_with(GUIDE));
        let t: toml::Table = codex_override(None).parse().unwrap();
        assert_eq!(t["developer_instructions"].as_str(), Some(GUIDE));
    }

    #[test]
    fn the_skill_has_frontmatter_an_agent_can_read() {
        let s = skill();
        let front = s.strip_prefix("---\n").unwrap().split("\n---\n").next().unwrap();
        assert!(front.lines().any(|l| l == "name: pitwall"));
        let desc = front.lines().find(|l| l.starts_with("description: \"")).unwrap();
        // One quoted line, no stray double quote inside.
        assert!(desc.ends_with('"') && desc.matches('"').count() == 2);
        assert!(s.contains(SKILL_MARK) && s.contains(GUIDE));
    }

    #[test]
    fn agents_over_ssh() {
        assert_eq!(agent_on_screen("✳ Fix login bug", "", ""), Some("claude"));
        assert_eq!(agent_on_screen("codex", "", ""), Some("codex"));
        assert_eq!(agent_on_screen("agy", "", ""), Some("agy"));
        assert_eq!(agent_on_screen("jason@box: ~", "$ ", ""), None);
        let banner = "✻ Welcome to Claude Code!\n";
        assert_eq!(agent_on_screen("", "? for shortcuts", banner), Some("claude"));
        // A README that mentions it, with no agent UI below.
        assert_eq!(agent_on_screen("", "$ cat README.md", banner), None);
    }
}

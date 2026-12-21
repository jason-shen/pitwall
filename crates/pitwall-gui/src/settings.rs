//! The app's settings: `[app]` and `[keys]` in the shared config.toml. The
//! names you give projects and tabs, and what's folded, are state rather
//! than settings, so they're kept in `~/.pitwall/state.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TermFont {
    pub name: String,
    pub path: PathBuf,
    /// Face index inside a .ttc collection.
    #[serde(default)]
    pub index: u32,
}

/// A saved command to run in a terminal.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Snippet {
    pub name: String,
    pub body: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CursorStyle {
    #[default]
    Block,
    Underline,
    Bar,
}

/// What the sidebar lists.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SidebarTab {
    #[default]
    Projects,
    Remotes,
    Keys,
    Tiller,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// None is the system monospace font.
    pub font: Option<TermFont>,
    pub font_size: f32,
    pub font_weight: u16,
    pub bold_weight: u16,
    pub line_height: f32,
    pub scheme: String,
    pub cursor: CursorStyle,
    pub cursor_blink: bool,
    pub bold_is_bright: bool,
    /// Selecting text in a terminal copies it.
    pub copy_on_select: bool,
    /// macOS: Option+key sends Esc+key (Meta), as Claude Code's Option
    /// shortcuts and readline want. Characters a keyboard layout makes with
    /// Option, like `@` or `{` on German and French layouts, still type.
    pub option_meta: bool,
    /// How much of the scheme background covers the desktop in a see-through window.
    pub opacity: f32,
    /// Only read at startup; winit can't make an existing window transparent.
    pub see_through: bool,
    /// macOS only.
    pub blur: f32,
    /// "builtin", "$EDITOR", or a command such as "nvim" or "code".
    pub editor: String,
    /// Agent the command bar starts for a typed task.
    pub default_agent: String,
    /// New agents get their own branch and worktree.
    pub worktree: bool,
    /// The daemon holds off idle sleep while an agent is working.
    pub keep_awake: bool,
    /// Shows the Tiller tab: tmux sessions on machines running tillerd.
    pub tiller: bool,
    pub tiller_hosts: Vec<pitwall_core::tiller::TillerHost>,
    /// Screen windows stretch the picture over the whole window.
    pub screen_fill: bool,
    /// Agent each project's reviewer runs.
    pub reviewer_agent: String,
    /// The daemon reviews an agent's worktree each time it finishes a turn
    /// with changes. Read by the daemon from config.toml.
    pub review_agents: bool,
    /// What a review finds goes straight back to the agent, without asking
    /// you first. New agents start with this; each can be changed.
    pub review_auto: bool,
    /// The old card-keys modifier, read once to seed the card keys in
    /// `[keys]`; the keys themselves are what count now.
    #[serde(skip_serializing)]
    pub tile_mod: crate::tiling::TileMod,
    /// The tab strip runs along the bottom of the stage instead of the top.
    pub tabs_bottom: bool,
    /// Show the notes on what each change does in Changes.
    pub diff_notes: bool,
    pub snippets: Vec<Snippet>,
    /// Post a system notification when an agent needs you or finishes while
    /// pitwall is in the background.
    pub system_notifications: bool,
    /// A short sound when an agent needs you or wants to run a command.
    pub notify_sound: bool,
    /// UI language code ("en", "zh", "ko", "ja", "de", "es", "fr").
    pub language: String,
    /// Every command's keys, written as `[keys]`.
    #[serde(skip)]
    pub keys: crate::keys::Keymap,
    /// Names you gave projects, by root folder.
    #[serde(skip)]
    pub project_names: std::collections::BTreeMap<String, String>,
    /// Names you gave terminals and agents, by task id.
    #[serde(skip)]
    pub labels: std::collections::BTreeMap<String, String>,
    /// Names you gave remotes, by their name in the config.
    #[serde(skip)]
    pub remote_names: std::collections::BTreeMap<String, String>,
    /// Remote groups in the order they're listed, and which group each
    /// remote is in. A remote in none is Ungrouped. Kept here rather than in
    /// config.toml so ~/.ssh/config hosts can be grouped too.
    #[serde(skip)]
    pub remote_groups: Vec<String>,
    #[serde(skip)]
    pub remote_group: std::collections::BTreeMap<String, String>,
    /// Groups folded up in the sidebar ("" is Ungrouped).
    #[serde(skip)]
    pub folded_remote_groups: std::collections::BTreeSet<String>,
    /// ~/.ssh/config hosts removed from the app; the file isn't touched.
    #[serde(skip)]
    pub hidden_remotes: std::collections::BTreeSet<String>,
    /// Projects folded up in the sidebar tree, by root folder.
    #[serde(skip)]
    pub folded_projects: std::collections::BTreeSet<String>,
    /// Projects removed from the sidebar. Only the folder pitwall was opened
    /// in needs this; a project with no terminals left drops off by itself.
    #[serde(skip)]
    pub hidden_projects: std::collections::BTreeSet<String>,
    /// AGENTS sorted by latest activity instead of what needs you.
    #[serde(skip)]
    pub agents_by_recent: bool,
    #[serde(skip)]
    pub sidebar_tab: SidebarTab,
    /// The first-run language picker has been shown.
    #[serde(skip)]
    pub welcomed: bool,
    /// Tab order you dragged into, by project root. Tabs not listed (new
    /// ones) go after, oldest first.
    #[serde(skip)]
    pub tab_order: std::collections::BTreeMap<String, Vec<String>>,
}

/// What's kept in state.json. Also how the old gui.json is read for it.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct State {
    project_names: std::collections::BTreeMap<String, String>,
    labels: std::collections::BTreeMap<String, String>,
    remote_names: std::collections::BTreeMap<String, String>,
    remote_groups: Vec<String>,
    remote_group: std::collections::BTreeMap<String, String>,
    folded_remote_groups: std::collections::BTreeSet<String>,
    hidden_remotes: std::collections::BTreeSet<String>,
    folded_projects: std::collections::BTreeSet<String>,
    hidden_projects: std::collections::BTreeSet<String>,
    agents_by_recent: bool,
    sidebar_tab: SidebarTab,
    tab_order: std::collections::BTreeMap<String, Vec<String>>,
    /// None in a state.json from before the welcome existed.
    welcomed: Option<bool>,
}

pub const FONT_SIZE_MIN: f32 = 8.0;
pub const FONT_SIZE_MAX: f32 = 32.0;
pub const FONT_SIZE_DEFAULT: f32 = 13.5;
pub const BLUR_MAX: f32 = 64.0;

impl Default for Settings {
    fn default() -> Self {
        Self {
            font: None,
            font_size: FONT_SIZE_DEFAULT,
            font_weight: 400,
            bold_weight: 700,
            line_height: 1.0,
            scheme: "Pitwall Dark".into(),
            cursor: CursorStyle::Block,
            cursor_blink: false,
            bold_is_bright: true,
            copy_on_select: false,
            option_meta: true,
            opacity: 0.85,
            see_through: false,
            blur: 20.0,
            editor: "builtin".into(),
            default_agent: "claude".into(),
            worktree: true,
            keep_awake: true,
            tiller: false,
            tiller_hosts: vec![],
            screen_fill: false,
            reviewer_agent: "claude".into(),
            review_agents: true,
            review_auto: false,
            tile_mod: Default::default(),
            tabs_bottom: false,
            diff_notes: true,
            snippets: vec![],
            system_notifications: true,
            notify_sound: true,
            language: "en".into(),
            labels: Default::default(),
            remote_names: Default::default(),
            remote_groups: vec![],
            remote_group: Default::default(),
            folded_remote_groups: Default::default(),
            hidden_remotes: Default::default(),
            folded_projects: Default::default(),
            hidden_projects: Default::default(),
            agents_by_recent: false,
            sidebar_tab: SidebarTab::Projects,
            welcomed: false,
            tab_order: Default::default(),
            project_names: Default::default(),
            // Ctrl+Alt: Alt+h/j/k/l, Alt+Enter and friends belong to the
            // programs in the terminal.
            keys: crate::keys::Keymap::new(None, Some("ctrl+alt")).0,
        }
    }
}

fn state_path() -> PathBuf {
    pitwall_core::paths::home().join("state.json")
}

/// Where the app's settings lived before config.toml.
fn legacy_path() -> PathBuf {
    pitwall_core::paths::home().join("gui.json")
}

fn invalid(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
}

/// Put [app] (with its sub-tables) and then [keys] after everything else,
/// whatever order they were added in, so the daemon's sections read first.
fn place_last(doc: &mut toml_edit::DocumentMut) {
    fn max_pos(t: &toml_edit::Table) -> isize {
        let mut m = t.position().unwrap_or(0);
        for (_, item) in t.iter() {
            match item {
                toml_edit::Item::Table(sub) => m = m.max(max_pos(sub)),
                toml_edit::Item::ArrayOfTables(a) => {
                    for sub in a.iter() {
                        m = m.max(max_pos(sub));
                    }
                }
                _ => {}
            }
        }
        m
    }
    fn place(t: &mut toml_edit::Table, next: &mut isize) {
        t.set_position(Some(*next));
        *next += 1;
        for (_, item) in t.iter_mut() {
            match item {
                toml_edit::Item::Table(sub) => place(sub, next),
                toml_edit::Item::ArrayOfTables(a) => {
                    for sub in a.iter_mut() {
                        place(sub, next);
                    }
                }
                _ => {}
            }
        }
    }
    let mut next = doc
        .iter()
        .filter(|(k, _)| *k != "app" && *k != "keys")
        .filter_map(|(_, v)| v.as_table())
        .map(max_pos)
        .max()
        .unwrap_or(0)
        + 1;
    for name in ["app", "keys"] {
        if let Some(t) = doc.get_mut(name).and_then(|i| i.as_table_mut()) {
            place(t, &mut next);
        }
    }
}

/// The language the system is set to, for the first-run picker to start on.
/// An app opened from the Dock has no LANG, so macOS is asked directly.
fn system_language() -> crate::i18n::Lang {
    use crate::i18n::Lang;
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() && v != "C" && v != "POSIX" {
                return Lang::from_code(&v);
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
    {
        // ( "zh-Hans-CN", "en-US" ): the first is the one in use.
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(first) = text.split('"').nth(1) {
            return Lang::from_code(first);
        }
    }
    Lang::En
}

impl Settings {
    /// Read the settings, and anything in the file that couldn't be used.
    pub fn load() -> (Self, Vec<String>) {
        pitwall_core::paths::migrate_config();
        let mut problems = vec![];
        let text = std::fs::read_to_string(pitwall_core::paths::config()).unwrap_or_default();
        let table: toml::Table = toml::from_str(&text).unwrap_or_else(|e| {
            problems.push(format!("config.toml: {e}"));
            toml::Table::new()
        });
        let legacy = std::fs::read(legacy_path()).ok();
        let mut s: Settings = match table.get("app") {
            Some(v) => v.clone().try_into().unwrap_or_else(|e| {
                problems.push(format!("config.toml [app]: {e}"));
                Settings::default()
            }),
            None => legacy
                .as_deref()
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or_default(),
        };
        let state_file = std::fs::read(state_path()).ok();
        // Someone who used the app before the welcome existed has a state
        // file or an [app] table already, and doesn't need it.
        let used_before = state_file.is_some() || legacy.is_some() || table.contains_key("app");
        let state: State = state_file
            .or(legacy)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        s.welcomed = state.welcomed.unwrap_or(used_before);
        if !s.welcomed && !table.contains_key("app") {
            s.language = system_language().code().to_string();
        }
        s.project_names = state.project_names;
        s.labels = state.labels;
        s.remote_names = state.remote_names;
        s.remote_groups = state.remote_groups;
        s.remote_group = state.remote_group;
        s.folded_remote_groups = state.folded_remote_groups;
        s.hidden_remotes = state.hidden_remotes;
        s.folded_projects = state.folded_projects;
        s.hidden_projects = state.hidden_projects;
        s.agents_by_recent = state.agents_by_recent;
        s.sidebar_tab = state.sidebar_tab;
        s.tab_order = state.tab_order;
        // Until [keys] is written, the card keys follow the old setting.
        let cards = match (table.contains_key("keys"), s.tile_mod) {
            (true, _) | (false, crate::tiling::TileMod::Alt | crate::tiling::TileMod::CtrlAlt) => {
                Some("ctrl+alt")
            }
            (false, crate::tiling::TileMod::Off) => None,
        };
        let (keys, p) =
            crate::keys::Keymap::new(table.get("keys").and_then(|v| v.as_table()), cards);
        s.keys = keys;
        problems.extend(p);
        // Settings still in gui.json move into config.toml now.
        if !table.contains_key("app") && legacy_path().exists() && s.save().is_ok() {
            let _ = std::fs::rename(legacy_path(), legacy_path().with_extension("json.moved"));
        }
        (s, problems)
    }

    /// Write `[app]` and `[keys]` into config.toml, in place: the daemon's
    /// sections and your comments elsewhere in the file stay as they are.
    /// A file that doesn't parse is left alone rather than overwritten.
    pub fn save(&self) -> std::io::Result<()> {
        let path = pitwall_core::paths::config();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => pitwall_core::config::DEFAULT_TOML.to_string(),
        };
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(invalid)?;
        let ours: toml_edit::DocumentMut = toml::to_string(self)
            .map_err(invalid)?
            .parse()
            .map_err(invalid)?;
        if !doc.contains_table("app") {
            let mut t = toml_edit::Table::new();
            t.decor_mut().set_prefix(
                "\n# The app's settings. Settings in the app (cmd+,) writes these; edit them\n# here or there.\n",
            );
            doc.insert("app", toml_edit::Item::Table(t));
        }
        let app = doc["app"]
            .as_table_mut()
            .ok_or_else(|| invalid("[app] isn't a table"))?;
        let gone: Vec<String> = app
            .iter()
            .map(|(k, _)| k.to_string())
            .filter(|k| !ours.contains_key(k))
            .collect();
        for k in gone {
            app.remove(&k);
        }
        for (k, v) in ours.iter() {
            app.insert(k, v.clone());
        }
        if !doc.contains_table("keys") {
            let mut t = toml_edit::Table::new();
            t.decor_mut().set_prefix(
                "\n# Shortcuts. \"cmd\" is Cmd on macOS and Ctrl elsewhere; a list gives a\n# command more than one; \"\" leaves it without. Settings > Shortcuts rebinds.\n",
            );
            doc.insert("keys", toml_edit::Item::Table(t));
        }
        let keys = doc["keys"]
            .as_table_mut()
            .ok_or_else(|| invalid("[keys] isn't a table"))?;
        for (k, v) in self.keys.to_toml().iter() {
            keys.insert(k, v.clone());
        }
        place_last(&mut doc);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, doc.to_string())?;
        std::fs::rename(tmp, &path)?;

        let state = State {
            project_names: self.project_names.clone(),
            labels: self.labels.clone(),
            remote_names: self.remote_names.clone(),
            remote_groups: self.remote_groups.clone(),
            remote_group: self.remote_group.clone(),
            folded_remote_groups: self.folded_remote_groups.clone(),
            hidden_remotes: self.hidden_remotes.clone(),
            folded_projects: self.folded_projects.clone(),
            hidden_projects: self.hidden_projects.clone(),
            agents_by_recent: self.agents_by_recent,
            sidebar_tab: self.sidebar_tab,
            tab_order: self.tab_order.clone(),
            welcomed: Some(self.welcomed),
        };
        let sp = state_path();
        if let Some(dir) = sp.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = sp.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&state).unwrap_or_default())?;
        std::fs::rename(tmp, sp)
    }

    pub fn bump_font(&mut self, by: f32) {
        self.font_size = (self.font_size.round() + by).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
    }
}

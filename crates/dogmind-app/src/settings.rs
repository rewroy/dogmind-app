//! What the app remembers: its providers and choices, as JSON in its own folder. The API keys stay out of it: a provider
//! says that Credential Manager holds its key, or names a variable or a file that does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

fn deserialize_opt_string_or_u32<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => n.as_u64().map(|v| v.to_string()),
        _ => None,
    })
}

fn deserialize_expert_keep_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(serde_json::Value::Object(map)) = value {
        for (model, v) in map {
            if let Some(n) = v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                out.insert(model, n);
            }
        }
    }
    Ok(out)
}

use crate::keys::{self, KeyStore};
use crate::lang::{t, tf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `straydog.exe` beside this app, started by it.
    Embedded,
    /// Any OpenAI-compatible API: Straydog on another machine, llama-server, a service with an API key.
    Server,
    /// A ChatGPT plan through the Codex CLI.
    Codex,
    /// Claude through its API, with an API key.
    Anthropic,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Embedded, Kind::Server, Kind::Codex, Kind::Anthropic];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Embedded => "On this PC (Straydog)",
            Kind::Server => "Another computer or an online service",
            Kind::Codex => "ChatGPT plan (Codex)",
            Kind::Anthropic => "Claude (API key)",
        }
    }
}

/// What the panel on the right shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RightView {
    /// The folder's files as a tree.
    Files,
    /// The session's tasks, what waits, the changes and the engine. (A name no version of this app knows is this too: the file is not refused for it.)
    #[default]
    #[serde(other)]
    Overview,
}

/// What the central panel shows within a session. (The terminal was a third, `terminal`, before it became the panel under them: a file that says it reads as the conversation.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CenterView {
    Timeline,
    #[default]
    #[serde(other)]
    Conversation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    pub kind: Kind,
    /// `http://host:port/v1`, for a server; empty for Claude means its own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// Empty: what the provider offers first.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Where its key is: see `KeySource`. Never the key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
}

/// What the setting for a key says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    None,
    /// In Credential Manager, under this name: `credential:NAME`.
    Stored(String),
    /// In a variable of the environment: `env:NAME`.
    Variable(String),
    /// In a file: a path. Nothing offers this any more, and what was set so keeps working.
    File(String),
}

impl KeySource {
    pub fn of(setting: &str) -> KeySource {
        let setting = setting.trim();
        if setting.is_empty() {
            KeySource::None
        } else if let Some(target) = setting.strip_prefix(CREDENTIAL) {
            KeySource::Stored(target.to_string())
        } else if let Some(name) = setting.strip_prefix("env:") {
            KeySource::Variable(name.to_string())
        } else {
            KeySource::File(setting.to_string())
        }
    }

    /// The key it leads to; an empty setting is no key, and one that cannot be read is an error, in words without the key.
    pub fn read(&self, owner: &str, store: &dyn KeyStore) -> Result<Option<String>, String> {
        match self {
            KeySource::None => Ok(None),
            KeySource::Stored(target) => match store.read(target)? {
                Some(key) => Ok(Some(key)),
                None => Err(tf("{0}: the saved API key is gone. Paste it again in Settings.", &[&owner])),
            },
            KeySource::Variable(name) => crate::machine::fresh_variable(name).map(Some).ok_or_else(|| tf("{0} has no API key yet: paste one in Settings, under Connections. (It would come from the variable {1}, which is not set.)", &[&owner, &name])),
            KeySource::File(path) => std::fs::read_to_string(path).map(|text| Some(text.trim().to_string())).map_err(|error| format!("{owner}: {path}: {error}")),
        }
    }
}

/// How a setting says Credential Manager has the key.
pub const CREDENTIAL: &str = "credential:";

/// A name for a new key in Credential Manager, not one that another setting uses. It stays when the provider is renamed.
pub fn new_key_target(owner: &str, in_use: &[&str]) -> String {
    let clean: String = owner.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let taken = |name: &str| in_use.iter().any(|setting| matches!(KeySource::of(setting), KeySource::Stored(target) if target == name));
    if !taken(&clean) {
        return clean;
    }
    (2..).map(|at| format!("{clean}-{at}")).find(|name| !taken(name)).unwrap_or(clean)
}

/// What a person is told when a key could not be taken out of Credential Manager: it is still kept there. The same words wherever a key is removed.
pub fn key_not_removed(error: &str) -> String {
    tf("The key could not be removed from Windows Credential Manager, so it is still kept there: {0}", &[&error])
}

/// Takes away the key that a setting names, when it names one in Credential Manager. None: it is done, or there was nothing to do. Some: what to tell the person.
pub fn remove_key(store: &dyn KeyStore, setting: &str) -> Option<String> {
    let KeySource::Stored(target) = KeySource::of(setting) else { return None };
    store.remove(&target).err().map(|error| key_not_removed(&error))
}

/// Whether this can be the name of a variable of the environment; a key pasted there cannot.
pub fn is_variable_name(name: &str) -> bool {
    let mut letters = name.chars();
    let valid_ident = letters.next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && letters.all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid_ident && !starts_like_secret_key(name)
}

impl ProviderConfig {
    /// The key it names; an empty setting is no key, one that cannot be read is an error.
    pub fn key(&self) -> Result<Option<String>, String> {
        KeySource::of(&self.api_key).read(&self.name, keys::store())
    }

    /// What is wrong with it as typed.
    pub fn problem(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some(t("A connection needs a name.").into());
        }
        // (a name goes to the settings file, to error messages and to the name of the key in Credential Manager)
        if holds_a_key_itself(&self.name) {
            return Some(t(NAME_HOLDS_A_KEY).into());
        }
        if address_holds_a_key(&self.base_url) {
            return Some(t(ADDRESS_HOLDS_A_KEY).into());
        }
        if self.kind == Kind::Server && dogmind_agent::http::Url::parse(self.base_url.trim()).is_err() {
            return Some(t("An address looks like http://192.168.1.20:8080/v1").into());
        }
        if self.kind == Kind::Anthropic && !self.base_url.trim().is_empty() && dogmind_agent::http::Url::parse(self.base_url.trim()).is_err() {
            return Some(t("An address looks like https://api.anthropic.com/v1, or leave it empty.").into());
        }
        if self.kind == Kind::Anthropic && self.api_key.trim().is_empty() {
            return Some(t("Claude needs an API key: paste it here.").into());
        }
        if let KeySource::Variable(name) = KeySource::of(&self.api_key) {
            if !is_variable_name(&name) {
                return Some(t(VARIABLE_NAME_ONLY).into());
            }
        }
        None
    }
}

/// Whether the engine may keep the conversation's state for the next start. The state is sealed for the Windows account, which opens it without
/// the passphrase: where the conversations are encrypted, it may be kept only if the key is remembered on this PC, which Windows opens for the account
/// in the same way. (Then the state is no more readable than the key.)
pub fn keep_conversation_allowed(encrypted: bool, remembered: bool) -> bool {
    !encrypted || remembered
}

/// The option as it stands, given what the person chose: turned off where the encryption does not allow it. (Turning that combination on turns the
/// option off; the choice is not given back when the combination goes.)
pub fn keep_conversation_after(chosen: bool, encrypted: bool, remembered: bool) -> bool {
    chosen && keep_conversation_allowed(encrypted, remembered)
}

/// What to do with a key pasted in a connection's name.
pub const NAME_HOLDS_A_KEY: &str = "That looks like a key, and a name is written in the settings file and in messages. Give the connection a name of your own, and paste the key in the API key field.";

/// What to do with a key put in an address.
pub const ADDRESS_HOLDS_A_KEY: &str = "An address may not hold a key (user:password@ or ?key=): it is written in the settings file and in messages. Paste the key in the API key field, and leave it out of the address.";

/// Whether an address carries a key in it: as user information (`user:password@host`, which is a key as much as a password is), or in a query parameter that is named as keys are
/// (`?key=`, `?api_key=`, `?token=`...) or whose value looks like one. Google's own examples put the key in `?key=`. An ordinary query (`?v=2`) is not one.
pub fn address_holds_a_key(address: &str) -> bool {
    let address = address.trim();
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return true;
    }
    let Some((_, query)) = rest.split_once('?') else { return false };
    let query = query.split('#').next().unwrap_or("");
    const NAMES: [&str; 9] = ["key", "api_key", "apikey", "api-key", "token", "access_token", "auth", "secret", "password"];
    query.split(['&', ';']).filter(|pair| !pair.is_empty()).any(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        NAMES.contains(&name.trim().to_ascii_lowercase().as_str()) && !value.is_empty() || holds_a_key_itself(value)
    })
}

/// What to do with a key where the name of a variable is asked for.
pub const VARIABLE_NAME_ONLY: &str = "That is not the name of an environment variable. A key itself goes in the API key field above.";

fn starts_like_secret_key(value: &str) -> bool {
    const OPENINGS: [&str; 10] = ["sk-", "sk_", "rk_", "xai-", "gsk_", "ghp_", "gho_", "github_pat_", "AIza", "pk-"];
    OPENINGS.iter().any(|opening| value.starts_with(opening))
        || (value.len() == 20 && (value.starts_with("AKIA") || value.starts_with("ASIA")) && value.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
}

fn is_plain_env_var_name(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && value.contains('_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !starts_like_secret_key(value)
}

/// Whether what is in a setting that names where a key is looks like the key: the settings are a plain file, and its words would be shown in errors.
pub fn holds_a_key_itself(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.starts_with("env:") || value.contains(['\\', '/', ' ', ':']) {
        return false;
    }
    if starts_like_secret_key(value) {
        return true;
    }
    // Non-ASCII connection names (e.g. Japanese) and ALL_CAPS_ENV_VAR identifiers are not API keys.
    value.is_ascii() && value.chars().count() >= 24 && !value.contains('.') && !is_plain_env_var_name(value)
}

/// How many workspaces the list keeps: what commands were given in one that falls off it is taken back (`dogmind_agent::workspace_grants`).
pub const WORKSPACES_KEPT: usize = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub providers: Vec<ProviderConfig>,
    pub active: String,
    pub workspace: Option<PathBuf>,
    /// Folders a session was started in, the latest first.
    pub workspaces: Vec<PathBuf>,
    pub mode: String,
    pub effort: Option<String>,
    pub safe_commands: bool,
    pub show_thinking: bool,
    /// Tool calls in a row as one line.
    pub compact_tools: bool,
    /// The engine inside the app: its VRAM budget in GiB, its context in tokens and its port.
    pub vram: Option<f64>,
    /// Optional multi-GPU selection (`--gpu`, e.g. `"0,1"`), per-GPU VRAM (`--vram`, e.g. `"30,10"`), and split mode (`--split-mode`, `"experts"` or `"layer"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_per_gpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_mode: Option<String>,
    /// Disable Straydog on-disk prefix cache (`--no-prefix-cache`). Automatically enforced when conversations are encrypted without a remembered key.
    #[serde(default)]
    pub no_prefix_cache: bool,
    pub context: Option<u32>,
    /// Speed first, for a PC short of memory: the engine leaves a partially resident model's low-weight routes on the CPU out
    /// (`--expert-floor`). Off by default; it changes answers a little.
    pub speed_first: bool,
    /// Enable the pinned Japanese-fix output-head LoRA (`--lora`) when running Qwen4-35B-A3B.
    #[serde(default)]
    pub qwen4_ja_lora: bool,
    /// Optional per-model routed-expert pruning count (`--expert-keep`), keyed by model name
    /// (e.g. `"Qwen3.8-Flash-Next": 480`, `"DeepSeek-V4.1-Flash-1214": 320`).
    /// Missing entry keeps all experts. Ignored automatically for unsupported models or older `straydog.exe` builds.
    #[serde(default, deserialize_with = "deserialize_expert_keep_map", skip_serializing_if = "BTreeMap::is_empty")]
    pub expert_keep: BTreeMap<String, u32>,
    /// Optional concurrent request slot setting (`--parallel`, e.g. `"auto"`, `"1"`, `"2"`, `"4"`, or JSON integer `2`). `None` leaves Straydog's default (`auto`).
    #[serde(default, deserialize_with = "deserialize_opt_string_or_u32", skip_serializing_if = "Option::is_none")]
    pub parallel: Option<String>,
    /// Keep the conversation's state for the next start: when the app stops the engine, the engine keeps the state of the conversation it held last,
    /// sealed for this Windows account (`--keep-conversation`). Off by default. Never on while the conversations are encrypted and the key is not
    /// remembered on this PC ([`keep_conversation_allowed`]).
    pub keep_conversation: bool,
    pub port: u16,
    pub models_folder: Option<PathBuf>,
    /// `straydog.exe`, when it is not beside this app.
    pub straydog: Option<PathBuf>,
    /// The first run's setup has been through.
    pub set_up: bool,
    /// The panel on the right of a conversation.
    pub right_panel: bool,
    /// How wide the sidebar is, as the person dragged its edge to, in the units of a screen of 96 dpi; none: as wide as the window gives it.
    pub sidebar_width: Option<i32>,
    /// What it shows. (Before the Terminal view the choice was `right_files`, true for the files: `Settings::load` reads that key where it is, see `migrate`.)
    pub right_view: RightView,
    pub center_view: CenterView,
    pub web_tools: bool,
    /// Code Mode: the model may run a short program that calls several tools at once (`run_code`) instead of calling them one at a time. Off by default. A conversation that has begun keeps the tools it began with.
    pub code_mode: bool,
    /// What answers are written in: `auto`, `ja` or `en`.
    pub language: String,
    /// What the interface is written in: `system`, `en` or `ja`.
    pub display_language: String,
    /// How the window looks: `system`, `dark` or `light`.
    pub theme: String,
    /// The person has been told that closing the window leaves the app in the tray.
    pub tray_told: bool,
    /// Where a Brave Search API key is, as `KeySource` reads it. Empty: the free indexes, which may refuse a program.
    pub search_key: String,
    /// Where the window was left, and how large, in pixels of the screen: left, top, right, bottom.
    pub window: Option<[i32; 4]>,
    pub maximized: bool,
    /// Sessions kept at the top of the sidebar, by their files.
    pub pinned: Vec<PathBuf>,
    /// How large the conversation's words are, in percent of the standard: one of `TEXT_SIZES`.
    pub text_size: u32,
    /// The skills turned off, by name.
    pub skills_off: Vec<String>,
    /// The skills the person turned on that are off until they do (written for another app's features).
    pub skills_on: Vec<String>,
    /// Ask GitHub, now and then, whether a newer release is out, and fetch its setup in the background when it is (see `updates`). Off: the app neither asks nor fetches on its own. Either way
    /// nothing is installed unless the person presses Restart to update.
    pub check_for_updates: bool,
    /// Whether the bundled local Straydog is checked and staged independently of Dogmind updates.
    pub check_straydog_updates: bool,
    /// When GitHub last answered such a question, in seconds since 1970: it is asked again a day later, at the soonest.
    pub last_update_check: Option<u64>,
    /// The release whose notice the person closed (or followed to its page): they are not told of that one again.
    pub dismissed_update: Option<String>,
}

/// The sizes offered for the conversation's words, in percent, and their names.
pub const TEXT_SIZES: [(u32, &str); 4] = [(90, "Small"), (100, "Standard"), (115, "Large"), (130, "Larger")];

impl Settings {
    /// The saved `--expert-keep` count for `model`, if any.
    pub fn expert_keep_for(&self, model: Option<&str>) -> Option<u32> {
        model.and_then(|name| self.expert_keep.get(name).copied())
    }

    /// Sets or clears `--expert-keep` for `model` alone without disturbing other models' entries.
    pub fn set_expert_keep_for(&mut self, model: &str, keep: Option<u32>) {
        match keep {
            Some(n) => {
                self.expert_keep.insert(model.to_string(), n);
            }
            None => {
                self.expert_keep.remove(model);
            }
        }
    }

    /// The size chosen, or the standard for a value no version offered.
    pub fn text_percent(&self) -> u32 {
        TEXT_SIZES.iter().map(|(percent, _)| *percent).find(|percent| *percent == self.text_size).unwrap_or(100)
    }

    /// Whether a skill is on: what the person chose, turned off or on, and with no choice made, on, unless it is written for another app's features (`foreign`), which are not here.
    pub fn skill_is_on(&self, name: &str, foreign: bool) -> bool {
        let named = |list: &[String]| list.iter().any(|known| known.eq_ignore_ascii_case(name));
        if named(&self.skills_off) {
            return false;
        }
        named(&self.skills_on) || !foreign
    }

    /// The person turns one skill on or off; their choice is kept as made, over the default, and its name as found.
    pub fn set_skill(&mut self, name: &str, on: bool) {
        self.skills_off.retain(|off| !off.eq_ignore_ascii_case(name));
        self.skills_on.retain(|known| !known.eq_ignore_ascii_case(name));
        if on {
            self.skills_on.push(name.to_string());
        } else {
            self.skills_off.push(name.to_string());
        }
    }

    /// The names the agent is told to leave out: what the person turned off, and what is written for another app's features (`foreign`) that they have not turned on.
    pub fn skills_off_for(&self, foreign: &[String]) -> Vec<String> {
        let mut off = self.skills_off.clone();
        for name in foreign {
            if !self.skill_is_on(name, true) && !off.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                off.push(name.clone());
            }
        }
        off
    }
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            providers: vec![
                ProviderConfig { name: "This PC".into(), kind: Kind::Embedded, base_url: String::new(), model: String::new(), api_key: String::new() },
                ProviderConfig { name: "Codex".into(), kind: Kind::Codex, base_url: String::new(), model: String::new(), api_key: String::new() },
                ProviderConfig { name: "Claude".into(), kind: Kind::Anthropic, base_url: String::new(), model: String::new(), api_key: "env:ANTHROPIC_API_KEY".into() },
            ],
            active: "This PC".into(),
            workspace: None,
            workspaces: Vec::new(),
            mode: "default".into(),
            effort: None,
            safe_commands: false,
            show_thinking: false,
            compact_tools: true,
            vram: None,
            gpu: None,
            vram_per_gpu: None,
            split_mode: None,
            no_prefix_cache: false,
            context: None,
            speed_first: false,
            qwen4_ja_lora: false,
            expert_keep: BTreeMap::new(),
            parallel: None,
            keep_conversation: false,
            port: 18480,
            models_folder: None,
            straydog: None,
            set_up: false,
            right_panel: true,
            sidebar_width: None,
            right_view: RightView::Overview,
            center_view: CenterView::Conversation,
            web_tools: true,
            code_mode: false,
            language: "auto".into(),
            display_language: "system".into(),
            theme: "system".into(),
            tray_told: false,
            search_key: String::new(),
            window: None,
            maximized: false,
            pinned: Vec::new(),
            text_size: 100,
            skills_off: Vec::new(),
            skills_on: Vec::new(),
            check_for_updates: true,
            check_straydog_updates: true,
            last_update_check: None,
            dismissed_update: None,
        }
    }
}

/// A file written by a version that kept the panel's choice as `right_files` (true: the files) says it as `right_view` now, unless it says that already; the old key goes.
fn migrate(mut file: serde_json::Value) -> serde_json::Value {
    if let Some(map) = file.as_object_mut() {
        if let Some(old) = map.remove("right_files") {
            if !map.contains_key("right_view") {
                map.insert("right_view".into(), if old == serde_json::Value::Bool(true) { "files" } else { "overview" }.into());
            }
        }
        if let Some(view @ ("terminal" | "timeline")) = map.get("right_view").and_then(serde_json::Value::as_str) {
            let view = serde_json::Value::from(view);
            map.entry("center_view").or_insert(view);
            map.insert("right_view".into(), "overview".into());
        }
    }
    file
}

/// A file of the person's, whole or not at all: it changes by a rename, of one already on the disk. Written over in place, or renamed unflushed, a
/// power cut leaves the name on zeros.
pub fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let written = std::fs::File::create(&part).and_then(|mut file| {
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()
    });
    written.and_then(|()| std::fs::rename(&part, path)).map_err(|error| format!("{}: {error}", path.display()))
}

impl Settings {
    /// What a new install begins with: files change and safe commands run without asking. Not `Default`, which fills in what a file does not say:
    /// whoever has settings keeps what they had.
    pub fn fresh() -> Settings {
        Settings { mode: "accept_edits".into(), safe_commands: true, ..Settings::default() }
    }

    /// No file is a new install. A file that cannot be read gives the defaults, and the broken one is kept beside them.
    pub fn load(path: &Path) -> Settings {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Settings::fresh(),
            // (not text, or not to be had: kept as a broken one is, or the next save would be all that is left of it)
            Err(_) => {
                let _ = std::fs::rename(path, path.with_extension("json.broken"));
                return Settings::default();
            }
        };
        match serde_json::from_str::<serde_json::Value>(&text).map(migrate).and_then(serde_json::from_value) {
            Ok(settings) => settings,
            Err(_) => {
                let _ = std::fs::rename(path, path.with_extension("json.broken"));
                Settings::default()
            }
        }
    }

    /// Whole or not at all: the file changes by a rename, of one already on the disk. Unflushed, a crash leaves the new name on nothing but zeros.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&self.without_keys()).map_err(|error| error.to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        write_whole(path, text.as_bytes())
    }

    /// As the file may hold it: whatever else goes wrong, what looks like a key is not written.
    fn without_keys(&self) -> Settings {
        let mut clean = self.clone();
        for provider in &mut clean.providers {
            if holds_a_key_itself(&provider.api_key) {
                provider.api_key.clear();
            }
            // (the last guard, if one is ever in memory: what is in the address or the name is not written)
            if address_holds_a_key(&provider.base_url) {
                provider.base_url.clear();
            }
            if holds_a_key_itself(&provider.name) {
                provider.name.clear();
            }
        }
        if holds_a_key_itself(&clean.active) {
            clean.active.clear();
        }
        if holds_a_key_itself(&clean.search_key) {
            clean.search_key.clear();
        }
        clean
    }

    /// A key an older version let into the file goes to the store, and the file says where it is now. What could not be kept is in the answer: the file is not to hold a key itself, so
    /// that is saved as well (the next save would drop it from the file in any case, and without a word), and the person is told.
    pub fn move_keys_to(&mut self, store: &dyn KeyStore) -> KeysMoved {
        let mut done = KeysMoved::default();
        for at in 0..self.providers.len() {
            if holds_a_key_itself(&self.providers[at].api_key) {
                let settings: Vec<&str> = self.providers.iter().map(|provider| provider.api_key.as_str()).chain([self.search_key.as_str()]).collect();
                let target = new_key_target(&self.providers[at].name, &settings);
                match store.write(&target, self.providers[at].api_key.trim()) {
                    Ok(()) => {
                        self.providers[at].api_key = format!("{CREDENTIAL}{target}");
                        done.moved = true;
                    }
                    Err(error) => done.not_kept.push((self.providers[at].name.clone(), error)),
                }
            }
        }
        if holds_a_key_itself(&self.search_key) {
            match store.write(SEARCH_KEY_TARGET, self.search_key.trim()) {
                Ok(()) => {
                    self.search_key = format!("{CREDENTIAL}{SEARCH_KEY_TARGET}");
                    done.moved = true;
                }
                Err(error) => done.not_kept.push((t("the web search").to_string(), error)),
            }
        }
        done
    }

    /// Whether the window is to be light now.
    pub fn is_light(&self) -> bool {
        match self.theme.as_str() {
            "light" => true,
            "dark" => false,
            _ => crate::paint::theme::system_is_light(),
        }
    }

    /// Remembers a folder as the latest one. What falls off the end of the list, which keeps 30, for what commands were given there to be taken back.
    pub fn use_workspace(&mut self, folder: PathBuf) -> Vec<PathBuf> {
        let same = |known: &PathBuf| known.to_string_lossy().to_lowercase() == folder.to_string_lossy().to_lowercase();
        self.workspaces.retain(|known| !same(known));
        self.workspaces.insert(0, folder.clone());
        let fallen = self.workspaces.split_off(self.workspaces.len().min(WORKSPACES_KEPT));
        self.workspace = Some(folder);
        fallen
    }

    /// Makes the provider of this kind the active one, with these details, adding it if there is none.
    pub fn use_provider(&mut self, kind: Kind, base_url: &str, model: &str, api_key: &str) {
        let name = match self.providers.iter().find(|provider| provider.kind == kind) {
            Some(provider) => provider.name.clone(),
            None => {
                let name = match kind {
                    Kind::Embedded => "This PC",
                    Kind::Server => "Server",
                    Kind::Codex => "Codex",
                    Kind::Anthropic => "Claude",
                };
                self.providers.push(ProviderConfig { name: name.into(), kind, base_url: String::new(), model: String::new(), api_key: String::new() });
                name.to_string()
            }
        };
        if let Some(provider) = self.providers.iter_mut().find(|provider| provider.name == name) {
            provider.base_url = base_url.to_string();
            provider.model = model.to_string();
            provider.api_key = api_key.to_string();
        }
        self.active = name;
    }

    pub fn active_provider(&self) -> Option<&ProviderConfig> {
        self.providers.iter().find(|provider| provider.name == self.active).or_else(|| self.providers.first())
    }
}

/// What came of moving the keys an older version left in the file.
#[derive(Debug, Default, PartialEq)]
pub struct KeysMoved {
    /// Something went to the store: the file says where it is, and is to be saved.
    pub moved: bool,
    /// Whose key the store refused, and why. The key is not in the file any more once it is saved, and is in memory only until the app ends.
    pub not_kept: Vec<(String, String)>,
}

impl KeysMoved {
    /// Whether the settings are to be saved: a key that went to the store is a change, and a key that did not is not left in the file.
    pub fn to_save(&self) -> bool {
        self.moved || !self.not_kept.is_empty()
    }

    /// What to tell the person, once: which key could not be kept, why, and that it is to be pasted again.
    pub fn words(&self) -> Vec<String> {
        self.not_kept.iter().map(|(owner, error)| tf("The API key of {0} could not be kept in Windows Credential Manager ({1}), and it is no longer in the settings file. Paste it again in Settings, under its connection.", &[&owner, &error])).collect()
    }
}

/// Under what Credential Manager keeps the search service's key.
pub const SEARCH_KEY_TARGET: &str = "web-search";

/// The app's folder: settings, sessions, the engine's settings and its log.
pub fn data_folder() -> PathBuf {
    data_folder_from(std::env::var_os("DOGMIND_DATA").map(PathBuf::from), std::env::var_os("LOCALAPPDATA").map(PathBuf::from), std::env::temp_dir())
}

/// (`named`: for running the app beside another copy, with the sandbox's own profile left where the system keeps it, which moving LOCALAPPDATA would not. Only a folder of its own: this is
/// what Remove empties. A variable with nothing in it, or that says nothing of where, would otherwise put all this wherever the app was started.)
fn data_folder_from(named: Option<PathBuf>, local: Option<PathBuf>, temp: PathBuf) -> PathBuf {
    if let Some(named) = named.filter(|folder| folder.is_absolute() && folder.parent().is_some()) {
        return named;
    }
    local.filter(|folder| folder.is_absolute()).unwrap_or(temp).join("DogmindApp")
}

/// A folder the person has just chosen as the workspace (in the folder dialog, or given at the start): where it really is when it is a link or a
/// junction itself. The moment it is chosen is the person's word on where it leads; a folder remembered that has become a link since may be a
/// command's doing, and is opened as it is, and refused for commands (`sandbox::MOVED`).
pub fn as_chosen(folder: PathBuf) -> PathBuf {
    let link = std::fs::symlink_metadata(&folder).is_ok_and(|found| {
        use std::os::windows::fs::MetadataExt;
        found.file_type().is_symlink() || found.file_attributes() & 0x400 != 0
    });
    if !link {
        return folder;
    }
    match std::fs::canonicalize(&folder) {
        Ok(real) => {
            let text = real.to_string_lossy().into_owned();
            PathBuf::from(match text.strip_prefix("\\\\?\\UNC\\") {
                Some(share) => format!("\\\\{share}"),
                None => text.strip_prefix("\\\\?\\").unwrap_or(&text).to_string(),
            })
        }
        Err(_) => folder,
    }
}

/// The workspace a start opens: the folder given, if it is one, and otherwise the one remembered. The folder given is the person's choice, and opens
/// where it leads ([`as_chosen`]), unless the app gave it to itself as it started again (`remembered`: it is the workspace the older copy had open,
/// which a command may have made a link since), when it opens as it is, as the one remembered does.
pub fn starting_folder(given: Option<PathBuf>, remembered: bool, saved: Option<PathBuf>) -> Option<PathBuf> {
    given.map(|folder| if remembered { folder } else { as_chosen(folder) }).filter(|path| path.is_dir()).or_else(|| saved.filter(|path| path.is_dir()))
}

/// Whether `path` is `folder` or lies under it, as the same folder may be spelled in another case by the system and by a dialog.
pub fn same_or_inside(path: &Path, folder: &Path) -> bool {
    let key = |path: &Path| path.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (path, folder) = (key(path), key(folder));
    path == folder || path.starts_with(&format!("{folder}\\"))
}

/// The folders this app makes in its data folder, by name.
const MADE_FOLDERS: [&str; 11] = ["sessions", "memory", "tasks", "preview", "crashes", "attachments", "models", "updates", "engine-updates", "for-sandbox", "browser"];
/// The beginnings of the names of the files it makes there: each as it is, written beside itself first (`.part`, `.partial`), or
/// moved aside when it could not be read (`.broken`, `.unreadable-TIME.json`), or the engine's copies of its own (`engine.toml.old`).
const MADE_FILES: [&str; 15] = ["settings.json", "engine.toml", "engine.log", "engine-error.txt", "instructions.md", "permissions.json", "permissions.partial", "permissions.unreadable-", "workspace-grants.json", "read-folders.json", "mcp.json", "mcp.partial", "report.txt", "conversation-key.json", "workspace-sids.txt"];

/// Whether the app makes this, at the top of its data folder: a name of its own, a folder as a folder and a file as a file.
fn made_here(path: &Path) -> bool {
    let name = path.file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default();
    match std::fs::symlink_metadata(path) {
        Ok(what) if what.is_dir() => MADE_FOLDERS.contains(&name.as_str()),
        Ok(what) if what.is_file() => MADE_FILES.iter().any(|made| name.starts_with(made)),
        _ => false,
    }
}

/// What Remove takes out of the data folder, and only if it is what it should be: that folder can be named by a variable. It says
/// what it is by having this app's settings in it, and it does not hold the person's home. Even then only what this app makes there
/// goes, by its name: a file or a folder of another's stays, and is said (`what_remove_leaves`). `keep`: the model's folder, with
/// whatever holds it, or what lies in it.
pub fn what_remove_takes(data: &Path, keep: Option<&Path>, home: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    // (never started, so nothing to take)
    if !data.exists() {
        return Ok(Vec::new());
    }
    // (another program's settings.json is no sign: this app's always has its connections in it)
    let ours = std::fs::read_to_string(data.join("settings.json")).ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()).is_some_and(|settings| settings.get("providers").is_some_and(serde_json::Value::is_array));
    if data.parent().is_none() || home.is_some_and(|home| same_or_inside(home, data)) || !ours {
        return Err(tf("{0} does not look like this app's folder, so nothing in it was removed.", &[&data.display()]));
    }
    let kept = |path: &Path| keep.is_some_and(|keep| same_or_inside(keep, path) || same_or_inside(path, keep));
    Ok(std::fs::read_dir(data).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| made_here(path) && !kept(path)).collect())
}

/// What is in the data folder that this app did not make, and Remove leaves where it is: for the person to be told.
pub fn what_remove_leaves(data: &Path, keep: Option<&Path>) -> Vec<PathBuf> {
    let kept = |path: &Path| keep.is_some_and(|keep| same_or_inside(keep, path) || same_or_inside(path, keep));
    std::fs::read_dir(data).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| !made_here(path) && !kept(path)).collect()
}

#[cfg(test)]
mod tests {
    /// Settings a version with the explore tool wrote, with the connection its helper read with, are read as they are: that one choice is left out, and the
    /// next save does not write it.
    #[test]
    fn the_explore_helpers_connection_of_older_settings_is_left_out() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"active": "A server", "helper": "Another server", "keep_conversation": true}"#).unwrap();
        let read = Settings::load(&path);
        assert_eq!((read.active.as_str(), read.keep_conversation), ("A server", true));
        assert!(!path.with_extension("json.broken").exists(), "not taken as a broken file");
        read.save(&path).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.get("helper").is_none() && saved["active"] == "A server", "{saved}");
    }

    /// A folder chosen that is a junction opens as the folder it leads to; one that is not, as it is.
    #[test]
    fn a_folder_chosen_that_is_a_junction_opens_as_where_it_leads() {
        let dir = crate::in_container::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::create_dir_all(&real).unwrap();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&real).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stdout));
        let real_spelled = super::as_chosen(link.clone());
        assert!(super::same_or_inside(&real_spelled, &std::fs::canonicalize(&real).map(|path| std::path::PathBuf::from(path.to_string_lossy().trim_start_matches("\\\\?\\"))).unwrap()), "{}", real_spelled.display());
        assert!(!real_spelled.to_string_lossy().starts_with("\\\\?\\"));
        assert_eq!(super::as_chosen(real.clone()), real, "a folder as it is");
        // At a start: given by the person, where it leads; given by the app to itself as it starts again, or remembered, as it is (the sandbox refuses it).
        assert_eq!(super::starting_folder(Some(link.clone()), false, None), Some(real_spelled.clone()));
        assert_eq!(super::starting_folder(Some(link.clone()), true, None), Some(link.clone()));
        assert_eq!(super::starting_folder(None, false, Some(link.clone())), Some(link.clone()));
        assert_eq!(super::starting_folder(Some(dir.path().join("gone")), false, Some(real.clone())), Some(real.clone()), "no folder given: the one remembered");
    }

    /// A file of the person's is written whole, over what was there, and leaves no partial one beside it.
    #[test]
    fn a_file_written_whole_replaces_the_one_there_and_leaves_nothing_beside_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let file = dir.path().join("instructions.md");
        std::fs::write(&file, "old words that were longer").unwrap();
        super::write_whole(&file, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "no .part left");
        super::write_whole(&dir.path().join("made").join("here.md"), b"x").unwrap();
    }

    /// The conversation's state is kept only where it is no more readable than the conversations: with no encryption, or with the key remembered on this PC,
    /// which Windows opens for the account as it opens the state. Encrypted and not remembered, the option is off whatever was chosen, and choosing it is
    /// refused; when the combination goes, the choice is not given back.
    #[test]
    fn the_conversations_state_is_kept_only_where_the_encryption_allows_it() {
        use super::{keep_conversation_after, keep_conversation_allowed, Settings};
        assert!(!Settings::default().keep_conversation, "off by default");
        for (encrypted, remembered, allowed) in [(false, false, true), (false, true, true), (true, true, true), (true, false, false)] {
            assert_eq!(keep_conversation_allowed(encrypted, remembered), allowed, "encrypted {encrypted}, remembered {remembered}");
            assert_eq!(keep_conversation_after(true, encrypted, remembered), allowed);
            assert!(!keep_conversation_after(false, encrypted, remembered), "not chosen, not kept");
        }
        // the choice is a key of the settings file, off when the file does not have it
        let mut settings = Settings::default();
        settings.keep_conversation = true;
        let text = serde_json::to_string(&settings).unwrap();
        assert!(serde_json::from_str::<Settings>(&text).unwrap().keep_conversation);
        assert!(!serde_json::from_str::<Settings>("{}").unwrap().keep_conversation);
    }

    use super::*;

    #[test]
    fn skills_written_for_another_app_are_off_until_the_person_turns_them_on_and_their_choice_wins() {
        let mut settings = Settings::default();
        // (no choice made: a general skill is on, and one for another app's features is off)
        assert!(settings.skill_is_on("pdf", false) && !settings.skill_is_on("chrome-browser", true));
        assert_eq!(settings.skills_off_for(&["chrome-browser".to_string(), "morning".to_string()]), ["chrome-browser", "morning"]);
        // (turned on by the person, and it stays on, whatever the default and whatever a later start finds)
        settings.set_skill("Chrome-Browser", true);
        assert!(settings.skill_is_on("chrome-browser", true));
        assert_eq!(settings.skills_off_for(&["chrome-browser".to_string(), "morning".to_string()]), ["morning"]);
        // (the same file, read again: the choice is in it)
        let again: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(again.skill_is_on("chrome-browser", true));
        // (turned off again, it is the person's choice off, and a general one they turn off is off too)
        settings.set_skill("chrome-browser", false);
        settings.set_skill("pdf", false);
        assert!(!settings.skill_is_on("chrome-browser", true) && !settings.skill_is_on("pdf", false));
        assert_eq!(settings.skills_off_for(&[]), ["chrome-browser", "pdf"]);
        assert!(settings.skills_on.is_empty());
        // (and a settings file from before has no list of what was turned on)
        let older: Settings = serde_json::from_str(r#"{"skills_off": ["pdf"]}"#).unwrap();
        assert!(!older.skill_is_on("pdf", false) && older.skills_on.is_empty());
    }

    #[test]
    fn code_mode_is_off_until_it_is_turned_on_and_a_file_that_does_not_say_has_it_off() {
        assert!(!Settings::default().code_mode);
        let older: Settings = serde_json::from_str(r#"{"active": "This PC", "web_tools": false}"#).unwrap();
        assert!(!older.code_mode);
        let on: Settings = serde_json::from_str(r#"{"code_mode": true}"#).unwrap();
        assert!(on.code_mode);
        assert!(serde_json::from_str::<Settings>(&serde_json::to_string(&on).unwrap()).unwrap().code_mode);
    }

    #[test]
    fn text_size_and_skills_off_come_from_an_older_file_as_standard_and_none() {
        let mut older: Settings = serde_json::from_str(r#"{"active": "This PC", "theme": "dark"}"#).unwrap();
        assert_eq!((older.text_percent(), older.skills_off.len()), (100, 0));
        older.text_size = 97;
        assert_eq!(older.text_percent(), 100, "a size no version offered");
        older.set_skill("PDF", false);
        assert!(!older.skill_is_on("pdf", false) && older.skill_is_on("xlsx", false));
        older.set_skill("pdf", true);
        assert!(older.skill_is_on("PDF", false) && older.skills_off.is_empty());
    }

    #[test]
    fn the_update_check_comes_from_an_older_file_as_on_and_never_made_and_is_kept() {
        let older: Settings = serde_json::from_str(r#"{"active": "This PC", "theme": "dark"}"#).unwrap();
        assert_eq!((older.check_for_updates, older.last_update_check, older.dismissed_update.clone()), (true, None, None));
        let folder = crate::in_container::tempdir().unwrap();
        let file = folder.path().join("settings.json");
        let mut settings = older;
        settings.check_for_updates = false;
        settings.last_update_check = Some(1_793_000_000);
        settings.dismissed_update = Some("0.2.0".into());
        settings.save(&file).unwrap();
        let kept = Settings::load(&file);
        assert_eq!((kept.check_for_updates, kept.last_update_check, kept.dismissed_update.as_deref()), (false, Some(1_793_000_000), Some("0.2.0")));
        // a new install asks, too: it is a setting the person can turn off, and it starts on
        assert!(Settings::fresh().check_for_updates);
    }

    #[test]
    fn the_data_folder_is_a_folder_of_its_own_wherever_it_is_named() {
        let temp = PathBuf::from("C:\\Temp");
        let local = Some(PathBuf::from("C:\\Users\\me\\AppData\\Local"));
        let at = |named: Option<&str>, local: Option<PathBuf>| data_folder_from(named.map(PathBuf::from), local, temp.clone());
        assert_eq!(at(None, local.clone()), PathBuf::from("C:\\Users\\me\\AppData\\Local\\DogmindApp"));
        assert_eq!(at(Some("D:\\other copy"), local.clone()), PathBuf::from("D:\\other copy"));
        for not_one in ["C:\\", "D:\\", "relative", "", "\\rooted"] {
            assert_eq!(at(Some(not_one), local.clone()), PathBuf::from("C:\\Users\\me\\AppData\\Local\\DogmindApp"), "{not_one}");
        }
        for empty in ["", "relative"] {
            assert_eq!(at(None, Some(PathBuf::from(empty))), PathBuf::from("C:\\Temp\\DogmindApp"), "{empty:?}");
        }
    }

    #[test]
    fn remove_takes_from_this_apps_folder_alone_and_leaves_the_model_however_its_path_is_spelled() {
        if crate::in_container::cannot_run(crate::in_container::SYSTEM) {
            return;
        }
        let dir = crate::in_container::tempdir().unwrap();
        // A folder a variable might name, with a person's files in it and no settings.
        let other = dir.path().join("Documents");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("thesis.docx"), "years").unwrap();
        assert!(what_remove_takes(&other, None, None).unwrap_err().contains("does not look like"));
        // Another program's settings are no sign of this app's folder.
        std::fs::write(other.join("settings.json"), "{\"theme\": \"dark\"}").unwrap();
        assert!(what_remove_takes(&other, None, None).unwrap_err().contains("does not look like"));
        // One that holds the home, whatever is in it.
        let home = dir.path().join("Documents").join("me");
        std::fs::write(other.join("settings.json"), "{\"providers\": []}").unwrap();
        assert!(what_remove_takes(&other, None, Some(&home)).is_err());
        assert!(what_remove_takes(Path::new("C:\\"), None, None).is_err());
        // Its own.
        let data = dir.path().join("DogmindApp");
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        std::fs::create_dir_all(data.join("models").join("q")).unwrap();
        std::fs::write(data.join("settings.json"), "{\"providers\": []}").unwrap();
        let sorted = |mut paths: Vec<PathBuf>| {
            paths.sort();
            paths
        };
        assert_eq!(sorted(what_remove_takes(&data, None, None).unwrap()), [data.join("models"), data.join("sessions"), data.join("settings.json")]);
        let shouting = PathBuf::from(data.join("MODELS").join("q").to_string_lossy().to_uppercase());
        assert_eq!(sorted(what_remove_takes(&data, Some(&shouting), None).unwrap()), [data.join("sessions"), data.join("settings.json")], "as a dialog may spell it");
        assert_eq!(what_remove_takes(&data, Some(&data), None).unwrap(), Vec::<PathBuf>::new(), "the model is loose in the folder: nothing can be told from it");
        assert!(same_or_inside(&shouting, &data) && !same_or_inside(&dir.path().join("DogmindApp2"), &data));
    }

    /// Even in its own folder, Remove takes only what this app makes there, by name: what another put there stays, and is said.
    #[test]
    fn remove_takes_what_this_app_makes_and_leaves_what_another_put_there() {
        let dir = crate::in_container::tempdir().unwrap();
        let data = dir.path().join("DogmindApp");
        for folder in ["sessions", "memory", "tasks", "preview", "crashes", "attachments", "updates", "my photos", "settings.json.d"] {
            std::fs::create_dir_all(data.join(folder)).unwrap();
        }
        let made = ["settings.json", "settings.json.broken", "settings.json.part", "engine.toml", "engine.toml.old", "engine.toml.before-drafter", "engine.log", "permissions.json", "permissions.partial", "permissions.unreadable-20261104-093000.json", "workspace-grants.json", "read-folders.json", "mcp.json", "report.txt"];
        let theirs = ["notes.txt", "settings.ini", "permissions.txt", "Sessions.lnk"];
        std::fs::write(data.join("settings.json"), "{\"providers\": [], \"active\": \"\"}").unwrap();
        for file in made.iter().skip(1).chain(&theirs) {
            std::fs::write(data.join(file), "x").unwrap();
        }
        let names = |paths: Vec<PathBuf>| {
            let mut names: Vec<String> = paths.iter().map(|path| path.file_name().unwrap().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };
        let mut expected: Vec<String> = made.iter().chain(&["sessions", "memory", "tasks", "preview", "crashes", "attachments", "updates"]).map(|name| name.to_string()).collect();
        expected.sort();
        assert_eq!(names(what_remove_takes(&data, None, None).unwrap()), expected);
        assert_eq!(names(what_remove_leaves(&data, None)), ["Sessions.lnk", "my photos", "notes.txt", "permissions.txt", "settings.ini", "settings.json.d"], "a file of a folder's name is not the folder, nor a folder of a file's");
    }

    #[test]
    fn settings_come_back_as_saved() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("sub/settings.json");
        assert_eq!(Settings::load(&path), Settings::fresh());
        let mut settings = Settings::default();
        settings.providers.push(ProviderConfig { name: "server".into(), kind: Kind::Server, base_url: "http://192.168.1.20:8080/v1".into(), model: String::new(), api_key: "env:KEY".into() });
        settings.active = "server".into();
        settings.vram = Some(5.0);
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path), settings);
        assert_eq!(Settings::load(&path).active_provider().unwrap().kind, Kind::Server);
    }

    #[test]
    fn setup_makes_a_provider_of_its_kind_active() {
        let mut settings = Settings::default();
        settings.use_provider(Kind::Server, "http://h:1/v1", "m", "env:K");
        let active = settings.active_provider().unwrap();
        assert_eq!((active.name.as_str(), active.base_url.as_str(), active.model.as_str(), active.api_key.as_str()), ("Server", "http://h:1/v1", "m", "env:K"));
        settings.use_provider(Kind::Codex, "", "", "");
        assert_eq!(settings.active_provider().unwrap().kind, Kind::Codex);
        assert_eq!(settings.providers.iter().filter(|provider| provider.kind == Kind::Codex).count(), 1);
    }

    #[test]
    fn the_latest_folder_comes_first_once() {
        let mut settings = Settings::default();
        settings.use_workspace(PathBuf::from("C:\\a"));
        settings.use_workspace(PathBuf::from("C:\\b"));
        settings.use_workspace(PathBuf::from("c:\\A"));
        assert_eq!(settings.workspaces, [PathBuf::from("c:\\A"), PathBuf::from("C:\\b")]);
        assert_eq!(settings.workspace, Some(PathBuf::from("c:\\A")));
    }

    /// What falls off the end of the list is said, for what commands were given there to be taken back; nothing else does.
    #[test]
    fn the_folder_that_falls_off_the_list_is_said() {
        let mut settings = Settings::default();
        for at in 0..WORKSPACES_KEPT {
            assert!(settings.use_workspace(PathBuf::from(format!("C:\\w{at}"))).is_empty());
        }
        assert!(settings.use_workspace(PathBuf::from("C:\\w3")).is_empty(), "one already on it moves up");
        assert_eq!(settings.use_workspace(PathBuf::from("C:\\new")), [PathBuf::from("C:\\w0")]);
        assert_eq!(settings.workspaces.len(), WORKSPACES_KEPT);
    }

    #[test]
    fn a_broken_file_gives_the_defaults_and_is_kept() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        assert!(path.with_extension("json.broken").is_file());
        // Not even text: the same.
        std::fs::remove_file(path.with_extension("json.broken")).unwrap();
        std::fs::write(&path, [0xFFu8, 0xFE, 0x00, b'{']).unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        assert_eq!(std::fs::read(path.with_extension("json.broken")).unwrap(), [0xFFu8, 0xFE, 0x00, b'{'], "kept");
    }

    #[test]
    fn a_setting_missing_from_an_older_file_takes_its_default() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"active": "Codex"}"#).unwrap();
        let settings = Settings::load(&path);
        assert_eq!(settings.active_provider().unwrap().name, "Codex");
        assert_eq!(settings.port, 18480);
    }

    #[test]
    fn only_a_new_install_begins_by_accepting_edits() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let new = Settings::load(&path);
        assert_eq!((new.mode.as_str(), new.safe_commands), ("accept_edits", true), "no file: a new install");
        std::fs::write(&path, r#"{"active": "Codex"}"#).unwrap();
        let older = Settings::load(&path);
        assert_eq!((older.mode.as_str(), older.safe_commands), ("default", false), "a file that does not say keeps what it had");
        std::fs::write(&path, r#"{"mode": "plan", "safe_commands": false}"#).unwrap();
        let saved = Settings::load(&path);
        assert_eq!((saved.mode.as_str(), saved.safe_commands), ("plan", false), "what was chosen stays");
        std::fs::write(&path, "{ not json").unwrap();
        let broken = Settings::load(&path);
        assert_eq!((broken.mode.as_str(), broken.safe_commands), ("default", false), "a broken file is not a new install");
    }

    #[test]
    fn a_key_comes_from_where_the_provider_says() {
        let dir = crate::in_container::tempdir().unwrap();
        let file = dir.path().join("key");
        std::fs::write(&file, "secret\n").unwrap();
        let mut provider = ProviderConfig { name: "p".into(), kind: Kind::Server, base_url: String::new(), model: String::new(), api_key: String::new() };
        assert_eq!(provider.key().unwrap(), None);
        provider.api_key = file.display().to_string();
        assert_eq!(provider.key().unwrap().as_deref(), Some("secret"));
        provider.api_key = "env:DOGMIND_APP_NO_SUCH_VARIABLE".into();
        assert!(provider.key().is_err());
    }

    #[test]
    fn what_looks_like_a_key_is_told_from_where_a_key_is() {
        for key in ["sk-abc123", "  sk-proj-0123456789abcdefghij ", "ghp_abcdef", "AIzaSyA0123456789", "abcdefghijklmnopqrstuvwxyz012345"] {
            assert!(holds_a_key_itself(key), "{key}");
        }
        for place in ["", "env:OPENAI_API_KEY", "credential:Claude", "C:\\keys\\openai.txt", "keys/openai.txt", "openai.key", "key", "a-long-file-name-of-a-key-for-this.txt"] {
            assert!(!holds_a_key_itself(place), "{place}");
        }
    }

    /// A store that refuses, as Credential Manager does when it is locked or full.
    struct Refusing;

    impl KeyStore for Refusing {
        fn read(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write(&self, _: &str, _: &str) -> Result<(), String> {
            Err("access denied".into())
        }
        fn remove(&self, _: &str) -> Result<(), String> {
            Err("access denied".into())
        }
        fn remove_all(&self) -> Result<(), String> {
            Err("access denied".into())
        }
    }

    /// A key that could not be taken away is said, in the same words wherever one is removed; one that was, or that is no store's, says nothing.
    #[test]
    fn a_key_that_could_not_be_removed_is_said_and_one_that_was_is_not() {
        let said = remove_key(&Refusing, "credential:Claude").unwrap();
        assert!(said.contains("still kept there") && said.contains("access denied"), "{said}");
        assert_eq!(said, key_not_removed("access denied"), "the words are one function's");
        assert_eq!(remove_key(&Refusing, "env:ANTHROPIC_API_KEY"), None, "a variable is not in the store");
        assert_eq!(remove_key(&Refusing, ""), None);
        assert_eq!(remove_key(&Refusing, "C:\\keys\\a.txt"), None);
        let store = keys::MemoryKeys::default();
        store.write("Claude", "made-up").unwrap();
        assert_eq!(remove_key(&store, "credential:Claude"), None);
        assert_eq!(store.read("Claude").unwrap(), None, "and it is gone");
        assert_eq!(remove_key(&store, "credential:Claude"), None, "a key that is not there has been removed already");
    }

    /// An older version's key that the store refuses is said once, is not written to the file, and the keys that do go are moved as before.
    #[test]
    fn a_key_the_store_refuses_is_said_and_never_written_back_to_the_file() {
        const KEY: &str = "sk-very-secret-0123456789";
        const OTHER: &str = "sk-another-0123456789abcdef";
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.providers.push(server("Server", "http://host/v1"));
        settings.providers.last_mut().unwrap().api_key = KEY.into();
        settings.search_key = OTHER.into();
        let done = settings.move_keys_to(&Refusing);
        assert!(!done.moved && done.to_save());
        assert_eq!(done.not_kept.iter().map(|(owner, _)| owner.as_str()).collect::<Vec<_>>(), ["Server", "the web search"], "{done:?}");
        let words = done.words();
        assert_eq!(words.len(), 2);
        assert!(words[0].contains("Server") && words[0].contains("access denied") && words[0].contains("Paste it again"), "{words:?}");
        assert!(words.iter().all(|said| !said.contains(KEY) && !said.contains(OTHER)), "the key is not in what is said");
        settings.save(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains(KEY) && !written.contains(OTHER), "{written}");
        // (and one the store takes goes, with the others still said)
        let mut settings = Settings::default();
        settings.providers.push(server("Server", "http://host/v1"));
        settings.providers.last_mut().unwrap().api_key = KEY.into();
        let store = keys::MemoryKeys::default();
        let done = settings.move_keys_to(&store);
        assert!(done.moved && done.not_kept.is_empty() && done.words().is_empty());
        assert!(settings.providers.last().unwrap().api_key.starts_with(CREDENTIAL));
        assert_eq!(store.read(&settings.providers.last().unwrap().api_key[CREDENTIAL.len()..]).unwrap().as_deref(), Some(KEY), "it is in the store, where the file now says");
    }

    fn server(name: &str, address: &str) -> ProviderConfig {
        ProviderConfig { name: name.into(), kind: Kind::Server, base_url: address.into(), model: String::new(), api_key: String::new() }
    }

    /// A key put in the address (as user information, or in a parameter named for one, or whose value is one) is refused, and an ordinary address, with an ordinary query too, is not.
    #[test]
    fn an_address_that_holds_a_key_is_refused() {
        for address in [
            "https://user:sk-0123456789abcdefghij@host.example/v1", "https://someone@host.example/v1", "http://:secret@host/v1",
            "https://host.example/v1?key=AIzaSyA0123456789", "https://host.example/v1?api_key=abc", "https://host.example/v1?apikey=abc", "https://host.example/v1?API-KEY=abc",
            "https://host.example/v1?v=2&token=abc", "https://host.example/v1?access_token=abc#x", "https://host.example/v1?auth=abc", "https://host.example/v1?x=sk-0123456789abcdefghij",
            "https://host.example/v1?a=1&b=abcdefghijklmnopqrstuvwxyz0123456",
        ] {
            let problem = server("Server", address).problem();
            assert!(problem.is_some_and(|words| words.contains("API key field")), "{address}");
            assert!(address_holds_a_key(address), "{address}");
        }
        for address in ["http://192.168.1.20:8080/v1", "https://host.example/v1?v=2", "https://host.example/v1?api-version=2024-02-01", "https://host.example:8443/v1/", "https://host.example/v1?key=", "http://localhost:8080/v1#key=none"] {
            assert!(server("Server", address).problem().is_none(), "{address}");
            assert!(!address_holds_a_key(address), "{address}");
        }
        // (and Claude's own address, or none, as before)
        let claude = ProviderConfig { name: "Claude".into(), kind: Kind::Anthropic, base_url: String::new(), model: String::new(), api_key: "env:ANTHROPIC_API_KEY".into() };
        assert!(claude.problem().is_none());
        assert!(ProviderConfig { base_url: "https://api.anthropic.com/v1?key=abc".into(), ..claude }.problem().is_some());
    }

    /// A key pasted where the connection's name goes is refused, as it is where a variable's name goes.
    #[test]
    fn a_name_that_holds_a_key_is_refused() {
        for name in ["sk-0123456789abcdefghij", "AIzaSyA0123456789", "abcdefghijklmnopqrstuvwxyz012345"] {
            let problem = server(name, "http://host/v1").problem();
            assert!(problem.is_some_and(|words| words.contains("API key field") && !words.contains(name)), "{name}");
        }
        for name in ["Server", "This PC", "Claude (work)", "サーバー 1"] {
            assert!(server(name, "http://host/v1").problem().is_none(), "{name}");
        }
    }

    /// The last guard: if an address or a name with a key in it is ever in memory, the file does not get it.
    #[test]
    fn a_key_in_an_address_or_a_name_is_not_written_whatever_checked_it() {
        const KEY: &str = "sk-very-secret-0123456789";
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.providers.push(server(KEY, &format!("https://host.example/v1?key={KEY}")));
        settings.providers.push(server("Server", &format!("https://user:{KEY}@host.example/v1")));
        settings.providers.push(server("Ordinary", "https://host.example/v1?v=2"));
        settings.active = KEY.into();
        settings.save(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains(KEY) && !written.contains("sk-"), "{written}");
        assert!(written.contains("https://host.example/v1?v=2") && written.contains("Ordinary") && written.contains("Server"), "what is ordinary stays: {written}");
    }

    #[test]
    fn a_key_is_never_written_to_the_settings() {
        const KEY: &str = "sk-very-secret-0123456789";
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = keys::MemoryKeys::default();
        let target = new_key_target("Claude", &[]);
        store.write(&target, KEY).unwrap();
        let mut settings = Settings::default();
        settings.providers[2].api_key = format!("{CREDENTIAL}{target}");
        settings.save(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains(KEY));
        assert!(written.contains("credential:Claude"));
        assert_eq!(KeySource::of(&Settings::load(&path).providers[2].api_key).read("Claude", &store).unwrap().as_deref(), Some(KEY), "and it comes back from the store");
        // Whatever put one there, the file does not take it.
        settings.providers[0].api_key = KEY.into();
        settings.search_key = KEY.into();
        settings.save(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains(KEY));
        // Nor does what is shown of a setting or of a failure.
        let gone = KeySource::Stored("nothing-here".into()).read("Claude", &store).unwrap_err();
        assert!(!gone.contains(KEY) && !format!("{:?}", KeySource::of(&format!("{CREDENTIAL}{target}"))).contains(KEY), "{gone}");
    }

    #[test]
    fn a_key_an_older_file_holds_moves_to_the_store() {
        const KEY: &str = "sk-from-an-older-file-012345";
        let store = keys::MemoryKeys::default();
        let mut settings = Settings::default();
        settings.providers[2].api_key = KEY.into();
        settings.search_key = "BSAabcdefghijklmnopqrstuvwxyz0123".into();
        assert!(settings.move_keys_to(&store).moved);
        assert_eq!(settings.providers[2].api_key, "credential:Claude");
        assert_eq!(store.read("Claude").unwrap().as_deref(), Some(KEY));
        assert_eq!(settings.search_key, format!("{CREDENTIAL}{SEARCH_KEY_TARGET}"));
        assert!(!settings.move_keys_to(&store).to_save(), "nothing left to move");
    }

    #[test]
    fn what_a_setting_says_about_a_key_is_read_as_before() {
        assert_eq!(KeySource::of(""), KeySource::None);
        assert_eq!(KeySource::of(" env:ANTHROPIC_API_KEY "), KeySource::Variable("ANTHROPIC_API_KEY".into()));
        assert_eq!(KeySource::of("C:\\keys\\a.txt"), KeySource::File("C:\\keys\\a.txt".into()));
        assert_eq!(KeySource::of("credential:x"), KeySource::Stored("x".into()));
    }

    #[test]
    fn a_key_gets_a_name_of_its_own() {
        assert_eq!(new_key_target("Claude", &[]), "Claude");
        assert_eq!(new_key_target("my server", &[]), "my-server");
        assert_eq!(new_key_target("Claude", &["credential:Claude"]), "Claude-2");
        assert_eq!(new_key_target("Claude", &["credential:Claude", "credential:Claude-2", "env:Claude-3"]), "Claude-3");
    }

    #[test]
    fn a_variable_has_a_name_and_a_key_has_not() {
        assert!(is_variable_name("ANTHROPIC_API_KEY") && is_variable_name("_x1"));
        for name in ["", "1A", "a b", "sk-abc", "sk_live_0123456789abcdef0123456789"] {
            assert!(!is_variable_name(name), "{name}");
        }
        let provider = ProviderConfig { name: "p".into(), kind: Kind::Server, base_url: "http://h:1/v1".into(), model: String::new(), api_key: "env:sk-oops".into() };
        assert_eq!(provider.problem().as_deref(), Some(VARIABLE_NAME_ONLY));
    }

    #[test]
    fn a_server_needs_a_url_it_can_reach() {
        let mut provider = ProviderConfig { name: "p".into(), kind: Kind::Server, base_url: "ftp://x/v1".into(), model: String::new(), api_key: String::new() };
        assert!(provider.problem().is_some());
        provider.base_url = "http://192.168.1.20:8080/v1".into();
        assert!(provider.problem().is_none());
        provider.base_url = "https://x/v1".into();
        assert!(provider.problem().is_none(), "an https server is reachable too");
        provider.name = " ".into();
        assert!(provider.problem().is_some());
        let claude = ProviderConfig { name: "c".into(), kind: Kind::Anthropic, base_url: String::new(), model: String::new(), api_key: String::new() };
        assert!(claude.problem().is_some(), "no key");
        assert!(ProviderConfig { api_key: "env:K".into(), ..claude }.problem().is_none());
    }
    fn loaded(text: &str) -> Settings {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, text).unwrap();
        Settings::load(&path)
    }

    /// A file from before the Terminal view says which view was shown as `right_files`; it is read as the view it meant, and not written again.
    #[test]
    fn the_panels_old_choice_is_read_as_the_view_it_meant() {
        assert_eq!(loaded(r#"{"right_files": true}"#).right_view, RightView::Files);
        assert_eq!(loaded(r#"{"right_files": false}"#).right_view, RightView::Overview);
        assert_eq!(loaded("{}").right_view, RightView::Overview);
        // (the new key wins over the old when a file somehow has both)
        assert_eq!(loaded(r#"{"right_files": true, "right_view": "terminal"}"#).center_view, CenterView::Conversation);
        assert_eq!(loaded(r#"{"right_view": "files"}"#).right_view, RightView::Files);
        assert_eq!(loaded(r#"{"right_view": "timeline"}"#).center_view, CenterView::Timeline);
        // (a view that a later version has is the overview here, and the file is not refused for it)
        let later = loaded(r#"{"right_view": "something_later", "right_panel": false}"#);
        assert_eq!((later.right_view, later.right_panel), (RightView::Overview, false));
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"right_files": true}"#).unwrap();
        Settings::load(&path).save(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("\"right_view\": \"files\"") && !written.contains("right_files"), "{written}");
        assert!(!path.with_extension("json.broken").exists(), "nothing was refused");
    }

    /// A file from when the terminal was a view of its own, and its shell was chosen: it opens on the conversation, is not refused, and is written again without the shell.
    #[test]
    fn a_file_from_the_terminal_view_opens_on_the_conversation_and_keeps_no_shell() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"center_view": "terminal", "terminal_shell": "git-bash", "right_panel": false}"#).unwrap();
        let back = Settings::load(&path);
        assert_eq!((back.center_view, back.right_panel), (CenterView::Conversation, false));
        assert!(!path.with_extension("json.broken").exists(), "nothing was refused");
        back.save(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("terminal_shell") && !written.contains("\"terminal\""), "{written}");
    }

    #[test]
    fn long_env_var_names_and_japanese_provider_names_are_accepted() {
        assert!(is_variable_name("DOGMIND_ANTHROPIC_API_KEY"));
        assert!(is_variable_name("AZURE_OPENAI_PRODUCTION_KEY"));
        assert!(!holds_a_key_itself("DOGMIND_ANTHROPIC_API_KEY"));
        assert!(!holds_a_key_itself("自宅サーバーの大型モデル接続用プロファイル名前テストです"));
        let p = ProviderConfig {
            name: "自宅サーバーの大型モデル接続用プロファイル名前テストです".into(),
            kind: Kind::Anthropic,
            base_url: String::new(),
            model: String::new(),
            api_key: "env:DOGMIND_ANTHROPIC_API_KEY".into(),
        };
        assert_eq!(p.problem(), None);
        assert!(MADE_FOLDERS.contains(&"browser"));
        assert!(MADE_FILES.contains(&"engine-error.txt") && MADE_FILES.contains(&"instructions.md"));
    }

    #[test]
    fn expert_keep_and_parallel_round_trip_and_omit_when_unset() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let defaults = Settings::default();
        assert!(defaults.expert_keep.is_empty());
        assert_eq!(defaults.parallel.as_deref(), None);
        defaults.save(&path).unwrap();
        let raw_default = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_default.contains("expert_keep") && !raw_default.contains("\"parallel\""), "{raw_default}");

        let mut custom = Settings { parallel: Some("2".into()), ..Settings::default() };
        custom.set_expert_keep_for("Qwen3.8-Flash-Next", Some(480));
        custom.set_expert_keep_for("DeepSeek-V4.1-Flash-1214", Some(320));
        custom.save(&path).unwrap();
        let mut loaded = Settings::load(&path);
        assert_eq!(loaded.expert_keep_for(Some("Qwen3.8-Flash-Next")), Some(480));
        assert_eq!(loaded.expert_keep_for(Some("DeepSeek-V4.1-Flash-1214")), Some(320));
        assert_eq!(loaded.parallel.as_deref(), Some("2"));
        // Clearing one model does not affect another model's entry.
        loaded.set_expert_keep_for("Qwen3.8-Flash-Next", None);
        assert_eq!(loaded.expert_keep_for(Some("Qwen3.8-Flash-Next")), None);
        assert_eq!(loaded.expert_keep_for(Some("DeepSeek-V4.1-Flash-1214")), Some(320));

        // Numeric JSON `"parallel": 2` and legacy scalar `"expert_keep": 480` do not reset settings.json.
        let tolerant = dir.path().join("tolerant.json");
        std::fs::write(&tolerant, r#"{"active": "Custom", "parallel": 2, "expert_keep": 480}"#).unwrap();
        let read = Settings::load(&tolerant);
        assert_eq!(read.active, "Custom");
        assert_eq!(read.parallel.as_deref(), Some("2"));
        assert!(read.expert_keep.is_empty());
        assert!(!tolerant.with_extension("json.broken").exists());
    }
}

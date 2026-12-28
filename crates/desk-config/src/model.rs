//! Typed configuration models for Desk-Remote applications.

use serde::{Deserialize, Serialize};

/// Default file transfer limit in MB (owner decision: 100 MB).
pub const DEFAULT_MAX_UPLOAD_MB: u32 = 100;

/// Highest limit the settings accept, in MB.
pub const MAX_UPLOAD_MB_CEILING: u32 = 1024;

/// Keeps a transfer limit inside `1..=`[`MAX_UPLOAD_MB_CEILING`]; `0` (unset) means the default.
#[must_use]
pub fn clamp_upload_mb(mb: u32) -> u32 {
    match mb {
        0 => DEFAULT_MAX_UPLOAD_MB,
        n => n.min(MAX_UPLOAD_MB_CEILING),
    }
}

/// Default idle limit of a remote session, in minutes (owner decision K-581209: 30).
pub const DEFAULT_IDLE_MINUTES: u32 = 30;

/// The idle limits the settings offer, in minutes; `0` means "off" (never close).
pub const IDLE_MINUTES_CHOICES: [u32; 5] = [0, 15, 30, 60, 120];

/// Keeps an idle limit on one of [`IDLE_MINUTES_CHOICES`]; anything else means the default.
#[must_use]
pub fn clamp_idle_minutes(minutes: u32) -> u32 {
    if IDLE_MINUTES_CHOICES.contains(&minutes) {
        minutes
    } else {
        DEFAULT_IDLE_MINUTES
    }
}

/// A remote PC that completed pairing with this panel.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedPc {
    /// Stable identifier of the paired PC.
    pub id: String,
    /// Display name chosen at pairing time.
    pub name: String,
    /// Last known `host:port` (LAN or Tailscale) used to reach the PC without discovery.
    #[serde(default)]
    pub address: Option<String>,
    /// Name the owner gave this PC in the panel (DAPP-114). Kept only here: the PC itself never
    /// learns it. `None` means "show the real name" (`name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Screen of this PC shown last (Windows device name); asked for again on the next connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<String>,
    /// Starred in the list: stays above the others.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
    /// The owner's labels for this PC (see [`clean_tags`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Short note about this PC (see [`clean_pc_note`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Unix seconds of the last successful connection from this panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_connected: Option<u64>,
}

/// Longest display name a PC may be given, in characters.
pub const MAX_PC_ALIAS_CHARS: usize = 40;

impl PairedPc {
    /// The name the panel shows: the owner's alias, else the PC's real name.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    /// Carries what the owner added in the panel over to a fresh pairing of the same PC.
    pub fn keep_list_data(&mut self, old: &PairedPc) {
        self.favorite = old.favorite;
        self.tags.clone_from(&old.tags);
        self.note.clone_from(&old.note);
        self.last_connected = old.last_connected;
    }
}

/// Normalizes a typed PC alias: control characters dropped, trimmed, cut to
/// [`MAX_PC_ALIAS_CHARS`]; blank means `None` (back to the real name).
#[must_use]
pub fn clean_pc_alias(raw: &str) -> Option<String> {
    clean_line(raw, MAX_PC_ALIAS_CHARS)
}

/// Control characters dropped, trimmed, cut to `max` characters; blank means `None`.
fn clean_line(raw: &str, max: usize) -> Option<String> {
    let kept: String = raw.chars().filter(|c| !c.is_control()).collect();
    let cut: String = kept.trim().chars().take(max).collect();
    let cut = cut.trim();
    (!cut.is_empty()).then(|| cut.to_string())
}

/// Most tags one PC may carry.
pub const MAX_PC_TAGS: usize = 8;
/// Longest tag, in characters.
pub const MAX_TAG_CHARS: usize = 24;
/// Longest note about a PC, in characters.
pub const MAX_PC_NOTE_CHARS: usize = 200;
/// Most saved workspaces.
pub const MAX_WORKSPACES: usize = 30;

/// Normalizes typed tags: blanks and repeats (ignoring case) dropped, length and count limited.
#[must_use]
pub fn clean_tags(raw: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    raw.iter()
        .filter_map(|tag| clean_line(tag, MAX_TAG_CHARS))
        .filter(|tag| seen.insert(tag.to_lowercase()))
        .take(MAX_PC_TAGS)
        .collect()
}

/// Normalizes a typed note; blank means `None`.
#[must_use]
pub fn clean_pc_note(raw: &str) -> Option<String> {
    clean_line(raw, MAX_PC_NOTE_CHARS)
}

/// Open tabs saved under a name, to open them again in one step.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Workspace {
    pub name: String,
    /// PC ids in tab order; a PC that is no longer paired is skipped when opening.
    pub pcs: Vec<String>,
    /// The two PCs shown side by side; empty for a single view.
    pub pair: Vec<String>,
}

/// Longest device name the agent announces to panels, in characters.
pub const MAX_DEVICE_NAME_CHARS: usize = MAX_PC_ALIAS_CHARS;

/// Normalizes a device name typed in the agent settings: control characters dropped, trimmed, cut
/// to [`MAX_DEVICE_NAME_CHARS`]; `None` when nothing is left (a blank name is never saved).
#[must_use]
pub fn clean_device_name(raw: &str) -> Option<String> {
    clean_pc_alias(raw)
}

/// Where the panel window was last left, in physical pixels (DAPP-108).
///
/// The rectangle is the normal (not maximized) one, so un-maximizing after a restart returns to it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The window was maximized when the panel closed.
    #[serde(default)]
    pub maximized: bool,
}

/// Management panel configuration schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PanelConfig {
    /// Active theme palette ("ink" default, "petrol").
    pub palette: String,
    /// Active theme mode ("system" default, "light", "dark").
    pub mode: String,
    /// Friendly device name shown to peers.
    pub device_name: String,
    /// Start on Windows user login.
    pub autostart: bool,
    /// Minimize to system tray instead of closing.
    pub minimize_to_tray: bool,
    /// UI language ("auto" follows the OS, "en", "tr").
    pub language: String,
    /// PC list layout ("cards" default, "rows").
    pub list_view: String,
    /// Explorer right-click entry "Send with Desk-Remote" (current user only).
    pub shell_menu: bool,
    /// Largest file this PC sends or accepts, in MB (see [`clamp_upload_mb`]).
    pub max_upload_mb: u32,
    /// Minutes without input after which a remote session closes by itself; `0` = never
    /// (see [`clamp_idle_minutes`]).
    pub idle_minutes: u32,
    /// Look for a new panel version at start and install it by itself (the Updates tab switch).
    pub auto_update: bool,
    /// Text copied here or on the watched PC is available on both ("Shared clipboard").
    pub shared_clipboard: bool,
    /// In full screen with control on, Win, Alt+Tab and the like go to the watched PC.
    pub grab_system_keys: bool,
    /// Replaces the GitHub "latest release" feed the panel updates from (a URL that returns the
    /// same JSON). For tests against a local release source; `None` in production.
    pub update_feed_url: Option<String>,
    /// Last window rectangle and maximized flag; `None` until the first close (large centered start).
    pub window: Option<WindowState>,
    /// Order of the PC list ("name" default, "recent" = last connected first).
    pub list_sort: String,
    /// Saved tab sets.
    pub workspaces: Vec<Workspace>,
    /// PCs paired with this panel.
    pub paired_pcs: Vec<PairedPc>,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            palette: "ink".to_string(),
            mode: "system".to_string(),
            device_name: "Desk-Operator".to_string(),
            autostart: true,
            minimize_to_tray: true,
            language: "auto".to_string(),
            list_view: "cards".to_string(),
            shell_menu: true,
            max_upload_mb: DEFAULT_MAX_UPLOAD_MB,
            idle_minutes: DEFAULT_IDLE_MINUTES,
            auto_update: true,
            shared_clipboard: true,
            grab_system_keys: true,
            update_feed_url: None,
            window: None,
            list_sort: "name".to_string(),
            workspaces: Vec::new(),
            paired_pcs: Vec::new(),
        }
    }
}

impl PanelConfig {
    /// Normalizes configuration values, reverting invalid fields to defaults.
    pub fn sanitize(&mut self) {
        if self.palette != "ink" && self.palette != "petrol" {
            self.palette = "ink".to_string();
        }
        if self.mode != "system" && self.mode != "light" && self.mode != "dark" {
            self.mode = "system".to_string();
        }
        if !matches!(self.language.as_str(), "auto" | "en" | "tr") {
            self.language = "auto".to_string();
        }
        if self.list_view != "cards" && self.list_view != "rows" {
            self.list_view = "cards".to_string();
        }
        if self.list_sort != "name" && self.list_sort != "recent" {
            self.list_sort = "name".to_string();
        }
        let mut names = std::collections::HashSet::new();
        self.workspaces.retain_mut(|w| {
            w.name = clean_pc_alias(&w.name).unwrap_or_default();
            !w.name.is_empty() && !w.pcs.is_empty() && names.insert(w.name.to_lowercase())
        });
        self.workspaces.truncate(MAX_WORKSPACES);
        self.max_upload_mb = clamp_upload_mb(self.max_upload_mb);
        self.idle_minutes = clamp_idle_minutes(self.idle_minutes);
    }
}

/// System service background daemon configuration schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServiceConfig {
    pub control_port: u16,
    pub relay_url: Option<String>,
    pub log_level: String,
    pub allow_unattended: bool,
    /// Announce this PC on the local network (mDNS). Off by default (DAPP-104 H-03): a paired
    /// panel is added by address or code; turning this on is an explicit choice.
    pub lan_announce: bool,
    /// Run the embedded tailnet helper (the only Tailscale path; no client is ever required).
    pub tailnet_helper: bool,
    /// Stop and disable an official Tailscale client once the helper is verified online.
    /// Uninstalling the service restores it. Config key: `take_over_official_tailscale`.
    pub take_over_official_tailscale: bool,
    /// Capture frame rate while a viewer is connected.
    pub capture_fps: u32,
    /// Largest streamed frame (the capture is downscaled to fit).
    pub capture_max_width: u32,
    pub capture_max_height: u32,
    /// Largest file this PC accepts from a panel, in MB (same key and rules as the panel's).
    pub max_upload_mb: u32,
    /// Replaces the GitHub "latest release" feed the agent updates from (a URL that returns
    /// the same JSON). For tests against a local release source; `None` in production.
    pub update_feed_url: Option<String>,
    /// Name this PC announces to panels; empty means the Windows computer name.
    pub device_name: String,
    /// Look for a new agent version by itself and install it (the Settings > Updates switch).
    /// The manual check works either way.
    pub auto_update: bool,
    /// Panels may exchange copied text with this PC ("Shared clipboard").
    pub shared_clipboard: bool,
    /// A paired panel with control may browse and fetch this PC's files.
    pub remote_files: bool,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            control_port: desk_paths::DEFAULT_PORT,
            relay_url: None,
            log_level: "info".to_string(),
            allow_unattended: true,
            lan_announce: false,
            tailnet_helper: true,
            take_over_official_tailscale: true,
            capture_fps: 30,
            capture_max_width: 1920,
            capture_max_height: 1080,
            max_upload_mb: DEFAULT_MAX_UPLOAD_MB,
            update_feed_url: None,
            device_name: String::new(),
            auto_update: true,
            shared_clipboard: true,
            remote_files: true,
        }
    }
}

/// Per-user preferences of the agent's tray helper (`<AppData>/DeskRemote/helper.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HelperConfig {
    /// The portable agent starts at sign-in (its `Run` entry exists). Off survives a restart of
    /// the agent, which would otherwise register itself again.
    pub logon_start: bool,
    /// The `Run` command that was removed when `logon_start` went off, to put it back unchanged.
    pub logon_command: String,
}

impl Default for HelperConfig {
    fn default() -> Self {
        Self {
            logon_start: true,
            logon_command: String::new(),
        }
    }
}

/// Standalone relay signaling daemon configuration schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayConfig {
    pub bind_address: String,
    pub public_url: Option<String>,
    pub max_connections: u32,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            bind_address: "0.0.0.0:8080".to_string(),
            public_url: None,
            max_connections: 1000,
        }
    }
}

#[cfg(test)]
mod list_data_tests {
    use super::*;

    #[test]
    fn a_config_from_before_the_list_features_loads_unchanged() {
        let old = r#"{"palette":"petrol","paired_pcs":[{"id":"a","name":"Office"}]}"#;
        let cfg: PanelConfig = serde_json::from_str(old).unwrap_or_default();
        assert_eq!(cfg.palette, "petrol");
        assert_eq!(cfg.list_sort, "name");
        assert!(cfg.workspaces.is_empty());
        assert_eq!(cfg.paired_pcs.len(), 1);
        assert!(!cfg.paired_pcs[0].favorite && cfg.paired_pcs[0].tags.is_empty());
    }

    #[test]
    fn tags_and_note_are_trimmed_limited_and_unique() {
        let raw: Vec<String> = [" Muhasebe ", "muhasebe", "", "a\nb"]
            .map(String::from)
            .to_vec();
        assert_eq!(clean_tags(&raw), ["Muhasebe", "ab"]);
        let many: Vec<String> = (0..20).map(|n| n.to_string()).collect();
        assert_eq!(clean_tags(&many).len(), MAX_PC_TAGS);
        assert_eq!(clean_pc_note("  "), None);
    }

    #[test]
    fn broken_workspaces_and_sort_are_dropped() {
        let set = |name: &str, pcs: &[&str]| Workspace {
            name: name.to_string(),
            pcs: pcs.iter().map(|p| (*p).to_string()).collect(),
            pair: Vec::new(),
        };
        let mut cfg = PanelConfig {
            list_sort: "size".to_string(),
            workspaces: vec![
                set("Night", &["a"]),
                set("night", &["b"]),
                set(" ", &["c"]),
                set("Empty", &[]),
            ],
            ..PanelConfig::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.list_sort, "name");
        assert_eq!(cfg.workspaces, [set("Night", &["a"])]);
    }
}

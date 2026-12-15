//! Persistent client settings and gateway URL rules.

use serde::{Deserialize, Deserializer, Serialize};

use super::desk_id;
use super::performance::Performance;

/// Relay URL used until the user configures one.
pub const DEFAULT_GATEWAY_URL: &str = "ws://127.0.0.1:8088";

/// Settings stored in `config.json` of the app directory (`%APPDATA%\OpenDesk`, `~/.config/opendesk`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Settings {
    pub gateway_url: String,
    pub desk_id: String,
    /// Relay credential for this desk ID (see `server-relay/docs/provisioning.md`); `OPENDESK_DEVICE_TOKEN`
    /// overrides it.
    #[serde(default)]
    pub device_token: String,
    /// Relay that issued `device_token` (the token goes to that relay only). Empty for a token set by hand,
    /// which is sent to every relay as before.
    #[serde(default)]
    pub device_token_relay: String,
    /// Monitor wall (admin edition). Stored by every edition so switching editions never loses it.
    #[serde(default)]
    pub monitor: MonitorSettings,
    /// Viewer performance preset; read it with [`Settings::performance`]. Absent in configs written before
    /// presets existed, which keep their `max_fps` choice.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "lenient_preset")]
    pub performance: Option<Performance>,
    /// Viewer frame-rate limit of builds before presets: 0 = Auto (this monitor's refresh rate), 30, 60, or
    /// `frame_rate::FPS_MAXIMUM` for "Maximum". Still written (see [`Settings::set_performance`]) so a downgrade
    /// keeps the same frame rate.
    #[serde(default)]
    pub max_fps: u32,
    /// Let the service install signed updates (Windows, see `docs/auto-update.md`). `OPENDESK_AUTO_UPDATE=0`
    /// also turns it off.
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// Manifest URL instead of the GitHub release (`OPENDESK_UPDATE_URL` overrides it). Empty: default.
    #[serde(default)]
    pub update_url: String,
    /// Microphone state when a session starts, as a host and as a viewer; read it with
    /// [`Settings::mic_on_at_start`]. Unset (configs before 1.3.0, and every new install) means the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_on_at_start: Option<bool>,
    /// Pointer lock for games (`mouse-relative`, viewer side); read it with [`Settings::pointer_lock`]. Unset
    /// means off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_lock: Option<bool>,
    /// Preferred stream resolution mode (`domain::resolution`: 0 native, 1 auto, 480/720/1080); read it with
    /// [`Settings::resolution_mode`]. Unset keeps automatic mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_mode: Option<i32>,
    /// Appearance of the window: dark, light, or unset to follow the system; read it with
    /// [`Settings::appearance`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark_mode: Option<bool>,
    /// Accent color index (0 = Blue, 1 = Red, 2 = Purple, 3 = Green, 4 = Orange, 5 = Graphite).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<i32>,
    /// The version whose "What's new" the user has seen (`domain::whats_new`). Empty: an install from before
    /// 1.3.0 or a new one; then nothing is shown and the running version is stored.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_seen_version: String,
    /// Show "What's new" after updates; "Don't show again" turns it off.
    #[serde(default = "yes")]
    pub show_whats_new: bool,
}

fn yes() -> bool {
    true
}

/// A preset this build does not know (written by a later release) reads as absent: an unreadable config would
/// be replaced by a fresh one with a new desk ID.
fn lenient_preset<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Performance>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(d)?.and_then(|v| serde_json::from_value(v).ok()))
}

/// Monitor-wall preferences (see `docs/features/monitor-wall.md` at the repository root).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct MonitorSettings {
    /// Tiles per row and column: 2, 3 or 4.
    pub grid: u8,
    /// Switch to the next page every `rotate_secs` seconds.
    pub rotate: bool,
    pub rotate_secs: u32,
    /// Show every online device; otherwise only `selected`.
    pub all: bool,
    /// Clean desk IDs picked by hand.
    pub selected: Vec<String>,
}

impl Default for MonitorSettings {
    fn default() -> Self {
        Self { grid: 3, rotate: false, rotate_secs: 10, all: true, selected: Vec::new() }
    }
}

impl Settings {
    /// Fresh settings for a device whose ID is `desk_id`.
    pub fn new(desk_id: String) -> Self {
        Self {
            gateway_url: DEFAULT_GATEWAY_URL.to_string(),
            desk_id,
            device_token: String::new(),
            device_token_relay: String::new(),
            monitor: MonitorSettings::default(),
            performance: Some(Performance::default()),
            max_fps: Performance::default().fps_setting(),
            auto_update: true,
            update_url: String::new(),
            mic_on_at_start: None,
            pointer_lock: None,
            resolution_mode: None,
            dark_mode: None,
            accent_color: None,
            last_seen_version: String::new(),
            show_whats_new: true,
        }
    }

    /// Whether the microphone is on when a session starts. The default is on in every edition, the Host edition
    /// included: it has no window, so only `config.json` can turn it off there.
    pub fn mic_on_at_start(&self) -> bool {
        self.mic_on_at_start.unwrap_or(true)
    }

    /// Whether a game on the host that captures the mouse locks this viewer's pointer (relative motion). Off:
    /// the mouse always sends absolute positions, as before the feature.
    pub fn pointer_lock(&self) -> bool {
        self.pointer_lock.unwrap_or(false)
    }

    /// Preferred stream resolution mode (`domain::resolution`: 0 native, 1 auto, 480/720/1080). Defaults to
    /// automatic mode when unset.
    pub fn resolution_mode(&self) -> usize {
        self.resolution_mode.map(super::resolution::sanitize_mode).unwrap_or(super::resolution::AUTO)
    }

    /// Appearance (`Theme.appearance` in the UI): 0 = follow the system (default), 1 = light, 2 = dark.
    pub fn appearance(&self) -> i32 {
        match self.dark_mode {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        }
    }

    /// Accent color (`Theme.accent-index` in the UI): 0..=5, defaults to 0 (Blue).
    pub fn accent(&self) -> i32 {
        self.accent_color.unwrap_or(0).clamp(0, 5)
    }

    /// The viewer performance preset; a config from before presets maps its `max_fps` choice.
    pub fn performance(&self) -> Performance {
        self.performance.unwrap_or_else(|| Performance::from_max_fps(self.max_fps))
    }

    /// Stores `preset` and the matching `max_fps` an older build reads.
    pub fn set_performance(&mut self, preset: Performance) {
        self.performance = Some(preset);
        self.max_fps = preset.fps_setting();
    }

    /// Repairs stored values: an invalid desk ID is replaced by `fresh_id()`, the gateway URL is normalized.
    /// Returns true when something changed and the settings should be saved again.
    pub fn repair(&mut self, fresh_id: impl FnOnce() -> String) -> bool {
        let mut changed = false;
        if !desk_id::is_valid(&desk_id::clean(&self.desk_id)) {
            self.desk_id = fresh_id();
            changed = true;
        }
        let gateway = normalize_gateway_url(&self.gateway_url);
        if gateway != self.gateway_url {
            self.gateway_url = gateway;
            changed = true;
        }
        changed
    }
}

/// The token to present to `gateway_url`: one the relay issued is only sent back to that relay.
pub fn token_for(settings: &Settings, gateway_url: &str) -> String {
    let relay = &settings.device_token_relay;
    if relay.is_empty() || normalize_gateway_url(relay) == normalize_gateway_url(gateway_url) {
        settings.device_token.clone()
    } else {
        String::new()
    }
}

/// Turns user input into a WebSocket URL: http(s) becomes ws(s), private addresses default to ws://,
/// everything else to wss://.
pub fn normalize_gateway_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_GATEWAY_URL.to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        return format!("wss://{rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        return format!("ws://{rest}");
    }
    if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        return trimmed.to_string();
    }
    let private = ["127.", "localhost", "192.168.", "10."].iter().any(|p| trimmed.starts_with(p));
    if private { format!("ws://{trimmed}") } else { format!("wss://{trimmed}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_urls_are_normalized() {
        assert_eq!(normalize_gateway_url(" https://relay.example.com/ "), "wss://relay.example.com");
        assert_eq!(normalize_gateway_url("192.168.1.5:8088"), "ws://192.168.1.5:8088");
        assert_eq!(normalize_gateway_url("relay.example.com"), "wss://relay.example.com");
        assert_eq!(normalize_gateway_url(""), DEFAULT_GATEWAY_URL);
    }

    #[test]
    fn repair_replaces_invalid_ids_only() {
        let mut s = Settings { gateway_url: "relay.example.com".into(), ..Settings::new("42".into()) };
        assert!(s.repair(|| "123456789".into()));
        assert_eq!((s.desk_id.as_str(), s.gateway_url.as_str()), ("123456789", "wss://relay.example.com"));
        assert!(!s.repair(|| unreachable!()));
    }

    #[test]
    fn issued_tokens_go_back_to_their_relay_only() {
        let mut s = Settings::new("123456789".into());
        s.device_token = "t".into();
        assert_eq!(token_for(&s, "wss://a.example"), "t", "a hand-set token goes everywhere");
        s.device_token_relay = "wss://a.example".into();
        assert_eq!(token_for(&s, "a.example"), "t");
        assert_eq!(token_for(&s, "wss://b.example"), "");
    }

    #[test]
    fn settings_without_monitor_section_still_load() {
        let s: Settings = serde_json::from_str(r#"{"gateway_url":"ws://x","desk_id":"123456789"}"#).unwrap();
        assert_eq!((s.monitor, s.max_fps), (MonitorSettings::default(), 0));
        let partial: MonitorSettings = serde_json::from_str(r#"{"grid":4}"#).unwrap();
        assert_eq!((partial.grid, partial.all, partial.rotate_secs), (4, true, 10));
        assert!(s.auto_update);
    }

    #[test]
    fn new_installs_start_on_medium() {
        let s = Settings::new("123456789".into());
        assert_eq!((s.performance(), s.max_fps), (Performance::Medium, 60));
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""performance":"medium""#) && json.contains(r#""max_fps":60"#), "{json}");
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn configs_without_a_preset_keep_their_frame_rate_choice() {
        let load = |extra: &str| -> Performance {
            let s: Settings =
                serde_json::from_str(&format!(r#"{{"gateway_url":"ws://x","desk_id":"123456789"{extra}}}"#)).unwrap();
            s.performance()
        };
        assert_eq!(load(r#","max_fps":30"#), Performance::Low);
        assert_eq!(load(r#","max_fps":60"#), Performance::Medium);
        assert_eq!(load(r#","max_fps":0"#), Performance::High, "Auto");
        assert_eq!(load(r#","max_fps":240"#), Performance::High, "Maximum");
        assert_eq!(load(""), Performance::High, "1.2.0's default was Auto");
        // A stored preset wins over the legacy field.
        assert_eq!(load(r#","max_fps":0,"performance":"low""#), Performance::Low);
        // A preset a later release adds falls back to max_fps instead of failing the whole config.
        assert_eq!(load(r#","max_fps":30,"performance":"ultra""#), Performance::Low);
        assert_eq!(load(r#","max_fps":60,"performance":null"#), Performance::Medium);
    }

    #[test]
    fn setting_a_preset_keeps_max_fps_for_older_builds() {
        let mut s = Settings::new("123456789".into());
        for (preset, fps) in [(Performance::Low, 30), (Performance::High, 0), (Performance::Medium, 60)] {
            s.set_performance(preset);
            assert_eq!((s.performance(), s.max_fps), (preset, fps));
        }
    }

    #[test]
    fn microphone_starts_on_unless_turned_off() {
        let load = |extra: &str| -> Settings {
            serde_json::from_str(&format!(r#"{{"gateway_url":"ws://x","desk_id":"123456789"{extra}}}"#)).unwrap()
        };
        assert!(load("").mic_on_at_start(), "configs before the setting keep the microphone on");
        assert!(Settings::new("123456789".into()).mic_on_at_start());
        assert!(!load(r#","mic_on_at_start":false"#).mic_on_at_start());
        assert!(load(r#","mic_on_at_start":true"#).mic_on_at_start());
        assert!(!load("").pointer_lock(), "pointer lock is off unless turned on");
        assert!(load(r#","pointer_lock":true"#).pointer_lock());
        // Unset is not written, so the file only changes when the user picks a value.
        assert!(!serde_json::to_string(&Settings::new("123456789".into())).unwrap().contains("mic_on_at_start"));
    }

    /// Rollback rule: an older build must read the config a newer one wrote, so fields are only ever added
    /// (with a default), never removed or renamed, and unknown fields are ignored.
    #[test]
    fn settings_with_fields_from_a_newer_version_still_load() {
        let s: Settings = serde_json::from_str(
            r#"{"gateway_url":"ws://x","desk_id":"123456789","from_a_later_release":{"a":1},"monitor":{"grid":2,"later":true}}"#,
        )
        .unwrap();
        assert_eq!((s.desk_id.as_str(), s.monitor.grid), ("123456789", 2));
    }
}

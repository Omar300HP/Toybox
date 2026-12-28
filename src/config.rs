//! Persistent parent settings (`config.json`) and parent-password hashing.
//!
//! * Default location: `%APPDATA%\ToddlerPlayground\config.json` (overridable
//!   with `--config <path>`).
//! * Saves are atomic: write `config.json.tmp`, then rename over the old file.
//! * The password is stored as a random hex salt plus
//!   `sha256(salt + lowercase(password))` in hex. Passwords are 4-16 ASCII
//!   letters/digits and compared case-insensitively.
//! * Older config files are still read: `theme_id`, `master_volume`,
//!   `multi_monitor_lock` and `hide_cursor` map onto the new fields. Old
//!   password hashes cannot be converted, so the password resets to
//!   [`DEFAULT_PASSWORD`].

use crate::theme::ThemeId;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Password used until the parent sets their own.
pub const DEFAULT_PASSWORD: &str = "parent";
/// Shortest allowed password.
pub const MIN_PASSWORD_LEN: usize = 4;
/// Longest allowed password.
pub const MAX_PASSWORD_LEN: usize = 16;

/// Rendering quality choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    /// 4x MSAA (when the GPU supports it).
    #[default]
    Smooth,
    /// No MSAA, for old PCs.
    Fast,
}

/// All parent settings. Unknown fields are ignored and missing fields take
/// their defaults, so old and partial files always load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Girly or Boys.
    #[serde(alias = "theme_id")]
    pub theme: ThemeId,
    /// Master volume 0..1.
    #[serde(alias = "master_volume")]
    pub volume: f32,
    /// Silence everything.
    pub muted: bool,
    /// Show big letters / numbers when keys are pressed.
    pub show_letters: bool,
    /// Hide the mouse pointer while playing.
    pub hide_cursor: bool,
    /// Keep the mouse pointer on the game screen while playing.
    #[serde(alias = "multi_monitor_lock")]
    pub confine_cursor: bool,
    /// Smooth (MSAA) or Fast.
    pub quality: Quality,
    /// Random hex salt for the password hash.
    pub password_salt: String,
    /// `sha256(salt + lowercase(password))` as lowercase hex.
    pub password_hash: String,
}

impl Default for Settings {
    fn default() -> Self {
        let mut s = Self {
            theme: ThemeId::Girly,
            volume: 0.75,
            muted: false,
            show_letters: true,
            hide_cursor: false,
            confine_cursor: true,
            quality: Quality::Smooth,
            password_salt: String::new(),
            password_hash: String::new(),
        };
        s.set_password(DEFAULT_PASSWORD);
        s
    }
}

/// Checks the password rules. Returns a parent-friendly message on failure.
pub fn validate_password(pw: &str) -> Result<(), &'static str> {
    let len = pw.chars().count();
    if len < MIN_PASSWORD_LEN {
        return Err("Use at least 4 letters or numbers.");
    }
    if len > MAX_PASSWORD_LEN {
        return Err("Use at most 16 letters or numbers.");
    }
    if !pw.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("Only letters (a-z) and numbers (0-9), no spaces.");
    }
    Ok(())
}

fn hash_with_salt(salt: &str, pw: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(pw.to_ascii_lowercase().as_bytes());
    to_hex(&h.finalize())
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

impl Settings {
    /// Replaces the password (caller validates first) with a fresh salt.
    pub fn set_password(&mut self, pw: &str) {
        let mut salt = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        self.password_salt = to_hex(&salt);
        self.password_hash = hash_with_salt(&self.password_salt, pw);
    }

    /// Case-insensitive password check.
    pub fn verify_password(&self, candidate: &str) -> bool {
        if candidate.is_empty() || self.password_hash.is_empty() {
            return false;
        }
        hash_with_salt(&self.password_salt, candidate) == self.password_hash
    }

    /// True while the parent has not changed the password from "parent".
    pub fn uses_default_password(&self) -> bool {
        self.verify_password(DEFAULT_PASSWORD)
    }

    /// Repairs out-of-range values and a missing/broken password hash.
    fn sanitize(&mut self) {
        if !self.volume.is_finite() {
            self.volume = 0.75;
        }
        self.volume = self.volume.clamp(0.0, 1.0);
        let hash_ok = self.password_hash.len() == 64
            && self.password_hash.bytes().all(|b| b.is_ascii_hexdigit())
            && !self.password_salt.is_empty();
        if !hash_ok {
            self.set_password(DEFAULT_PASSWORD);
        }
    }

    /// Loads settings from `path`. A missing or unreadable file yields
    /// defaults, which are written back so the file exists afterwards.
    pub fn load(path: &Path) -> Settings {
        let parsed = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| parse_settings(&text));
        match parsed {
            Some(s) => s,
            None => {
                let s = Settings::default();
                let _ = s.save(path);
                s
            }
        }
    }

    /// Atomically writes the settings to `path` (tmp file + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }
}

/// Parses config JSON (new or old format) and sanitizes it.
pub fn parse_settings(text: &str) -> Option<Settings> {
    let mut s: Settings = serde_json::from_str(text).ok()?;
    s.sanitize();
    Some(s)
}

/// `%APPDATA%\ToddlerPlayground` (falls back to the current directory).
pub fn app_data_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map(|d| d.config_dir().join("ToddlerPlayground"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Default config file path.
pub fn default_config_path() -> PathBuf {
    app_data_dir().join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "toybox_test_{}_{}_{}",
            name,
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn default_password_is_parent() {
        let s = Settings::default();
        assert!(s.verify_password("parent"));
        assert!(s.verify_password("PARENT"));
        assert!(!s.verify_password("parents"));
        assert!(!s.verify_password(""));
        assert!(s.uses_default_password());
    }

    #[test]
    fn hash_and_verify() {
        let mut s = Settings::default();
        s.set_password("Moon42");
        assert!(s.verify_password("moon42"));
        assert!(s.verify_password("MOON42"));
        assert!(!s.verify_password("moon4"));
        assert!(!s.uses_default_password());
        assert_eq!(s.password_hash.len(), 64);
        // Same password, new salt -> different hash.
        let old = s.password_hash.clone();
        s.set_password("moon42");
        assert_ne!(old, s.password_hash);
        assert!(s.verify_password("Moon42"));
    }

    #[test]
    fn password_rules() {
        assert!(validate_password("abcd").is_ok());
        assert!(validate_password("abc").is_err());
        assert!(validate_password("a234567890123456").is_ok());
        assert!(validate_password("a2345678901234567").is_err());
        assert!(validate_password("ab cd").is_err());
        assert!(validate_password("ab-cd").is_err());
        assert!(validate_password("äbcd").is_err());
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("sub").join("config.json");
        let mut s = Settings::default();
        s.theme = ThemeId::Boys;
        s.volume = 0.3;
        s.muted = true;
        s.show_letters = false;
        s.quality = Quality::Fast;
        s.set_password("zebra7");
        s.save(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        let loaded = Settings::load(&path);
        assert_eq!(loaded, s);
        assert!(loaded.verify_password("ZEBRA7"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn missing_file_creates_defaults() {
        let dir = temp_dir("missing");
        let path = dir.join("config.json");
        let s = Settings::load(&path);
        assert!(path.exists());
        assert!(s.uses_default_password());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn old_config_aliases() {
        let old = r#"{
            "theme_id": "boys",
            "master_volume": 0.4,
            "muted": true,
            "graphics_preset": "LowSpecLaptop",
            "multi_monitor_lock": false,
            "hide_cursor": true,
            "parent_password_hash": "$argon2id$v=19$whatever",
            "quick_unlock_hash": "0123456789abcdef0123456789abcdef"
        }"#;
        let s = parse_settings(old).unwrap();
        assert_eq!(s.theme, ThemeId::Boys);
        assert!((s.volume - 0.4).abs() < 1e-6);
        assert!(s.muted);
        assert!(!s.confine_cursor);
        assert!(s.hide_cursor);
        assert!(s.show_letters);
        // Old hashes cannot be converted: password resets to the default.
        assert!(s.verify_password("parent"));
    }

    #[test]
    fn garbage_values_are_sanitized() {
        let s = parse_settings(r#"{"volume": 7.0, "theme": "purple"}"#).unwrap();
        assert_eq!(s.volume, 1.0);
        assert_eq!(s.theme, ThemeId::Girly);
        assert!(s.uses_default_password());
        assert!(parse_settings("not json").is_none());
    }
}

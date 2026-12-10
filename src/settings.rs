//! Persistent preferences, stored next to the token so everything the app remembers lives
//! in one place: `%APPDATA%\TextbookGrab\settings.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Everything the window should restore on the next launch. Every field is optional so a
/// settings file written by an older build still loads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_existing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer_original_pdf: Option<bool>,
}

impl Settings {
    /// Reads the file, falling back to defaults when it is missing or unreadable.
    pub fn load() -> Self {
        let Some(path) = settings_path() else {
            return Self::default();
        };
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes the file, ignoring failures: losing preferences is never worth an error dialog.
    pub fn save(&self) {
        let Some(path) = settings_path() else {
            return;
        };
        if let Some(directory) = path.parent() {
            let _ = std::fs::create_dir_all(directory);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(path, bytes);
        }
    }
}

/// `%APPDATA%\TextbookGrab\settings.json`.
fn settings_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|base| base.join("TextbookGrab").join("settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_keeps_the_output_directory() {
        let settings = Settings {
            output_directory: Some(r"D:\Textbooks".to_owned()),
            threads: Some(4),
            skip_existing: Some(false),
            prefer_original_pdf: Some(true),
        };
        let json = serde_json::to_vec(&settings).expect("serialize");
        let restored: Settings = serde_json::from_slice(&json).expect("deserialize");
        assert_eq!(restored.output_directory.as_deref(), Some(r"D:\Textbooks"));
        assert_eq!(restored.threads, Some(4));
    }

    #[test]
    fn partial_or_foreign_files_still_load() {
        let restored: Settings = serde_json::from_slice(br#"{"threads":8}"#).expect("deserialize");
        assert_eq!(restored.threads, Some(8));
        assert_eq!(restored.output_directory, None);
    }
}

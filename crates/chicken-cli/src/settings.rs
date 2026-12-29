//! `~/.chicken/settings.json`: what the user last picked, used at the next start. Only the
//! model and the effort, written whenever either changes from the UI.
use chicken_core::types::ReasoningEffort;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub focus: Option<bool>,
}

fn path(home: &Path) -> PathBuf {
    home.join("settings.json")
}

pub fn load(home: &Path) -> Saved {
    let Some(v) = std::fs::read_to_string(path(home))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    else {
        return Saved::default();
    };
    Saved {
        model: v["model"].as_str().map(String::from),
        effort: v["effort"]
            .as_str()
            .and_then(ReasoningEffort::from_str_loose)
            .filter(ReasoningEffort::is_api_level),
        focus: v["focus"].as_bool(),
    }
}

/// Best effort: a read-only home just means nothing is remembered.
pub fn save(home: &Path, saved: &Saved) {
    let mut v = std::fs::read_to_string(path(home))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if let Some(m) = &saved.model {
        v["model"] = json!(m);
    }
    if let Some(e) = saved.effort {
        v["effort"] = json!(e.as_wire());
    }
    if let Some(f) = saved.focus {
        v["focus"] = json!(f);
    }
    let _ = std::fs::create_dir_all(home);
    if let Ok(s) = serde_json::to_string_pretty(&v) {
        let _ = std::fs::write(path(home), s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), Saved::default());
        std::fs::write(dir.path().join("settings.json"), r#"{"theme": "dark"}"#).unwrap();
        let saved = Saved {
            model: Some("gpt-6.2-sol".into()),
            effort: Some(ReasoningEffort::Xhigh),
            focus: Some(true),
        };
        save(dir.path(), &saved);
        assert_eq!(load(dir.path()), saved);
        let raw = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert!(raw.contains("dark"));
    }
}

// SPDX-License-Identifier: GPL-3.0-only
//! M24 persona layers: identity + core + tone + scene + daily, with a
//! character budget that drops daily first, then scene. Port of surfcore
//! `src/persona-layers.js` (59ec306). Pure: file loading lives in
//! [`crate::persona`].

use serde::Serialize;

use crate::js::{self, Val};
use crate::role_card::select_role_text;

/// surfcore `src/persona-layers.js:22`.
pub const PERSONA_SCENES: [&str; 4] = ["qq-group", "qq-private", "bili", "pet"];
/// Default `maxChars`. surfcore `src/persona-layers.js:58`.
pub const PERSONA_MAX_CHARS_DEFAULT: f64 = 6000.0;

/// `PERSONA_SCENE_LABELS` — surfcore `src/persona-layers.js:24`.
pub fn scene_label(scene: &str) -> Option<&'static str> {
    match scene {
        "qq-group" => Some("QQ 群聊"),
        "qq-private" => Some("QQ 私聊"),
        "bili" => Some("B站"),
        "pet" => Some("桌宠"),
        _ => None,
    }
}

/// `personaSceneFromKey` — surfcore `src/persona-layers.js:32`.
pub fn persona_scene_from_key(key: &str, platform: &str) -> &'static str {
    if key.starts_with("group:") {
        "qq-group"
    } else if key.starts_with("private:") {
        "qq-private"
    } else if platform == "bili" {
        "bili"
    } else if platform == "pet" {
        "pet"
    } else {
        ""
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LayerCounts {
    pub identity: f64,
    pub core: f64,
    pub tone: f64,
    pub scene: f64,
    pub daily: f64,
}

impl LayerCounts {
    fn set(&mut self, id: &str, v: f64) {
        match id {
            "identity" => self.identity = v,
            "core" => self.core = v,
            "tone" => self.tone = v,
            "scene" => self.scene = v,
            _ => self.daily = v,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposedPersona {
    pub text: String,
    pub chars: f64,
    pub layers: LayerCounts,
    pub omitted: Vec<&'static str>,
    pub truncated: bool,
    pub scene_id: Val,
}

fn opt_str(opts: &Val, key: &str, default: &str) -> String {
    match opts.get(key) {
        Val::Undefined => default.to_string(),
        v => v.to_string_or_empty(),
    }
}

/// `composePersonaLayers` — surfcore `src/persona-layers.js:57`. `opts` has
/// the JS option names (`core`, `scene`, `daily`, `tone`, `identity`,
/// `personaMode`, `mode`, `maxChars`, `sceneId`).
pub fn compose_persona_layers(opts: &Val) -> ComposedPersona {
    let mode = opt_str(opts, "mode", "v2");
    let persona_mode = opts.get("personaMode");
    let tone_mode = persona_mode.as_str() == Some("tone");
    let max_chars = match opts.get("maxChars") {
        Val::Undefined => PERSONA_MAX_CHARS_DEFAULT,
        v => v.to_number(),
    };
    let budget = js::max(0.0, js::round(js::or_num(max_chars, 0.0)));
    let core = opt_str(opts, "core", "");
    let tone_text = select_role_text(&opt_str(opts, "tone", ""), &mode);
    let scene_text = select_role_text(&opt_str(opts, "scene", ""), &mode);
    let daily_text = select_role_text(&opt_str(opts, "daily", ""), &mode);
    let identity_text = js::trim(&opt_str(opts, "identity", "")).to_string();
    let scene_id_raw = match opts.get("sceneId") {
        Val::Undefined => Val::str(""),
        v => v.clone(),
    };
    let scene_id_out = if scene_id_raw.truthy() {
        scene_id_raw.clone()
    } else {
        Val::str("")
    };
    let scene_heading = match scene_id_raw.as_str().and_then(scene_label) {
        Some(l) => format!("场景人格｜{l}"),
        None => "场景人格".into(),
    };

    let mut selected: Vec<(&'static str, String, String)> = Vec::new();
    if !identity_text.is_empty() {
        selected.push(("identity", "身份底座".into(), identity_text));
    }
    if !(tone_mode && !tone_text.is_empty()) {
        selected.push((
            "core",
            "人格核心".into(),
            js::trim(&select_role_text(&core, &mode)).to_string(),
        ));
    }
    selected.push(("tone", "人格语气".into(), js::trim(&tone_text).to_string()));
    selected.push(("scene", scene_heading, js::trim(&scene_text).to_string()));
    selected.push((
        "daily",
        "人格日常".into(),
        js::trim(&daily_text).to_string(),
    ));
    selected.retain(|(_, _, t)| !t.is_empty());

    let mut counts = LayerCounts::default();
    let mut omitted = Vec::new();
    let done = |text: String, counts: LayerCounts, omitted, truncated| ComposedPersona {
        chars: js::len16(&text) as f64,
        text,
        layers: counts,
        omitted,
        truncated,
        scene_id: scene_id_out.clone(),
    };
    if selected.is_empty() && tone_mode && !js::trim(&core).is_empty() {
        let fallback = select_role_text(&core, &mode);
        counts.core = js::len16(&fallback) as f64;
        return done(fallback, counts, omitted, false);
    }
    if selected.is_empty() {
        return done(String::new(), counts, omitted, false);
    }
    if selected.len() == 1 && selected[0].0 == "core" && budget <= 0.0 {
        let text = selected.remove(0).2;
        counts.core = js::len16(&text) as f64;
        return done(text, counts, omitted, false);
    }

    let mut remaining = if budget > 0.0 { budget } else { f64::INFINITY };
    let mut truncated = false;
    let mut parts = Vec::new();
    let multi = selected.len() > 1;
    for (id, label, item_text) in selected {
        let header = if multi {
            format!("【{label}】\n")
        } else {
            String::new()
        };
        let mut text = item_text;
        if remaining.is_finite() {
            let allowed = remaining - js::len16(&header) as f64;
            if allowed <= 0.0 {
                omitted.push(id);
                counts.set(id, 0.0);
                continue;
            }
            if js::len16(&text) as f64 > allowed {
                text = js::trim_end(&js::slice16(&text, 0, allowed as usize)).to_string();
                truncated = true;
            }
        }
        if text.is_empty() {
            omitted.push(id);
            continue;
        }
        let block = format!("{header}{text}");
        let len = js::len16(&block) as f64;
        counts.set(id, len);
        parts.push(block);
        if remaining.is_finite() {
            remaining -= len;
        }
    }
    let text = js::trim(&parts.join("\n\n")).to_string();
    done(text, counts, omitted, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_from_key() {
        assert_eq!(persona_scene_from_key("group:1", ""), "qq-group");
        assert_eq!(persona_scene_from_key("x", "pet"), "pet");
    }

    #[test]
    fn budget_drops_later_layers() {
        let opts = Val::obj()
            .with("core", "核心".repeat(10))
            .with("daily", "日常")
            .with("maxChars", 30.0);
        let out = compose_persona_layers(&opts);
        assert_eq!(out.omitted, vec!["daily"]);
        assert!(out.chars <= 30.0);
    }
}

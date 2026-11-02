// SPDX-License-Identifier: GPL-3.0-only
//! M16 group tiering. Port of surfcore `src/group-policy.js` (59ec306).
//!
//! Small groups keep eager wakes; large or very active groups only wake on
//! real addressing. Priority: manual override → member count → activity → small.

use serde::Serialize;

use crate::js::{self, Val};

/// surfcore `src/group-policy.js:12`.
pub const GROUP_POLICY_VERSION: u32 = 1;
/// `DEFAULT_GROUP_POLICY.largeThreshold` — surfcore `src/group-policy.js:17`.
pub const DEFAULT_LARGE_THRESHOLD: f64 = 200.0;
/// `DEFAULT_GROUP_POLICY.activeWindowMs` — surfcore `src/group-policy.js:18`.
pub const DEFAULT_ACTIVE_WINDOW_MS: f64 = 10.0 * 60.0 * 1000.0;
/// `DEFAULT_GROUP_POLICY.activeMessageThreshold` — surfcore `src/group-policy.js:19`.
pub const DEFAULT_ACTIVE_MESSAGE_THRESHOLD: f64 = 60.0;
/// Trigger bases a large group ignores. surfcore `src/group-policy.js:73`.
pub const LARGE_GROUP_SKIPPED_TRIGGERS: [&str; 4] =
    ["question", "keyword", "probability", "anyMessage"];

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupPolicy {
    pub version: u32,
    pub enabled: bool,
    pub large_threshold: f64,
    pub active_window_ms: f64,
    pub active_message_threshold: f64,
    /// `group:<id>` → `small` | `large` | `auto`, in insertion order.
    #[serde(serialize_with = "ser_pairs")]
    pub overrides: Vec<(String, String)>,
}

fn ser_pairs<S: serde::Serializer>(pairs: &[(String, String)], s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut m = s.serialize_map(Some(pairs.len()))?;
    for (k, v) in pairs {
        m.serialize_entry(k, v)?;
    }
    m.end()
}

impl Default for GroupPolicy {
    fn default() -> Self {
        normalize_group_policy(&Val::Undefined)
    }
}

fn clamp_int(value: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = js::round(value.to_number());
    if !n.is_finite() {
        return fallback;
    }
    n.max(min).min(max)
}

/// `normalizeGroupPolicy` — surfcore `src/group-policy.js:30`.
pub fn normalize_group_policy(raw: &Val) -> GroupPolicy {
    let src = if matches!(raw, Val::Obj(_) | Val::Arr(_)) {
        raw
    } else {
        &Val::Undefined
    };
    let mut overrides = Vec::new();
    if let Val::Obj(entries) = src.get("overrides") {
        for (key, value) in entries {
            let Some(id) = key.strip_prefix("group:") else {
                continue;
            };
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Some(v @ ("small" | "large" | "auto")) = value.as_str() {
                overrides.push((key.clone(), v.to_string()));
            }
        }
    }
    GroupPolicy {
        version: GROUP_POLICY_VERSION,
        enabled: !src.get("enabled").is_false(),
        large_threshold: clamp_int(
            src.get("largeThreshold"),
            DEFAULT_LARGE_THRESHOLD,
            20.0,
            5000.0,
        ),
        active_window_ms: clamp_int(
            src.get("activeWindowMs"),
            DEFAULT_ACTIVE_WINDOW_MS,
            60_000.0,
            60.0 * 60.0 * 1000.0,
        ),
        active_message_threshold: clamp_int(
            src.get("activeMessageThreshold"),
            DEFAULT_ACTIVE_MESSAGE_THRESHOLD,
            5.0,
            5000.0,
        ),
        overrides,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupTier {
    pub tier: &'static str,
    pub source: &'static str,
    pub large: bool,
    pub member_count: f64,
    pub activity_count: f64,
}

/// `groupTier` — surfcore `src/group-policy.js:52`. `policy` is the raw policy
/// object (it is normalised again, as in surfcore).
pub fn group_tier(key: &str, member_count: f64, activity_count: f64, policy: &Val) -> GroupTier {
    let p = normalize_group_policy(policy);
    let out = |tier, source, large| GroupTier {
        tier,
        source,
        large,
        member_count,
        activity_count,
    };
    if !p.enabled {
        return out("small", "disabled", false);
    }
    let over = p
        .overrides
        .iter()
        .find(|(k, _)| k == key)
        .map_or("auto", |(_, v)| v.as_str());
    match over {
        "small" => return out("small", "override", false),
        "large" => return out("large", "override", true),
        _ => {}
    }
    if member_count >= p.large_threshold {
        return out("large", "memberCount", true);
    }
    if activity_count >= p.active_message_threshold {
        return out("large", "activity", true);
    }
    out("small", "default", false)
}

/// `shouldSkipTriggerForTier` — surfcore `src/group-policy.js:70`.
pub fn should_skip_trigger_for_tier(reason: Option<&str>, tier: &str) -> bool {
    if tier != "large" {
        return false;
    }
    let base = reason.unwrap_or("").split(':').next().unwrap_or("");
    LARGE_GROUP_SKIPPED_TRIGGERS.contains(&base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers() {
        assert_eq!(
            group_tier("group:1", 200.0, 0.0, &Val::Undefined).source,
            "memberCount"
        );
        assert_eq!(
            group_tier("group:1", 10.0, 60.0, &Val::Undefined).source,
            "activity"
        );
        assert!(!group_tier("group:1", 10.0, 5.0, &Val::Undefined).large);
        assert!(should_skip_trigger_for_tier(Some("keyword:x"), "large"));
        assert!(!should_skip_trigger_for_tier(Some("atMention"), "large"));
    }
}

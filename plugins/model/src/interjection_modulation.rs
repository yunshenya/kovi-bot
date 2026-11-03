//! Smooth interjection scaling from relation tension and group cooling.
//!
//! Hard silence still sits at tension 0.6 (Core `silence_gate_plan`) and is
//! not this module's job. Direct `@` / reply-to-agent turns never consult
//! these scales. Unsolicited sampling and continuation windows do: a handful
//! of unfriendly signals should make her less likely to jump in, without
//! waiting for the ~31 high-confidence hits that reach 0.6.

use crate::config::SilenceConfig;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const SIGNAL_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_SIGNAL_ENTRIES: usize = 256;

#[derive(Default)]
struct SignalCache<K> {
    entries: HashMap<K, (f32, Instant)>,
    order: VecDeque<K>,
}

impl<K: Copy + Eq + Hash> SignalCache<K> {
    fn record(&mut self, key: K, value: f32) {
        if !self.entries.contains_key(&key) {
            if self.entries.len() >= MAX_SIGNAL_ENTRIES
                && let Some(evicted) = self.order.pop_front()
            {
                self.entries.remove(&evicted);
            }
            self.order.push_back(key);
        }
        self.entries.insert(key, (value, Instant::now()));
    }

    fn get(&self, key: K) -> Option<f32> {
        self.entries.get(&key).and_then(|(value, recorded_at)| {
            (recorded_at.elapsed() < SIGNAL_CACHE_TTL).then_some(*value)
        })
    }

    fn needs_refresh(&self, key: K) -> bool {
        self.entries
            .get(&key)
            .is_none_or(|(_, recorded_at)| recorded_at.elapsed() >= SIGNAL_CACHE_TTL)
    }
}

static TENSION_BY_USER: LazyLock<Mutex<SignalCache<i64>>> =
    LazyLock::new(|| Mutex::new(SignalCache::default()));
static PRESSURE_BY_GROUP: LazyLock<Mutex<SignalCache<i64>>> =
    LazyLock::new(|| Mutex::new(SignalCache::default()));

/// Linear falloff from `start` (scale 1) to `end` (scale `min_scale`).
///
/// Values at or below `start` do not change the chance. Values at or above
/// `end` sit on `min_scale` — never zero, so a warm recovery still has a
/// path back into ambient sampling without waiting for the hard silence line.
pub(crate) fn signal_scale(value: f32, start: f32, end: f32, min_scale: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    let min_scale = min_scale.clamp(0.0, 1.0);
    if end <= start {
        return 1.0;
    }
    if value <= start {
        return 1.0;
    }
    if value >= end {
        return min_scale;
    }
    let t = (value - start) / (end - start);
    1.0 - t * (1.0 - min_scale)
}

/// Combined 0..=1 multiplier for unsolicited / continuation chance.
///
/// Tension and group pressure multiply so either signal can cool her down.
/// A switch that is off contributes 1.0: the other dimension can still act,
/// and `@` is never routed through this function.
pub(crate) fn interjection_chance_scale(
    tension: f32,
    group_pressure: f32,
    config: &SilenceConfig,
) -> f32 {
    let tension_scale = if config.enabled() {
        signal_scale(
            tension,
            config.interjection_tension_start(),
            config.interjection_tension_end(),
            config.interjection_tension_min_scale(),
        )
    } else {
        1.0
    };
    let cooling_scale = if config.group_cooling_enabled() {
        signal_scale(
            group_pressure,
            config.interjection_cooling_start(),
            config.interjection_cooling_end(),
            config.interjection_cooling_min_scale(),
        )
    } else {
        1.0
    };
    (tension_scale * cooling_scale).clamp(0.0, 1.0)
}

/// Deterministic percent check matching Core ambient dice (`hash % 1000`).
///
/// `percent` is 0..=100. 100 always passes, 0 never does.
pub(crate) fn hash_allows(group_id: i64, message_id: i32, percent: f32) -> bool {
    if percent <= 0.0 {
        return false;
    }
    if percent >= 100.0 {
        return true;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    group_id.hash(&mut hasher);
    message_id.hash(&mut hasher);
    let sample = hasher.finish() % 1000;
    (sample as f32) < percent.clamp(0.0, 100.0) * 10.0
}

pub(crate) fn note_tension(user_id: i64, tension: f32) {
    if let Ok(mut cache) = TENSION_BY_USER.lock() {
        cache.record(user_id, tension.clamp(0.0, 1.0));
    }
}

pub(crate) fn note_group_pressure(group_id: i64, pressure: f32) {
    if let Ok(mut cache) = PRESSURE_BY_GROUP.lock() {
        cache.record(group_id, pressure.clamp(0.0, 1.0));
    }
}

pub(crate) fn cached_tension(user_id: i64) -> Option<f32> {
    TENSION_BY_USER
        .lock()
        .ok()
        .and_then(|cache| cache.get(user_id))
}

pub(crate) fn cached_group_pressure(group_id: i64) -> Option<f32> {
    PRESSURE_BY_GROUP
        .lock()
        .ok()
        .and_then(|cache| cache.get(group_id))
}

pub(crate) fn group_pressure_needs_refresh(group_id: i64) -> bool {
    PRESSURE_BY_GROUP
        .lock()
        .ok()
        .is_none_or(|cache| cache.needs_refresh(group_id))
}

/// Fail-soft: missing cache entries do not cool her down.
pub(crate) fn cached_chance_scale(user_id: i64, group_id: i64) -> f32 {
    let tension_cooling = interjection_chance_scale(
        cached_tension(user_id).unwrap_or(0.0),
        cached_group_pressure(group_id).unwrap_or(0.0),
        crate::config::get().silence(),
    );
    crate::feeling::combine_with_tension_cooling(tension_cooling, user_id, group_id)
        * crate::circadian::interjection_scale()
}

#[cfg(test)]
mod tests {
    use super::{hash_allows, interjection_chance_scale, signal_scale};
    use crate::config::SilenceConfig;

    #[test]
    fn scale_is_one_below_the_start_and_min_at_the_end() {
        assert!((signal_scale(0.0, 0.15, 0.6, 0.25) - 1.0).abs() < f32::EPSILON);
        assert!((signal_scale(0.15, 0.15, 0.6, 0.25) - 1.0).abs() < f32::EPSILON);
        assert!((signal_scale(0.6, 0.15, 0.6, 0.25) - 0.25).abs() < 1e-5);
        assert!((signal_scale(0.9, 0.15, 0.6, 0.25) - 0.25).abs() < 1e-5);
        let mid = signal_scale(0.375, 0.15, 0.6, 0.25);
        assert!(
            mid > 0.6 && mid < 0.65,
            "mid-band should be between 1 and min_scale: {mid}"
        );
    }

    #[test]
    fn default_config_does_not_cool_a_neutral_turn() {
        let config = SilenceConfig::default();
        assert!((interjection_chance_scale(0.0, 0.0, &config) - 1.0).abs() < 1e-5);
        assert!(interjection_chance_scale(0.1, 0.1, &config) > 0.99);
    }

    #[test]
    fn tension_and_cooling_multiply_before_the_hard_silence_line() {
        let config = SilenceConfig::default();
        let tension_only = interjection_chance_scale(0.4, 0.0, &config);
        let cooling_only = interjection_chance_scale(0.0, 0.4, &config);
        let both = interjection_chance_scale(0.4, 0.4, &config);
        assert!(tension_only < 1.0 && tension_only > config.interjection_tension_min_scale());
        assert!(cooling_only < 1.0 && cooling_only > config.interjection_cooling_min_scale());
        assert!(both < tension_only && both < cooling_only);
        assert!(
            both > 0.0,
            "conservative min_scale must leave a recovery path"
        );
    }

    #[test]
    fn disabled_switches_do_not_scale() {
        let mut config = SilenceConfig::default();
        config.set_enabled_for_test(false);
        config.set_group_cooling_enabled_for_test(false);
        assert!((interjection_chance_scale(0.9, 0.9, &config) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn hash_allows_is_deterministic_and_respects_bounds() {
        assert!(hash_allows(1, 1, 100.0));
        assert!(!hash_allows(1, 1, 0.0));
        let a = hash_allows(641_996_763, 12, 40.0);
        let b = hash_allows(641_996_763, 12, 40.0);
        assert_eq!(a, b);
    }
}

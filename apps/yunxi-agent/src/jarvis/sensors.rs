// SPDX-License-Identifier: GPL-3.0-only
//! 服务器贾维斯世界传感器（完全脱离 QQ/OneBot）：
//! 1. 宿主机资源与 systemd 服务健康探针（diff-only，常态绝不刷屏）；
//! 2. HTTP/URL 可用性与延迟探针（状态翻转/恢复才触发）；
//! 3. 持久化定时提醒与开环日程调度器（无人说话时到期自主触发 `GoalDue`）。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};
use sysinfo::{Disks, System};
use yunxi_runtime::continuous::{HABIT_FEATURE_DIM, LocalWeatherSnapshot};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostMetrics {
    pub collected_at_ms: i64,
    pub cpu_percent: f32,
    pub mem_used_percent: f32,
    pub disk_max_used_percent: f32,
    pub load_avg_1m: f64,
    pub services: BTreeMap<String, String>,
}

impl Default for HostMetrics {
    fn default() -> Self {
        Self {
            collected_at_ms: 0,
            cpu_percent: 0.0,
            mem_used_percent: 0.0,
            disk_max_used_percent: 0.0,
            load_avg_1m: 0.0,
            services: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UrlWatchStatus {
    pub url: String,
    pub ok: bool,
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub last_checked_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderItem {
    #[serde(default)]
    pub room_id: Option<String>,
    pub id: String,
    pub title: String,
    pub due_at_ms: i64,
    pub created_at_ms: i64,
    pub fired: bool,
    pub fired_at_ms: Option<i64>,
}

/// 传感器产生的世界变化事件（只有真正越界/恢复/到期才生成）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldSignal {
    pub kind: String,
    pub summary: String,
    pub urgent: bool,
    pub occurred_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorThresholds {
    pub cpu_warn_percent: f32,
    pub mem_warn_percent: f32,
    pub disk_warn_percent: f32,
    pub url_slow_ms: u64,
}

impl Default for SensorThresholds {
    fn default() -> Self {
        Self {
            cpu_warn_percent: 90.0,
            mem_warn_percent: 88.0,
            disk_warn_percent: 88.0,
            url_slow_ms: 3_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HostAlertTracker {
    pub cpu_high: bool,
    pub mem_high: bool,
    pub disk_high: bool,
    pub service_states: BTreeMap<String, String>,
}

impl HostAlertTracker {
    /// 纯状态差分：仅在指标跨过告警门槛/恢复正常，或 systemd 服务状态发生变化时产出信号。
    pub fn evaluate_diff(
        &mut self,
        metrics: &HostMetrics,
        thresholds: &SensorThresholds,
    ) -> Vec<WorldSignal> {
        let mut signals = Vec::new();
        let now_ms = metrics.collected_at_ms;

        let cpu_now = metrics.cpu_percent >= thresholds.cpu_warn_percent;
        if cpu_now != self.cpu_high {
            self.cpu_high = cpu_now;
            let summary = if cpu_now {
                format!(
                    "宿主机 CPU 告警：当前使用率 {:.1}%（超过阈值 {:.0}%）",
                    metrics.cpu_percent, thresholds.cpu_warn_percent
                )
            } else {
                format!("宿主机 CPU 已恢复正常：当前 {:.1}%", metrics.cpu_percent)
            };
            signals.push(WorldSignal {
                kind: "host_cpu".into(),
                summary,
                urgent: cpu_now,
                occurred_at_ms: now_ms,
            });
        }

        let mem_now = metrics.mem_used_percent >= thresholds.mem_warn_percent;
        if mem_now != self.mem_high {
            self.mem_high = mem_now;
            let summary = if mem_now {
                format!(
                    "宿主机内存告警：当前占用 {:.1}%（超过阈值 {:.0}%）",
                    metrics.mem_used_percent, thresholds.mem_warn_percent
                )
            } else {
                format!(
                    "宿主机内存已恢复正常：当前 {:.1}%",
                    metrics.mem_used_percent
                )
            };
            signals.push(WorldSignal {
                kind: "host_mem".into(),
                summary,
                urgent: mem_now,
                occurred_at_ms: now_ms,
            });
        }

        let disk_now = metrics.disk_max_used_percent >= thresholds.disk_warn_percent;
        if disk_now != self.disk_high {
            self.disk_high = disk_now;
            let summary = if disk_now {
                format!(
                    "宿主机磁盘告警：最高分区占用 {:.1}%（超过阈值 {:.0}%）",
                    metrics.disk_max_used_percent, thresholds.disk_warn_percent
                )
            } else {
                format!(
                    "宿主机磁盘空间已恢复正常：最高分区 {:.1}%",
                    metrics.disk_max_used_percent
                )
            };
            signals.push(WorldSignal {
                kind: "host_disk".into(),
                summary,
                urgent: disk_now,
                occurred_at_ms: now_ms,
            });
        }

        for (unit, state) in &metrics.services {
            let prev = self.service_states.get(unit).cloned();
            if prev.as_deref() != Some(state.as_str()) {
                let is_healthy = state == "active";
                let first_and_healthy = prev.is_none() && is_healthy;
                self.service_states.insert(unit.clone(), state.clone());
                if !first_and_healthy {
                    let summary = if is_healthy {
                        format!("系统服务 {unit} 已恢复运行（active）")
                    } else {
                        format!(
                            "系统服务异常：{unit} 状态变为 {state}（原状态：{}）",
                            prev.as_deref().unwrap_or("unknown")
                        )
                    };
                    signals.push(WorldSignal {
                        kind: "systemd_unit".into(),
                        summary,
                        urgent: !is_healthy,
                        occurred_at_ms: now_ms,
                    });
                }
            }
        }

        signals
    }
}

/// 宿主机实时指标采样（跨平台安全；Linux 上同时查询指定的 systemd unit）。
pub async fn collect_host_metrics(watch_services: &[String], now_ms: i64) -> HostMetrics {
    let (cpu_percent, mem_used_percent) = match System::new() {
        Ok(mut sys) => {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            let cpu = sys.global_cpu_usage();
            let total_mem = sys.total_memory().max(1) as f64;
            let used_mem = sys.used_memory() as f64;
            let mem = ((used_mem / total_mem) * 100.0).clamp(0.0, 100.0) as f32;
            (cpu, mem)
        }
        Err(_) => (0.0, 0.0),
    };
    let load_avg_1m = System::load_average().map(|l| l.one).unwrap_or(0.0);

    let mut disk_max_used_percent: f32 = 0.0;
    if let Ok(disks) = Disks::new_with_refreshed_list() {
        for disk in &disks {
            let total = disk.total_space();
            if total == 0 {
                continue;
            }
            let avail = disk.available_space();
            let used_pct = (((total.saturating_sub(avail)) as f64 / (total as f64)) * 100.0)
                .clamp(0.0, 100.0) as f32;
            if used_pct > disk_max_used_percent {
                disk_max_used_percent = used_pct;
            }
        }
    }

    let mut services = BTreeMap::new();
    for unit in watch_services {
        let status = probe_systemd_unit(unit).await;
        services.insert(unit.clone(), status);
    }

    HostMetrics {
        collected_at_ms: now_ms,
        cpu_percent,
        mem_used_percent,
        disk_max_used_percent,
        load_avg_1m,
        services,
    }
}

async fn probe_systemd_unit(unit: &str) -> String {
    if !cfg!(target_os = "linux") {
        return "unsupported-os".into();
    }
    let out = tokio::process::Command::new("systemctl")
        .arg("is-active")
        .arg(unit)
        .output()
        .await;
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                if o.status.success() {
                    "active".into()
                } else {
                    "inactive".into()
                }
            } else {
                s
            }
        }
        Err(_) => "unavailable".into(),
    }
}

/// 异步探测所有监控 URL，并只对状态变化（DOWN / 恢复）产出差分信号。
pub async fn probe_urls_with_diff(
    client: &reqwest::Client,
    urls: &[String],
    prev_statuses: &mut BTreeMap<String, UrlWatchStatus>,
    thresholds: &SensorThresholds,
    now_ms: i64,
) -> Vec<WorldSignal> {
    let mut signals = Vec::new();
    for url in urls {
        let t0 = Instant::now();
        let resp = client.get(url).timeout(Duration::from_secs(5)).send().await;
        let latency_ms = t0.elapsed().as_millis() as u64;
        let new_status = match resp {
            Ok(r) => {
                let code = r.status().as_u16();
                let ok = r.status().is_success() || r.status().is_redirection();
                UrlWatchStatus {
                    url: url.clone(),
                    ok,
                    status_code: Some(code),
                    latency_ms,
                    error: (!ok).then(|| format!("HTTP {code}")),
                    last_checked_ms: now_ms,
                }
            }
            Err(e) => UrlWatchStatus {
                url: url.clone(),
                ok: false,
                status_code: None,
                latency_ms,
                error: Some(e.to_string()),
                last_checked_ms: now_ms,
            },
        };

        let prev = prev_statuses.get(url);
        let state_changed = match prev {
            None => !new_status.ok,
            Some(old) => old.ok != new_status.ok,
        };
        if state_changed {
            let summary = if new_status.ok {
                format!(
                    "网站探活恢复：{url} 已恢复访问（HTTP {}，{}ms）",
                    new_status.status_code.unwrap_or(200),
                    new_status.latency_ms
                )
            } else {
                format!(
                    "网站探活告警：{url} 无法访问（{}，耗时 {}ms）",
                    new_status.error.as_deref().unwrap_or("unknown"),
                    new_status.latency_ms
                )
            };
            signals.push(WorldSignal {
                kind: "url_watch".into(),
                summary,
                urgent: !new_status.ok,
                occurred_at_ms: now_ms,
            });
        } else if new_status.ok
            && new_status.latency_ms >= thresholds.url_slow_ms
            && prev.is_none_or(|p| p.latency_ms < thresholds.url_slow_ms)
        {
            signals.push(WorldSignal {
                kind: "url_slow".into(),
                summary: format!(
                    "网站响应变慢：{url} 延迟 {}ms（阈值 {}ms）",
                    new_status.latency_ms, thresholds.url_slow_ms
                ),
                urgent: false,
                occurred_at_ms: now_ms,
            });
        }
        prev_statuses.insert(url.clone(), new_status);
    }
    signals
}

/// 持久化定时提醒存储（支持在无人对话时由后台 tick 自主触发）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReminderStore {
    pub items: Vec<ReminderItem>,
    next_seq: u64,
}

impl ReminderStore {
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp, data)?;
        std::fs::rename(tmp, path)
    }

    pub fn add(&mut self, title: String, due_at_ms: i64, now_ms: i64) -> ReminderItem {
        self.next_seq += 1;
        let item = ReminderItem {
            room_id: None,
            id: format!("rem-{}-{}", now_ms, self.next_seq),
            title,
            due_at_ms,
            created_at_ms: now_ms,
            fired: false,
            fired_at_ms: None,
        };
        self.items.push(item.clone());
        item
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|r| r.id != id);
        self.items.len() != before
    }

    /// 扫描已到期但尚未触发的提醒，标记为已触发并返回 `WorldSignal`。
    pub fn drain_due(&mut self, now_ms: i64) -> Vec<WorldSignal> {
        let mut due = Vec::new();
        for item in &mut self.items {
            if !item.fired && item.due_at_ms <= now_ms {
                item.fired = true;
                item.fired_at_ms = Some(now_ms);
                due.push(WorldSignal {
                    kind: "reminder_due".into(),
                    summary: format!("定时提醒到期：{}", item.title),
                    urgent: true,
                    occurred_at_ms: now_ms,
                });
            }
        }
        due
    }
}

/// 将服务器世界传感器实时快照编码为 16 维 `INTACT-JEPA` 观测向量。
pub fn encode_world_observation(
    host: &HostMetrics,
    urls: &BTreeMap<String, UrlWatchStatus>,
    pending_reminders: usize,
    active_alerts: usize,
    owner_recently_active: bool,
) -> [f32; HABIT_FEATURE_DIM] {
    let any_url_down = urls.values().any(|u| !u.ok);
    let any_svc_down = host
        .services
        .values()
        .any(|s| s != "active" && s != "unsupported-os");
    let max_resource = (host.cpu_percent / 100.0)
        .max(host.mem_used_percent / 100.0)
        .max(host.disk_max_used_percent / 100.0)
        .clamp(0.0, 1.5);
    let has_anomaly = any_url_down || any_svc_down || active_alerts > 0 || max_resource > 0.85;

    [
        0.0,                                           // is_group
        1.0,                                           // is_owner_console_dm
        (active_alerts as f32 / 5.0).clamp(0.0, 2.0),  // alert_density
        max_resource,                                  // resource_pressure
        if has_anomaly { 1.0 } else { 0.0 },           // urgent_or_question
        if pending_reminders > 0 { 1.0 } else { 0.0 }, // open_loop_context
        if any_url_down || any_svc_down {
            1.0
        } else {
            0.0
        }, // monitored_target_cue
        if !has_anomaly && !owner_recently_active {
            1.0
        } else {
            0.0
        }, // idle_quiet
        0.0,                                           // cheer
        if max_resource > 0.65 && !has_anomaly {
            1.0
        } else {
            0.0
        }, // transient_spike
        if owner_recently_active { 1.0 } else { 0.0 }, // continuity
        1.0,                                           // owner_closeness
        (1.0 - max_resource * 0.5).clamp(0.2, 1.0),    // system_energy
        0.0,                                           // quiet_hours
        if any_svc_down { 1.0 } else { 0.0 },          // svc_fault
        ((host.load_avg_1m as f32) / 4.0).clamp(0.0, 3.0), // load_normalized
    ]
}

/// 成都新都区实时气象查询（Open-Meteo 免密钥公共接口，离线/超时自动静默降级）。
pub async fn fetch_chengdu_weather(
    client: &reqwest::Client,
    now_ms: i64,
) -> Option<LocalWeatherSnapshot> {
    const URL: &str = "https://api.open-meteo.com/v1/forecast?latitude=30.823&longitude=104.159&current=temperature_2m,relative_humidity_2m,apparent_temperature,precipitation,rain,weather_code,cloud_cover,wind_speed_10m,is_day&timezone=Asia%2FShanghai";
    let resp = client
        .get(URL)
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    let cur = body.get("current")?;
    let temperature_c = cur.get("temperature_2m")?.as_f64()?;
    let apparent_temp_c = cur
        .get("apparent_temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(temperature_c);
    let humidity_pct = cur
        .get("relative_humidity_2m")
        .and_then(|v| v.as_f64())
        .unwrap_or(65.0);
    let precipitation_mm = cur
        .get("precipitation")
        .and_then(|v| v.as_f64())
        .or_else(|| cur.get("rain").and_then(|v| v.as_f64()))
        .unwrap_or(0.0);
    let cloud_cover_pct = cur
        .get("cloud_cover")
        .and_then(|v| v.as_f64())
        .unwrap_or(40.0);
    let wind_speed_kmh = cur
        .get("wind_speed_10m")
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let weather_code = cur
        .get("weather_code")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u16;
    let is_day = cur
        .get("is_day")
        .and_then(|v| v.as_u64())
        .map(|n| n != 0)
        .unwrap_or(true);
    let summary = format_wmo_weather_zh(weather_code, temperature_c, precipitation_mm);
    Some(LocalWeatherSnapshot {
        location: "成都新都".into(),
        fetched_at_ms: now_ms,
        temperature_c,
        apparent_temp_c,
        humidity_pct,
        precipitation_mm,
        cloud_cover_pct,
        wind_speed_kmh,
        weather_code,
        is_day,
        summary,
    })
}

pub fn format_wmo_weather_zh(code: u16, temp_c: f64, rain_mm: f64) -> String {
    let sky = match code {
        0 => "晴朗",
        1 => "大部晴朗",
        2 => "多云",
        3 => "阴天",
        45 | 48 => "有雾",
        51..=57 => "毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        66..=67 => "冻雨",
        71..=77 => "降雪",
        80..=82 => "阵雨",
        95..=99 => "雷阵雨",
        _ if rain_mm >= 0.5 => "有雨",
        _ => "多云",
    };
    if rain_mm >= 0.3 {
        format!("{sky}，{:.1}°C（降水 {:.1}mm）", temp_c, rain_mm)
    } else {
        format!("{sky}，{:.1}°C", temp_c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_alert_tracker_emits_only_on_state_transitions() {
        let mut tracker = HostAlertTracker::default();
        let th = SensorThresholds::default();
        let normal = HostMetrics {
            collected_at_ms: 1_000,
            cpu_percent: 20.0,
            mem_used_percent: 40.0,
            disk_max_used_percent: 50.0,
            load_avg_1m: 0.4,
            services: BTreeMap::from([("kovi-bot".into(), "active".into())]),
        };
        assert!(tracker.evaluate_diff(&normal, &th).is_empty());

        // 稳态重复采集绝不刷屏
        assert!(tracker.evaluate_diff(&normal, &th).is_empty());

        // 内存越界 + 服务故障 → 触发 2 条告警
        let mut bad = normal.clone();
        bad.collected_at_ms = 2_000;
        bad.mem_used_percent = 94.0;
        bad.services.insert("kovi-bot".into(), "failed".into());
        let alerts = tracker.evaluate_diff(&bad, &th);
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().all(|a| a.urgent));

        // 持续异常期间不重复刷屏
        bad.collected_at_ms = 3_000;
        assert!(tracker.evaluate_diff(&bad, &th).is_empty());

        // 恢复正常 → 触发 2 条恢复通知（urgent = false）
        let mut recovered = normal;
        recovered.collected_at_ms = 4_000;
        let rec = tracker.evaluate_diff(&recovered, &th);
        assert_eq!(rec.len(), 2);
        assert!(rec.iter().all(|a| !a.urgent));
    }

    #[test]
    fn reminder_store_fires_once_at_due_time() {
        let mut store = ReminderStore::default();
        let r = store.add("核对数据库备份".into(), 10_000, 1_000);
        assert!(store.drain_due(9_999).is_empty());
        let fired = store.drain_due(10_000);
        assert_eq!(fired.len(), 1);
        assert!(fired[0].summary.contains("核对数据库备份"));
        assert!(store.drain_due(20_000).is_empty());
        assert!(store.remove(&r.id));
        assert!(store.items.is_empty());
    }

    #[test]
    fn wmo_weather_summary_formats_cleanly() {
        assert_eq!(format_wmo_weather_zh(0, 18.4, 0.0), "晴朗，18.4°C");
        assert!(format_wmo_weather_zh(61, 12.6, 1.4).contains("小雨"));
    }
}

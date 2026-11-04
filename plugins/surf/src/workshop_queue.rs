// SPDX-License-Identifier: GPL-3.0-only
//! 工坊任务队列：bot 侧只负责把「自我改进目标」写成 JSON 文件，worker 负责
//! 串行执行。队列目录默认在服务器的 `workshop/queue`，可用
//! `KOVI_WORKSHOP_QUEUE` 覆盖。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub(crate) const DEFAULT_QUEUE_DIR: &str = "/home/ubuntu/kovi-bot/workshop/queue";
const MAX_QUEUED: usize = 2;
const COOLDOWN_MS: u64 = 10 * 60 * 1000;
const MAX_GOAL_CHARS: usize = 4000;
const MAX_ACCEPTANCE_CHARS: usize = 2000;
const MAX_REASON_CHARS: usize = 2000;

pub(crate) struct Proposal<'a> {
    pub goal: &'a str,
    pub acceptance: &'a str,
    pub reason: &'a str,
    pub source: &'a str,
}

pub(crate) fn queue_dir() -> PathBuf {
    std::env::var("KOVI_WORKSHOP_QUEUE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_QUEUE_DIR))
}

#[cfg(test)]
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn read_json(path: &Path) -> Option<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn queue_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
}

/// 写入一个任务，返回 `{task_id,status,queued}`。
pub(crate) fn enqueue(dir: &Path, proposal: &Proposal<'_>, at_ms: u64) -> Result<Value, String> {
    let goal = proposal.goal.trim();
    let acceptance = proposal.acceptance.trim();
    let reason = proposal.reason.trim();
    if goal.chars().count() < 8 {
        return Err("goal 太短：写清要修的具体行为与期望".into());
    }
    if goal.chars().count() > MAX_GOAL_CHARS {
        return Err(format!("goal 超过 {MAX_GOAL_CHARS} 字"));
    }
    if acceptance.chars().count() > MAX_ACCEPTANCE_CHARS {
        return Err(format!("acceptance 超过 {MAX_ACCEPTANCE_CHARS} 字"));
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(format!("reason 超过 {MAX_REASON_CHARS} 字"));
    }
    fs::create_dir_all(dir).map_err(|error| format!("创建队列目录失败: {error}"))?;

    let mut queued = 0usize;
    let mut recent_same_source = false;
    for path in queue_files(dir) {
        queued += 1;
        if let Some(task) = read_json(&path) {
            let source = task.get("source").and_then(Value::as_str).unwrap_or("");
            let created = task
                .get("created_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if source == proposal.source && at_ms.saturating_sub(created) < COOLDOWN_MS {
                recent_same_source = true;
            }
        }
    }
    if queued >= MAX_QUEUED {
        return Err(format!("工坊队列已有 {queued} 个任务，先等当前任务跑完"));
    }
    if recent_same_source {
        return Err("同一会话 10 分钟内只能提交一个工坊任务".into());
    }

    let id = format!("{at_ms}-{}", uuid::Uuid::new_v4().simple());
    let record = json!({
        "id": id,
        "created_at_ms": at_ms,
        "goal": goal,
        "acceptance": acceptance,
        "reason": reason,
        "source": proposal.source,
    });
    let tmp = dir.join(format!(".{id}.tmp"));
    let final_path = dir.join(format!("{id}.json"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|error| format!("创建任务文件失败: {error}"))?;
    file.write_all(
        serde_json::to_string_pretty(&record)
            .map_err(|error| format!("序列化任务失败: {error}"))?
            .as_bytes(),
    )
    .map_err(|error| format!("写任务失败: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("同步任务失败: {error}"))?;
    drop(file);
    fs::rename(&tmp, &final_path).map_err(|error| format!("提交任务失败: {error}"))?;
    Ok(json!({"task_id": id, "status": "queued", "queued": queued + 1}))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 查询一个任务；不传 id 时返回队列计数与最近完成的任务。
pub(crate) fn status(dir: &Path, task_id: Option<&str>) -> Result<Value, String> {
    if let Some(id) = task_id.map(str::trim).filter(|id| !id.is_empty()) {
        if !valid_id(id) {
            return Err("taskId 格式无效".into());
        }
        for (sub, state) in [
            ("", "queued"),
            ("running", "running"),
            ("done", "done"),
            ("failed", "failed"),
        ] {
            let path = if sub.is_empty() {
                dir.join(format!("{id}.json"))
            } else {
                dir.join(sub).join(format!("{id}.json"))
            };
            if let Some(mut task) = read_json(&path) {
                if let Some(object) = task.as_object_mut() {
                    object.insert("status".into(), Value::String(state.into()));
                    object.insert("dir".into(), Value::String(sub.into()));
                }
                return Ok(task);
            }
        }
        return Err("任务不存在".into());
    }

    let mut counts = serde_json::Map::new();
    let mut recent: Vec<Value> = Vec::new();
    for (sub, state) in [
        ("", "queued"),
        ("running", "running"),
        ("done", "done"),
        ("failed", "failed"),
    ] {
        let files = if sub.is_empty() {
            queue_files(dir)
        } else {
            queue_files(&dir.join(sub))
        };
        counts.insert(state.into(), json!(files.len()));
        if sub == "done" || sub == "failed" {
            for path in files.iter().rev().take(5) {
                if let Some(task) = read_json(path) {
                    let id = task.get("id").and_then(Value::as_str).unwrap_or("");
                    recent.push(json!({
                        "task_id": id,
                        "status": state,
                        "finished_at_ms": task.get("finished_at_ms").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    recent.sort_by_key(|value| {
        value
            .get("finished_at_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    });
    recent.reverse();
    recent.truncate(5);
    Ok(json!({"counts": counts, "recent": recent}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "kovi-workshop-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ))
    }

    fn proposal<'a>(goal: &'a str, source: &'a str) -> Proposal<'a> {
        Proposal {
            goal,
            acceptance: "cargo test -p surf workshop_queue",
            reason: "test",
            source,
        }
    }

    #[test]
    fn enqueue_writes_one_task_and_reports_queued() {
        let dir = temp_dir("enqueue");
        let value = enqueue(
            &dir,
            &proposal("修复一个可复现的自我改进问题", "private:1"),
            1_000,
        )
        .expect("enqueue");
        assert_eq!(value["status"], "queued");
        assert_eq!(value["queued"], 1);
        let id = value["task_id"].as_str().expect("task id");
        assert!(dir.join(format!("{id}.json")).is_file());
        assert_eq!(status(&dir, Some(id)).expect("status")["status"], "queued");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_source_cooldown_and_queue_limit_are_enforced() {
        let dir = temp_dir("limits");
        enqueue(
            &dir,
            &proposal("第一个可复现的自我改进问题", "private:1"),
            1_000,
        )
        .expect("first");
        let error = enqueue(
            &dir,
            &proposal("第二个可复现的自我改进问题", "private:1"),
            2_000,
        )
        .expect_err("cooldown");
        assert!(error.contains("10 分钟"));
        enqueue(
            &dir,
            &proposal("另一个会话的可复现问题", "private:2"),
            2_000,
        )
        .expect("second source");
        let error = enqueue(
            &dir,
            &proposal("第三个可复现的自我改进问题", "private:3"),
            3_000,
        )
        .expect_err("limit");
        assert!(error.contains("队列已有"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_without_id_summarizes_counts() {
        let dir = temp_dir("status");
        enqueue(
            &dir,
            &proposal("修复一个可复现的自我改进问题", "private:1"),
            1_000,
        )
        .expect("enqueue");
        let value = status(&dir, None).expect("status");
        assert_eq!(value["counts"]["queued"], 1);
        assert_eq!(value["counts"]["running"], 0);
        let _ = fs::remove_dir_all(&dir);
    }
}

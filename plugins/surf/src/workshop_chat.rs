// SPDX-License-Identifier: GPL-3.0-only
//! 主人私聊里的编码会话：打开项目、在后台跑编码 agent、轮询结果。
//!
//! 这里只做路径/进程/日志，不直接改文件；真正的读/写/测试由
//! `workshop/agent.py` 在独立工作区里完成。队列/定时器不再是触发源。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const SELF_WORKSPACE: &str = "/home/ubuntu/kovi-bot/workshop/chat/self";
const SOURCE_REPO: &str = "/home/ubuntu/kovi-bot/source.git";
const JOBS_DIR: &str = "/home/ubuntu/kovi-bot/workshop/chat-jobs";
const CODE_SCRIPT: &str = "/home/ubuntu/kovi-bot/scripts/workshop/chat-code.sh";
const DEFAULT_ROOTS: &[&str] = &[
    "/home/ubuntu/kovi-bot",
    "/home/ubuntu/projects",
    "/home/ubuntu/work",
];

pub(crate) struct Session {
    pub root: PathBuf,
    pub self_project: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn roots() -> Vec<PathBuf> {
    let raw = std::env::var("KOVI_WORKSHOP_ROOTS").unwrap_or_else(|_| DEFAULT_ROOTS.join(":"));
    raw.split(':')
        .filter(|part| !part.trim().is_empty())
        .filter_map(|part| fs::canonicalize(part.trim()).ok())
        .collect()
}

fn self_workspace() -> Result<PathBuf, String> {
    let root = PathBuf::from(SELF_WORKSPACE);
    if root.join(".git").is_dir() {
        return Ok(root);
    }
    let parent = root
        .parent()
        .ok_or_else(|| "self 工作区路径无效".to_string())?;
    fs::create_dir_all(parent).map_err(|error| format!("创建工作区目录失败: {error}"))?;
    let source = Path::new(SOURCE_REPO);
    if !source.is_dir() {
        return Err(format!("缺少源码镜像 {SOURCE_REPO}"));
    }
    let status = Command::new("git")
        .arg("clone")
        .arg("--quiet")
        .arg(source)
        .arg(&root)
        .status()
        .map_err(|error| format!("启动 git clone 失败: {error}"))?;
    if !status.success() {
        return Err("git clone 自己的源码失败".into());
    }
    for (key, value) in [
        ("user.name", "yunxi-chat"),
        ("user.email", "chat@kovi.local"),
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["config", key, value])
            .status()
            .map_err(|error| format!("配置 git 失败: {error}"))?;
        if !status.success() {
            return Err("配置 git 失败".into());
        }
    }
    let status = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["checkout", "-q", "-b", "chat"])
        .status()
        .map_err(|error| format!("创建 chat 分支失败: {error}"))?;
    if !status.success() {
        return Err("创建 chat 分支失败（工作区可能已存在分支）".into());
    }
    Ok(root)
}

fn resolve_path(input: &str) -> Result<(PathBuf, bool), String> {
    let trimmed = input.trim();
    if trimmed == "self" || trimmed == SELF_WORKSPACE {
        return self_workspace().map(|root| (root, true));
    }
    let candidate = if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        Path::new("/home/ubuntu/projects").join(trimmed)
    };
    let canonical = fs::canonicalize(&candidate)
        .map_err(|error| format!("项目路径不存在或不可访问: {error}"))?;
    if !canonical.is_dir() {
        return Err("项目路径不是目录".into());
    }
    if !roots().iter().any(|root| canonical.starts_with(root)) {
        return Err(format!(
            "项目必须在 KOVI_WORKSHOP_ROOTS 内（默认 {DEFAULT_ROOTS:?}）"
        ));
    }
    Ok((canonical, false))
}

pub(crate) fn resolve_project(input: &str, previous: Option<&str>) -> Result<Session, String> {
    let requested = if input.trim().is_empty() {
        previous.unwrap_or("self")
    } else {
        input
    };
    let (root, self_project) = resolve_path(requested)?;
    Ok(Session { root, self_project })
}

fn tail(path: &Path, limit: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(limit);
    String::from_utf8_lossy(&bytes[start..]).to_string()
}

pub(crate) fn job_status(job_id: &str) -> Result<Value, String> {
    if job_id.is_empty()
        || job_id.len() > 96
        || !job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("jobId 格式无效".into());
    }
    let dir = Path::new(JOBS_DIR).join(job_id);
    let job_path = dir.join("job.json");
    let job = fs::read_to_string(&job_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .ok_or_else(|| "任务不存在".to_string())?;
    let log = dir.join("agent.log");
    let output = tail(&log, 24_000);
    let exit_path = dir.join("exit");
    let (status, exit_code) = if let Ok(text) = fs::read_to_string(&exit_path) {
        let code = text.trim().parse::<i32>().unwrap_or(-1);
        (if code == 0 { "done" } else { "failed" }, Some(code))
    } else {
        let pid = job.get("pid").and_then(Value::as_u64).unwrap_or(0);
        if pid > 0 && Path::new("/proc").join(pid.to_string()).exists() {
            ("running", None)
        } else {
            ("lost", None)
        }
    };
    Ok(json!({
        "job_id": job_id,
        "status": status,
        "exit_code": exit_code,
        "project": job.get("workspace").cloned().unwrap_or(Value::Null),
        "mode": job.get("mode").cloned().unwrap_or(Value::Null),
        "log": log.to_string_lossy(),
        "output": output,
    }))
}

pub(crate) fn start_job(session: &Session, mode: &str, instruction: &str) -> Result<Value, String> {
    if !matches!(mode, "plan" | "apply" | "deploy") {
        return Err("mode 必须是 plan/apply/deploy".into());
    }
    if mode == "deploy" && !session.self_project {
        return Err("deploy 模式只用于 kovi-bot 自己的源码；其他项目请用 apply".into());
    }
    if !Path::new(CODE_SCRIPT).is_file() {
        return Err(format!("缺少 {CODE_SCRIPT}"));
    }
    let job_id = format!("{}-{}", now_ms(), uuid::Uuid::new_v4().simple());
    let dir = Path::new(JOBS_DIR).join(&job_id);
    fs::create_dir_all(&dir).map_err(|error| format!("创建任务目录失败: {error}"))?;
    let instruction_path = dir.join("instruction.txt");
    let mut instruction_file = File::create(&instruction_path)
        .map_err(|error| format!("创建 instruction 失败: {error}"))?;
    instruction_file
        .write_all(instruction.as_bytes())
        .map_err(|error| format!("写 instruction 失败: {error}"))?;
    drop(instruction_file);

    let log = dir.join("agent.log");
    let log_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&log)
        .map_err(|error| format!("创建日志失败: {error}"))?;
    let stderr = log_file
        .try_clone()
        .map_err(|error| format!("复制日志句柄失败: {error}"))?;
    let child = Command::new(CODE_SCRIPT)
        .arg(&session.root)
        .arg(mode)
        .arg(&instruction_path)
        .arg(&dir)
        .current_dir(&session.root)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", "/home/ubuntu")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| format!("启动编码 agent 失败: {error}"))?;
    let pid = child.id();
    let record = json!({
        "job_id": job_id,
        "workspace": session.root.to_string_lossy(),
        "mode": mode,
        "pid": pid,
        "started_at_ms": now_ms(),
        "log": log.to_string_lossy(),
    });
    fs::write(
        dir.join("job.json"),
        serde_json::to_string_pretty(&record).map_err(|error| format!("写任务失败: {error}"))?,
    )
    .map_err(|error| format!("写任务失败: {error}"))?;
    // 子进程自己会写 exit；这里只把句柄交出去，不等待。
    drop(child);
    Ok(json!({
        "job_id": job_id,
        "status": "started",
        "project": session.root.to_string_lossy(),
        "self_project": session.self_project,
        "mode": mode,
        "message": "后台编码已开始；用 workshop_job 轮询，不要重复启动。",
    }))
}

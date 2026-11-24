// SPDX-License-Identifier: GPL-3.0-only
//! 抖音续火花的宿主侧：sidecar 的 HTTP 客户端 + 当天文案。
//!
//! sidecar（`tools/douyin-spark-agent`，Python + Playwright）只监听回环
//! 地址，负责登录态、找会话、点发送；这边只管「发什么、什么时候发、失败
//! 了怎么办」。
//!
//! 文案优先让模型写：一条一条按目标写，比「同一句话发给所有人」更像真人。
//! 模型不可用（或没按工具调用返回）时回落到模板池——续火花是每天都要发生
//! 的事，不能因为模型临时挂了就断。

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use surf::spark::{
    MAX_TARGETS, SparkFriend, SparkFuture, SparkLoginQr, SparkLoginState, SparkMessage,
    SparkPlanHint, SparkProvider, SparkSendReport, SparkStatus, render_template, sanitize_text,
};

use crate::config::DouyinSparkConfig;
use crate::host::llm::{complete_chat_vision, is_model_error_response, with_purpose};

/// 模型调用的用途标签（后台看用量时按这个归因）。
const SPARK_PURPOSE: &str = "douyin_spark_text";
/// 一句话的 token 预算：够写两条短句，不够模型长篇大论。
const SPARK_MAX_TOKENS: u32 = 400;
/// 模型没给文案时的兜底。`{name}` 会被替换成会话名。
const FALLBACK_TEMPLATES: &[&str] = &[
    "{name}，今天也在忙吗？",
    "{name}，来冒个泡～",
    "{name}，最近怎么样？",
];
/// 连兜底都想不出来（名字全是控制字符之类）时的最后一句。
const LAST_RESORT_TEXT: &str = "在吗？";

/// 安装 sidecar 客户端。配置没开或客户端建不起来时保持未安装，
/// 工具会返回「未配置」而不是假装调用过。
pub(crate) fn install() {
    let cfg = crate::config::get().douyin_spark().clone();
    if !cfg.enabled() {
        return;
    }
    let base = cfg.agent_base().to_string();
    if base.is_empty() {
        tracing::warn!("抖音续火花未安装：[douyin_spark].agent_url 为空");
        return;
    }
    let client = match reqwest::Client::builder()
        .timeout(cfg.request_timeout())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!("抖音续火花未安装：HTTP 客户端创建失败: {error}");
            return;
        }
    };
    let token = resolve_token(cfg.token_env(), cfg.token_file());
    if token.is_none() {
        tracing::warn!(
            "抖音续火花已安装，但没有读到 token（{} / {}）：每天的续火花会失败",
            cfg.token_env(),
            cfg.token_file()
        );
    }
    if cfg.targets().is_empty() {
        tracing::warn!("抖音续火花已启用，但 [douyin_spark].targets 为空：只为空列表扫描");
    }
    // 名单与时刻不在这里冻结：`scheduled_tasks` 能改它们，管理后台也会改配置，
    // 冻结在安装时会让工具/状态看到旧值。HostSpark 每次现读配置。
    let provider = HostSpark {
        base,
        token,
        client,
    };
    if surf::spark::install(Arc::new(provider)) {
        tracing::info!("抖音续火花后端已安装");
    }
}

/// token 解析：环境变量优先，其次文件；文件路径为空时回退到
/// `$HOME/.douyin-spark-agent/api-token`。
fn resolve_token(env_name: &str, file: &str) -> Option<String> {
    if !env_name.trim().is_empty()
        && let Ok(value) = std::env::var(env_name.trim())
    {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    let path = if file.trim().is_empty() {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".douyin-spark-agent/api-token"))
    } else {
        Some(PathBuf::from(file.trim()))
    }?;
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

struct HostSpark {
    base: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl HostSpark {
    async fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let token = self.token.as_deref().ok_or_else(|| {
            "抖音 sidecar token 未配置（[douyin_spark].token_env / token_file）".to_string()
        })?;
        let url = format!("{}{}", self.base, path);
        let response = self
            .client
            .post(&url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|error| format!("请求 {url} 失败：{error}"))?;
        let status = response.status();
        let value: Value = response
            .json()
            .await
            .map_err(|error| format!("解析 {url} 响应失败：{error}"))?;
        if !status.is_success() {
            let detail = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("sidecar 返回非 2xx");
            return Err(format!("抖音 sidecar 返回 {status}：{detail}"));
        }
        Ok(value)
    }
}

impl SparkProvider for HostSpark {
    fn status<'a>(&'a self, targets: &'a [String]) -> SparkFuture<'a, SparkStatus> {
        Box::pin(async move {
            let body = json!({ "targets": targets });
            let value = self.post("/status", &body).await?;
            serde_json::from_value::<SparkStatus>(value)
                .map_err(|error| format!("解析抖音 sidecar 状态失败：{error}"))
        })
    }

    fn send<'a>(&'a self, messages: &'a [SparkMessage]) -> SparkFuture<'a, SparkSendReport> {
        Box::pin(async move {
            if messages.is_empty() {
                return Err("没有可发送的目标（[douyin_spark].targets 为空）".to_string());
            }
            if messages.len() > MAX_TARGETS {
                return Err(format!(
                    "一次最多发 {MAX_TARGETS} 条，收到 {}",
                    messages.len()
                ));
            }
            let body = json!({ "messages": messages });
            let value = self.post("/send", &body).await?;
            serde_json::from_value::<SparkSendReport>(value)
                .map_err(|error| format!("解析抖音 sidecar 发送结果失败：{error}"))
        })
    }

    fn targets(&self) -> Vec<String> {
        crate::config::get().douyin_spark().targets()
    }

    fn plan_hint(&self) -> SparkPlanHint {
        let config = crate::config::get();
        let cfg = config.douyin_spark();
        let (_, _, hhmm) = cfg.send_time();
        SparkPlanHint {
            hhmm,
            jitter_minutes: cfg.jitter_minutes(),
            catch_up_ms: cfg.catch_up().as_millis() as i64,
        }
    }

    fn login_start<'a>(&'a self) -> SparkFuture<'a, SparkLoginQr> {
        Box::pin(async move {
            let value = self.post("/login/start", &json!({})).await?;
            serde_json::from_value::<SparkLoginQr>(value)
                .map_err(|error| format!("解析抖音二维码失败：{error}"))
        })
    }

    fn login_poll<'a>(&'a self, session_id: &'a str) -> SparkFuture<'a, SparkLoginState> {
        Box::pin(async move {
            let value = self
                .post("/login/poll", &json!({ "session_id": session_id }))
                .await?;
            let reply: LoginPollReply = serde_json::from_value(value)
                .map_err(|error| format!("解析抖音扫码进度失败：{error}"))?;
            Ok(reply.status)
        })
    }

    fn friends<'a>(&'a self) -> SparkFuture<'a, Vec<SparkFriend>> {
        Box::pin(async move {
            let value = self.post("/friends", &json!({})).await?;
            let reply: FriendsReply = serde_json::from_value(value)
                .map_err(|error| format!("解析抖音好友列表失败：{error}"))?;
            Ok(reply.friends)
        })
    }

    fn login_code<'a>(&'a self, session_id: &'a str, code: &'a str) -> SparkFuture<'a, ()> {
        Box::pin(async move {
            let body = json!({ "session_id": session_id, "code": code });
            self.post("/login/code", &body).await?;
            Ok(())
        })
    }
}

#[derive(serde::Deserialize)]
struct FriendsReply {
    #[serde(default)]
    friends: Vec<SparkFriend>,
}

#[derive(serde::Deserialize)]
struct LoginPollReply {
    #[serde(default)]
    status: SparkLoginState,
}

/// 组装这一轮要发的私信。模型写得出来就用模型的，写不出来用模板。
pub(crate) async fn compose_messages(
    cfg: &DouyinSparkConfig,
    targets: &[String],
    status: &SparkStatus,
    now: f64,
) -> Vec<SparkMessage> {
    if targets.is_empty() {
        return Vec::new();
    }
    if cfg.model_text()
        && let Some(messages) = model_messages(targets, status, now).await
    {
        return messages;
    }
    template_messages(cfg, targets, status, now)
}

/// 让模型逐目标写一句。返回 `None` 表示这次调用不可用（失败、没给工具调用、
/// 或者一条合法文案都没拿到）——调用方回落到模板。
async fn model_messages(
    targets: &[String],
    status: &SparkStatus,
    now: f64,
) -> Option<Vec<SparkMessage>> {
    let prompt = user_prompt(targets, status, now);
    let messages = vec![
        json!({"role": "system", "content": system_prompt()}),
        json!({"role": "user", "content": prompt}),
    ];
    let tool = submit_tool_spec();
    let payload = with_purpose(
        SPARK_PURPOSE,
        complete_chat_vision(
            messages,
            std::slice::from_ref(&tool),
            Some(SPARK_MAX_TOKENS),
        ),
    )
    .await;
    if is_model_error_response(&payload.content) {
        return None;
    }
    let call = payload.tool_calls.iter().find(|call| {
        call.name == "submit_spark_messages" || call.name.ends_with("submit_spark_messages")
    })?;
    let value = Value::Object(call.arguments.clone());
    let raw = value.get("messages")?.as_array()?;
    let mut out: Vec<SparkMessage> = Vec::new();
    for item in raw {
        let target = item
            .get("target")
            .and_then(Value::as_str)?
            .trim()
            .to_string();
        if !targets.iter().any(|known| known == &target) {
            continue;
        }
        let Some(text) = item.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Some(text) = sanitize_text(text) else {
            continue;
        };
        if out.iter().any(|existing| existing.target == target) {
            continue;
        }
        out.push(SparkMessage { target, text });
    }
    if out.is_empty() { None } else { Some(out) }
}

fn system_prompt() -> &'static str {
    "你在替主人给几个抖音好友发一条日常私信（平台把它叫「续火花」，但对方看到的\
     只是普通聊天，所以不要提「火花」两个字）。要求：像真人随手发的，一到两句，\
     二十字以内；不要营销腔、不要堆表情、不要署名、不要解释。\n\
     每个目标写一条，用 submit_spark_messages 提交；写不出来就用最普通的问候。"
}

fn user_prompt(targets: &[String], status: &SparkStatus, now: f64) -> String {
    let mut lines = vec![format!("今天 {}。目标：", surf::spark::local_date_key(now))];
    for target in targets {
        let state = status.targets.iter().find(|item| &item.target == target);
        match state {
            Some(item) => {
                let days = item.spark_days.unwrap_or(0);
                let extra = item.state.as_deref().unwrap_or("");
                if extra.is_empty() {
                    lines.push(format!("- {target}（火花 {days} 天）"));
                } else {
                    lines.push(format!("- {target}（火花 {days} 天，{extra}）"));
                }
            }
            None => lines.push(format!("- {target}（没读到火花数据）")),
        }
    }
    lines.join("\n")
}

fn submit_tool_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "submit_spark_messages",
            "description": "提交要发给每个好友的私信正文。每个目标一条。",
            "parameters": {
                "type": "object",
                "properties": {
                    "messages": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": {"type": "string", "description": "会话显示名，必须和给定的目标完全一致"},
                                "text": {"type": "string", "description": "发给这个人的一句话，20 字以内"}
                            },
                            "required": ["target", "text"]
                        }
                    }
                },
                "required": ["messages"]
            }
        }
    })
}

/// 模板兜底：逐目标渲染，模板池按日期轮换，同一天稳定。
fn template_messages(
    cfg: &DouyinSparkConfig,
    targets: &[String],
    status: &SparkStatus,
    now: f64,
) -> Vec<SparkMessage> {
    let own: Vec<String> = cfg.templates().to_vec();
    let pool: Vec<String> = if own.is_empty() {
        FALLBACK_TEMPLATES
            .iter()
            .map(|item| (*item).to_string())
            .collect()
    } else {
        own
    };
    let template = surf::spark::pick_template(&pool, now).unwrap_or(LAST_RESORT_TEXT);
    let mut out = Vec::new();
    for target in targets {
        let days = status
            .targets
            .iter()
            .find(|item| &item.target == target)
            .and_then(|item| item.spark_days);
        let rendered = render_template(template, target, days, now);
        let text = sanitize_text(&rendered).unwrap_or_else(|| LAST_RESORT_TEXT.to_string());
        out.push(SparkMessage {
            target: target.clone(),
            text,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use surf::spark::SparkTargetState;

    fn status_with(days: &[(&str, u32)]) -> SparkStatus {
        SparkStatus {
            logged_in: true,
            browser: Some("chromium".into()),
            targets: days
                .iter()
                .map(|(name, value)| SparkTargetState {
                    target: (*name).to_string(),
                    found: true,
                    spark_days: Some(*value),
                    state: None,
                })
                .collect(),
        }
    }

    fn now() -> f64 {
        1_796_000_000_000.0
    }

    fn config(raw: &str) -> DouyinSparkConfig {
        kovi::toml::from_str(raw).expect("测试配置应可解析")
    }

    #[test]
    fn template_fallback_renders_each_target_with_its_own_days() {
        let cfg = config(
            r#"
            targets = ["小明", "小红"]
            templates = ["{name}，火花 {days} 天啦"]
            "#,
        );
        let status = status_with(&[("小明", 58), ("小红", 12)]);
        let messages = template_messages(&cfg, &cfg.targets(), &status, now());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text, "小明，火花 58 天啦");
        assert_eq!(messages[1].text, "小红，火花 12 天啦");
    }

    #[test]
    fn template_fallback_uses_builtin_pool_when_config_is_empty() {
        let cfg = config(r#"targets = ["小明"]"#);
        let messages = template_messages(&cfg, &cfg.targets(), &status_with(&[]), now());
        assert_eq!(messages.len(), 1);
        assert!(messages[0].text.contains("小明"), "{}", messages[0].text);
    }

    #[test]
    fn user_prompt_lists_days_and_flags_missing_data() {
        let prompt = user_prompt(
            &["小明".into(), "小红".into()],
            &status_with(&[("小明", 58)]),
            now(),
        );
        assert!(prompt.contains("小明（火花 58 天）"), "{prompt}");
        assert!(prompt.contains("小红（没读到火花数据）"), "{prompt}");
    }

    #[test]
    fn submit_tool_schema_requires_messages() {
        let spec = submit_tool_spec();
        assert_eq!(spec["function"]["name"], "submit_spark_messages");
        assert_eq!(spec["function"]["parameters"]["required"][0], "messages");
    }

    /// 起一个只应答一次的 HTTP 桩，返回 (base_url, 收到的请求, join handle)。
    fn stub_server(
        status_line: &'static str,
        body: &'static str,
    ) -> (
        String,
        std::sync::mpsc::Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let address = listener.local_addr().expect("本地地址");
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("接受连接");
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).expect("读请求");
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            tx.send(request).expect("回传请求");
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).expect("写响应");
        });
        (format!("http://{address}"), rx, handle)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    fn provider(base: String) -> HostSpark {
        HostSpark {
            base,
            token: Some("test-token".into()),
            client: reqwest::Client::new(),
        }
    }

    /// 契约测试：Python sidecar 真正返回的那几个字段，Rust 这边要能解析。
    /// 字段名漂移（`logged_in` → `loggedIn` 之类）不会编译报错，只会让每天
    /// 的续火花静默失败，所以用桩把形状钉住。
    #[test]
    fn status_parses_the_sidecar_contract() {
        let body = r#"{"logged_in":true,"browser":"chromium","targets":[{"target":"小明","found":true,"spark_days":58,"state":"今天已互动"}]}"#;
        let (base, request, handle) = stub_server("200 OK", body);
        let targets = vec!["小明".to_string()];
        let status = runtime()
            .block_on(provider(base).status(&targets))
            .expect("状态应可解析");
        assert!(status.logged_in);
        assert_eq!(status.browser.as_deref(), Some("chromium"));
        assert_eq!(status.targets.len(), 1);
        assert_eq!(status.targets[0].target, "小明");
        assert_eq!(status.targets[0].spark_days, Some(58));
        let request = request.recv().expect("桩应收到请求");
        // HTTP 头名大小写不敏感，hyper 发的是小写；按小写比对。
        let lowered = request.to_lowercase();
        assert!(
            lowered.contains("authorization: bearer test-token"),
            "{request}"
        );
        assert!(request.contains("/status"), "{request}");
        handle.join().expect("桩线程");
    }

    #[test]
    fn send_parses_results_and_posts_messages_verbatim() {
        let body = r#"{"text":"早","results":[{"target":"小明","ok":true,"skipped":false,"error":null,"spark_days":58},{"target":"小红","ok":false,"skipped":true,"error":null,"spark_days":null}]}"#;
        let (base, request, handle) = stub_server("200 OK", body);
        let messages = vec![
            SparkMessage {
                target: "小明".into(),
                text: "早".into(),
            },
            SparkMessage {
                target: "小红".into(),
                text: "早".into(),
            },
        ];
        let report = runtime()
            .block_on(provider(base).send(&messages))
            .expect("发送结果应可解析");
        assert_eq!(report.sent(), 1);
        assert_eq!(report.skipped(), 1);
        assert_eq!(report.failed(), 0);
        assert_eq!(report.text.as_deref(), Some("早"));
        let request = request.recv().expect("桩应收到请求");
        assert!(request.contains("\"target\":\"小明\""), "{request}");
        assert!(request.contains("/send"), "{request}");
        handle.join().expect("桩线程");
    }

    #[test]
    fn login_start_parses_qr_and_ttl() {
        let body = r#"{"session_id":"s-1","qr_base64":"iVBORw0KGgo=","expires_in_seconds":120}"#;
        let (base, request, handle) = stub_server("200 OK", body);
        let qr = runtime()
            .block_on(provider(base).login_start())
            .expect("二维码应可解析");
        assert_eq!(qr.session_id, "s-1");
        assert_eq!(qr.qr_base64, "iVBORw0KGgo=");
        assert_eq!(qr.expires_in_seconds, 120);
        let request = request.recv().expect("桩应收到请求");
        assert!(request.contains("/login/start"), "{request}");
        handle.join().expect("桩线程");
    }

    #[test]
    fn friends_parses_the_list() {
        let body = r#"{"friends":[{"name":"未定格的回忆","spark":"点亮中 1/3"},{"name":"小明","spark":""}]}"#;
        let (base, request, handle) = stub_server("200 OK", body);
        let friends = runtime()
            .block_on(provider(base).friends())
            .expect("好友列表应可解析");
        assert_eq!(friends.len(), 2);
        assert_eq!(friends[0].name, "未定格的回忆");
        assert_eq!(friends[0].spark, "点亮中 1/3");
        let request = request.recv().expect("桩应收到请求");
        assert!(request.contains("/friends"), "{request}");
        handle.join().expect("桩线程");
    }

    #[test]
    fn login_code_posts_the_code() {
        let (base, request, handle) = stub_server("200 OK", r#"{"submitted":true}"#);
        runtime()
            .block_on(provider(base).login_code("s-1", "035365"))
            .expect("提交验证码");
        let request = request.recv().expect("桩应收到请求");
        assert!(request.contains("/login/code"), "{request}");
        assert!(request.contains("\"code\":\"035365\""), "{request}");
        handle.join().expect("桩线程");
    }

    #[test]
    fn login_poll_maps_each_status() {
        for (body, expected) in [
            (
                r#"{"status":"waiting"}"#,
                surf::spark::SparkLoginState::Waiting,
            ),
            (
                r#"{"status":"confirmed"}"#,
                surf::spark::SparkLoginState::Confirmed,
            ),
            (
                r#"{"status":"expired"}"#,
                surf::spark::SparkLoginState::Expired,
            ),
            (
                r#"{"status":"sms_sent"}"#,
                surf::spark::SparkLoginState::SmsSent,
            ),
            (
                r#"{"status":"failed"}"#,
                surf::spark::SparkLoginState::Failed,
            ),
        ] {
            let (base, request, handle) = stub_server("200 OK", body);
            let state = runtime()
                .block_on(provider(base).login_poll("s-1"))
                .expect("扫码进度应可解析");
            assert_eq!(state, expected, "响应体 {body}");
            let request = request.recv().expect("桩应收到请求");
            assert!(request.contains("\"session_id\":\"s-1\""), "{request}");
            handle.join().expect("桩线程");
        }
    }

    #[test]
    fn token_falls_back_to_file() {
        let dir = std::env::temp_dir().join(format!("spark-token-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("api-token");
        std::fs::write(&path, "  secret-token\n").expect("写 token");
        let resolved = resolve_token("DY_SPARK_TEST_UNSET_TOKEN", path.to_str().expect("utf8"));
        assert_eq!(resolved.as_deref(), Some("secret-token"));
        std::fs::remove_dir_all(&dir).ok();
    }
}

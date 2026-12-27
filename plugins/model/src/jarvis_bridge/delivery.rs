// SPDX-License-Identifier: GPL-3.0-only
//! 先确认 OneBot 可用并预留本地发送槽，再领取一条持久动作。
//! 仅补交回执；授权交接后即使超时也不重新发送正文。
use super::*;
use crate::health::Health;
use kovi::{ApiReturn, bot::SendApi, types::ApiAndOneshot};
use tokio::sync::{mpsc, oneshot};
use yunxi_contracts::delivery::BridgeProbe;
use yunxi_contracts::delivery::{
    DELIVERY_PROTOCOL, Delivery, DeliveryReport, DeliveryState as Status,
};

#[derive(Default)]
struct Lines(Vec<u8>);
impl Lines {
    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<JarvisSseEvent>, ()> {
        let mut events = Vec::new();
        for bytes in chunk.split_inclusive(|v| *v == b'\n') {
            if self.0.len().saturating_add(bytes.len()) > 256 * 1024 {
                return Err(());
            }
            self.0.extend_from_slice(bytes);
            if bytes.last() == Some(&b'\n') {
                let line = std::str::from_utf8(&self.0).map_err(|_| ())?;
                if let Some(raw) = line.trim_end().strip_prefix("data:")
                    && let Ok(e) = serde_json::from_str(raw.trim_start())
                {
                    events.push(e);
                }
                self.0.clear();
            }
        }
        Ok(events)
    }
}

fn request(a: &Delivery, owner: Option<i64>) -> Option<SendApi> {
    let event = JarvisSseEvent {
        kind: a.kind.clone(),
        room_id: a.room_id.clone(),
        signal_kind: a.signal_kind.clone(),
        text: a.text.clone(),
    };
    let message = |text: String| json!([{"type":"text","data":{"text":text}}]);
    let (method, params) = match classify_outbound_event(&event) {
        OutboundAction::GroupText { group_id, text } => (
            "send_group_msg",
            json!({"group_id":group_id,"message":message(text)}),
        ),
        OutboundAction::PrivateText { user_id, text } => (
            "send_private_msg",
            json!({"user_id":user_id,"message":message(text)}),
        ),
        OutboundAction::OwnerProactive { text } => (
            "send_private_msg",
            json!({"user_id":owner.filter(|id| *id>0)?,"message":message(text)}),
        ),
        OutboundAction::GroupEmoji { emoji_id, .. } => (
            "set_msg_emoji_like",
            json!({"message_id":a.target_message_id.filter(|id|*id!=0)?,"emoji_id":emoji_id}),
        ),
        OutboundAction::Ignore => return None,
    };
    Some(SendApi::new(method, params))
}

fn as_id(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn resolve(action: &Delivery, response: Option<ApiReturn>) -> DeliveryReport {
    let mut report = DeliveryReport {
        id: action.id.clone(),
        attempt: action.attempt,
        status: Status::Unknown,
        platform_message_id: None,
        detail: "OneBot 未返回明确结果".into(),
    };
    let Some(resp) = response else { return report };
    let id = resp
        .data
        .get("message_id")
        .and_then(as_id)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|id| *id != 0);
    // 缺少 ID 对表情确认是合法的，显式给出的非法 ID 一律视为回执矛盾。
    if resp
        .data
        .get("message_id")
        .is_some_and(|value| !value.is_null())
        && id.is_none()
    {
        return report;
    }
    let like = action.kind == "react" && action.room_id.starts_with("qq:group:");
    if resp.status.eq_ignore_ascii_case("ok") && resp.retcode == 0 {
        // set_msg_emoji_like 只确认原消息上的互动，不会分配新的消息 ID。
        let accepted = if like {
            action
                .target_message_id
                .filter(|target| *target != 0 && id.is_none_or(|i| i == *target))
        } else {
            id
        };
        if let Some(mid) = accepted {
            report.status = Status::Confirmed;
            report.platform_message_id = Some(mid);
            report.detail = "平台已接收".into();
        }
    } else if resp.status.eq_ignore_ascii_case("failed") && resp.retcode != 0 && id.is_none() {
        report.status = Status::Failed;
        report.detail = format!("OneBot 明确拒绝 retcode={}", resp.retcode);
    }
    report
}

async fn send_once(
    permit: mpsc::OwnedPermit<ApiAndOneshot>,
    owner: Option<i64>,
    a: &Delivery,
    timeout: Duration,
) -> DeliveryReport {
    let Some(req) = request(a, owner) else {
        return DeliveryReport {
            id: a.id.clone(),
            attempt: a.attempt,
            status: Status::Failed,
            platform_message_id: None,
            detail: "缺少有效渠道、主人账号或原消息 ID，未发送".into(),
        };
    };
    let (tx, rx) = oneshot::channel();
    permit.send((req, Some(tx)));
    let response = match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(Ok(resp) | Err(resp))) => Some(resp),
        _ => None,
    };
    resolve(a, response)
}

async fn submit_report(cfg: &BridgeConfig, r: &DeliveryReport) -> Result<(), String> {
    for delay in [0, 250, 1000] {
        if delay != 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let result = http_client()
            .post(format!("{}/api/jarvis/outbox/report", cfg.url))
            .bearer_auth(&cfg.token)
            .json(r)
            .send()
            .await;
        if let Ok(response) = result {
            if response.status().is_success() {
                return Ok(());
            }
            if response.status().is_client_error() {
                break;
            }
        }
    }
    Err(format!(
        "动作 {} 回执未落盘，需对账。结果 {:?}，平台消息 {:?}",
        r.id, r.status, r.platform_message_id
    ))
}

// 先在本地预留 OneBot 队列，再向持久发件箱领取。每份授权只进一个任务。
const MAX_IN_FLIGHT: usize = 4;

async fn drain(
    cfg: &BridgeConfig,
    api: &mpsc::Sender<ApiAndOneshot>,
    health: &Health,
    owner: Option<i64>,
    flights: &mut tokio::task::JoinSet<Result<(), String>>,
) -> Result<(), String> {
    while flights.len() < MAX_IN_FLIGHT {
        let permit = tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, api.clone().reserve_owned())
            .await
            .map_err(|_| "发送队列繁忙")?
            .map_err(|_| "发送队列已关闭")?;
        if !health.ready() {
            break;
        }
        let Some(id) = health.account() else { break };
        let account = id.to_string();
        let action = http_client()
            .post(format!("{}/api/jarvis/outbox/claim", cfg.url))
            .bearer_auth(&cfg.token)
            .json(&json!({"protocol":DELIVERY_PROTOCOL,"channel":"qq","account":account,"owner_ready":owner.is_some_and(|id| id > 0)}))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.to_string())?
            .json::<Option<Delivery>>()
            .await
            .map_err(|e| e.to_string())?;
        let Some(action) = action else { break };
        if !action.account.is_empty() && action.account != account {
            return Err("动作账号不匹配".into());
        }
        let cfg = cfg.clone();
        let health = health.clone();
        flights.spawn(async move {
            // 领取的 HTTP 往返中可能已经掉线或切换账号，旧授权不能交给另一账号。
            let report = if health.ready() && health.account() == Some(id) {
                send_once(permit, owner, &action, Duration::from_secs(15)).await
            } else {
                drop(permit);
                DeliveryReport {
                    id: action.id,
                    attempt: action.attempt,
                    status: Status::Failed,
                    platform_message_id: None,
                    detail: "领取后账号或连接已变化，未发送".into(),
                }
            };
            submit_report(&cfg, &report).await?;
            if report.status != Status::Confirmed {
                warn!(
                    "[jarvis-bridge] 动作 {} 结果 {:?} {}",
                    report.id, report.status, report.detail
                );
            }
            Ok(())
        });
    }
    Ok(())
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_INTERVAL: Duration = Duration::from_secs(10);

fn challenge(health: &Health) -> BridgeProbe {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let nonce = format!(
        "{:08x}{ts:032x}{:016x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    BridgeProbe {
        protocol: DELIVERY_PROTOCOL,
        revision: health.revision.to_string(),
        nonce,
    }
}

async fn subscribe(
    cfg: &BridgeConfig,
    notify: &mpsc::Sender<()>,
    health: &Health,
) -> Result<(), String> {
    let mut response = tokio::time::timeout(
        PROBE_TIMEOUT,
        sse_client()
            .get(format!("{}/api/jarvis/events", cfg.url))
            .bearer_auth(&cfg.token)
            .send(),
    )
    .await
    .map_err(|_| "SSE 连接超时")?
    .map_err(|e| e.to_string())?;
    let stream = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"));
    if response.status() != reqwest::StatusCode::OK || !stream {
        return Err(format!("SSE 握手失败 {}", response.status()));
    }
    health.subscribed();
    let mut lines = Lines::default();
    loop {
        let probe = challenge(health);
        let echo = http_client()
            .post(format!("{}/api/jarvis/bridge/probe", cfg.url))
            .timeout(PROBE_TIMEOUT)
            .bearer_auth(&cfg.token)
            .json(&probe)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if echo.status() != reqwest::StatusCode::OK {
            return Err(format!("大脑握手失败 {}", echo.status()));
        }
        let ack = echo
            .json::<BridgeProbe>()
            .await
            .map_err(|e| e.to_string())?;
        if ack.protocol != probe.protocol
            || ack.revision != probe.revision
            || ack.nonce != probe.nonce
        {
            return Err("大脑握手回执不匹配".into());
        }
        health.compatible();
        let mut returned = false;
        let mut until = tokio::time::Instant::now() + PROBE_TIMEOUT;
        loop {
            let chunk = match tokio::time::timeout_at(until, response.chunk()).await {
                Err(_) if returned => break,
                Err(_) => return Err("SSE 回环超时".into()),
                Ok(result) => result.map_err(|e| e.to_string())?.ok_or("SSE 断开")?,
            };
            for event in lines.feed(&chunk).map_err(|_| "SSE 行过长或 UTF-8 无效")? {
                if !returned && event.kind == "bridge_probe" && event.signal_kind == probe.nonce {
                    returned = true;
                    health.returned();
                    until = tokio::time::Instant::now() + PROBE_INTERVAL;
                    let _ = notify.try_send(());
                } else if returned && event.kind == "delivery_ready" {
                    let _ = notify.try_send(());
                }
            }
            // 持续有数据也必须定期重验，不能让旧的回环永久有效。
            if tokio::time::Instant::now() >= until {
                if returned {
                    break;
                }
                return Err("SSE 回环超时".into());
            }
        }
    }
}

fn online_account(status: &ApiReturn, login: &ApiReturn) -> Option<i64> {
    for resp in [status, login] {
        if !resp.status.eq_ignore_ascii_case("ok") || resp.retcode != 0 {
            return None;
        }
    }
    if status.data.get("online")?.as_bool() != Some(true) {
        return None;
    }
    login
        .data
        .get("user_id")
        .and_then(as_id)
        .filter(|id| *id > 0)
}

async fn check_platform(bot: &RuntimeBot) -> Option<i64> {
    let status = tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, bot.get_status())
        .await
        .ok()?
        .ok()?;
    let login = tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, bot.get_login_info())
        .await
        .ok()?
        .ok()?;
    online_account(&status, &login)
}

pub(crate) fn spawn_dispatcher(bot: Option<Arc<RuntimeBot>>, health: Health) {
    let (notify, mut wake) = mpsc::channel(1);
    let health_sse = health.clone();
    tokio::spawn(async move {
        loop {
            if let Some(cfg) = resolve_config()
                && let Err(e) = subscribe(&cfg, &notify, &health_sse).await
            {
                health_sse.disconnect();
                warn!("[jarvis-bridge] 订阅中断 {e}");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let Some(bot) = bot else { return };
    let platform = health.clone();
    let platform_bot = bot.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            platform.platform(check_platform(&platform_bot).await);
        }
    });
    tokio::spawn(async move {
        let mut flights = tokio::task::JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=tick.tick()=>{},
                item=wake.recv()=>if item.is_none(){break;},
                completed=flights.join_next(), if !flights.is_empty()=> {
                    match completed {
                        Some(Ok(Err(e)))=>warn!("[jarvis-bridge] 回执未完成 {e}"),
                        Some(Err(e))=>warn!("[jarvis-bridge] 投递任务异常，等待对账 {e}"),
                        _=>{}
                    }
                }
            }
            if !health.ready() {
                continue;
            }
            let Some(cfg) = resolve_config() else {
                continue;
            };
            if let Err(e) = drain(
                &cfg,
                &bot.api_tx,
                &health,
                bot.get_main_admin().ok(),
                &mut flights,
            )
            .await
            {
                warn!("[jarvis-bridge] 发件箱同步失败 {e}");
            }
        }
        // 唤醒源退出时也要收齐已授权任务的回执。
        while let Some(result) = flights.join_next().await {
            if !matches!(result, Ok(Ok(()))) {
                warn!("[jarvis-bridge] 收尾时投递未完成，需对账 {result:?}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn action() -> Delivery {
        Delivery {
            id: "event-49".into(),
            attempt: 1,
            room_id: "qq:private:101".into(),
            account: "905".into(),
            kind: "reply".into(),
            text: "芸汐🌸".into(),
            signal_kind: String::new(),
            target_message_id: Some(71),
        }
    }

    #[test]
    fn account_requires_consistent_login_and_online_status() {
        let ok = |data| ApiReturn {
            status: "ok".into(),
            retcode: 0,
            data,
            echo: String::new(),
        };
        let status = ok(json!({"online":true}));
        let login = ok(json!({"user_id":"902"}));
        assert_eq!(online_account(&status, &login), Some(902));
        for online in [json!(false), json!("true"), Value::Null] {
            assert_eq!(online_account(&ok(json!({"online":online})), &login), None);
        }
        for user_id in [json!(0), json!(-2), Value::Null] {
            assert_eq!(
                online_account(&status, &ok(json!({"user_id":user_id}))),
                None
            );
        }
        let mut bad = ok(json!({"user_id":32}));
        bad.retcode = 1;
        assert_eq!(online_account(&status, &bad), None);
        bad.retcode = 0;
        bad.status = "failed".into();
        assert_eq!(online_account(&status, &bad), None);
    }

    #[test]
    fn complete_utf8_lines_survive_every_chunk_boundary() {
        let wire=": ping\r\ndata: {\"kind\":\"reply\",\"room_id\":\"qq:private:101\",\"text\":\"芸汐🌸\"}\r\n\r\ndata: {\"kind\":\"delivery_ready\",\"room_id\":\"qq:group:5\"}\n\n".as_bytes();
        for width in 1..=wire.len() {
            let mut lines = Lines::default();
            let events = wire
                .chunks(width)
                .flat_map(|chunk| lines.feed(chunk).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].text, "芸汐🌸");
            assert_eq!(events[1].kind, "delivery_ready");
        }
        assert!(Lines::default().feed(&[255, b'\n']).is_err());
        assert!(Lines::default().feed(&vec![0; 256 * 1024 + 1]).is_err());
    }

    #[test]
    fn requires_consistent_platform_evidence() {
        let a = action();
        for (s, c, data, want) in [
            ("ok", 0, json!({"message_id":-28}), Status::Confirmed),
            ("OK", 0, json!({"message_id":"901"}), Status::Confirmed),
            ("ok", 1, json!({"message_id":77}), Status::Unknown),
            ("ok", 0, json!({}), Status::Unknown),
            ("ok", 0, json!({"message_id":0}), Status::Unknown),
            ("failed", 0, json!({}), Status::Unknown),
            ("failed", 12, json!({"message_id":77}), Status::Unknown),
            ("failed", 12, json!({}), Status::Failed),
            ("async", 1, json!({}), Status::Unknown),
        ] {
            let resp = ApiReturn {
                status: s.into(),
                retcode: c,
                data,
                echo: String::new(),
            };
            assert_eq!(resolve(&a, Some(resp)).status, want, "{s} {c}");
        }
    }

    #[test]
    fn malformed_emoji_receipts_and_unset_owner_never_confirm() {
        let mut a = action();
        a.room_id = "qq:group:1".into();
        a.kind = "react".into();
        for value in [json!(0), json!(false), json!("invalid"), json!(1i64 << 35)] {
            for (status, retcode) in [("ok", 0), ("failed", 12)] {
                let response = ApiReturn {
                    status: status.into(),
                    retcode,
                    data: json!({"message_id":value}),
                    echo: String::new(),
                };
                assert_eq!(resolve(&a, Some(response)).status, Status::Unknown);
            }
        }
        a.room_id = CONSOLE_SPACE_ID.into();
        a.signal_kind = "reminder".into();
        a.kind = "reply".into();
        assert!(request(&a, Some(0)).is_none());
        assert!(request(&a, Some(-2)).is_none());
    }

    #[tokio::test]
    async fn timeout_and_lost_channel_never_send_twice() {
        let (tx, mut rx) = mpsc::channel(4);
        for dropped in [true, false] {
            let a = action();
            let permit = tx.clone().reserve_owned().await.unwrap();
            let submit = send_once(permit, None, &a, Duration::from_millis(25));
            let observe = async {
                let (req, reply) = rx.recv().await.unwrap();
                assert_eq!(req.action, "send_private_msg");
                if !dropped {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                drop(reply);
            };
            let (out, ()) = tokio::join!(submit, observe);
            assert_eq!(out.status, Status::Unknown);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn frozen_like_private_fallback_and_unmodified_reminder() {
        let mut a = action();
        a.kind = "react".into();
        a.signal_kind = "🎉 庆祝".into();
        let dm = request(&a, None).unwrap();
        assert_eq!(dm.params["message"][0]["data"]["text"], "🎉");
        a.room_id = "qq:group:200".into();
        let like = request(&a, None).unwrap();
        assert_eq!(like.params["message_id"], 71);
        a.target_message_id = None;
        assert!(request(&a, None).is_none());
        a.room_id = CONSOLE_SPACE_ID.into();
        a.kind = "reply".into();
        a.signal_kind = "reminder".into();
        a.text = "  **原文**  ".into();
        let req = request(&a, Some(492)).unwrap();
        assert_eq!(req.params["user_id"], 492);
        assert_eq!(req.params["message"][0]["data"]["text"], a.text);
    }
}

// SPDX-License-Identifier: GPL-3.0-only
//! 先确认 OneBot 可用并预留本地发送槽，再领取一条持久动作。
//! 仅补交回执；授权交接后即使超时也不重新发送正文。
use super::*;
use kovi::{ApiReturn, bot::SendApi, types::ApiAndOneshot};
use tokio::sync::{mpsc, oneshot};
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
            json!({"user_id":owner?,"message":message(text)}),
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
    permit: mpsc::Permit<'_, ApiAndOneshot>,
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

async fn drain(
    cfg: &BridgeConfig,
    api: &mpsc::Sender<ApiAndOneshot>,
    account: &str,
    owner: Option<i64>,
) -> Result<(), String> {
    for _ in 0..16 {
        let permit = tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, api.reserve())
            .await
            .map_err(|_| "发送队列繁忙")?
            .map_err(|_| "发送队列已关闭")?;
        let action = http_client()
            .post(format!("{}/api/jarvis/outbox/claim", cfg.url))
            .bearer_auth(&cfg.token)
            .json(&json!({"protocol":DELIVERY_PROTOCOL,"channel":"qq","account":account}))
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
        let report = send_once(permit, owner, &action, Duration::from_secs(15)).await;
        submit_report(cfg, &report).await?;
        if report.status != Status::Confirmed {
            warn!(
                "[jarvis-bridge] 动作 {} 结果 {:?} {}",
                action.id, report.status, report.detail
            );
        }
    }
    Ok(())
}

async fn subscribe(cfg: &BridgeConfig, notify: &mpsc::Sender<()>) -> Result<(), String> {
    let mut response = sse_client()
        .get(format!("{}/api/jarvis/events", cfg.url))
        .bearer_auth(&cfg.token)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.to_string())?;
    let mut lines = Lines::default();
    let _ = notify.try_send(());
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(45), response.chunk())
            .await
            .map_err(|_| "SSE 心跳超时")?
            .map_err(|e| e.to_string())?
            .ok_or("SSE 断开")?;
        let events = lines.feed(&chunk).map_err(|_| "SSE 行过长或 UTF-8 无效")?;
        if events.iter().any(|ev| ev.kind == "delivery_ready") {
            let _ = notify.try_send(());
        }
    }
}

pub(crate) fn spawn_sse_dispatcher(bot: Arc<RuntimeBot>) {
    let (notify, mut wake) = mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            if let Some(cfg) = resolve_config()
                && let Err(e) = subscribe(&cfg, &notify).await
            {
                warn!("[jarvis-bridge] 订阅中断 {e}");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=tick.tick()=>{},
                item=wake.recv()=>if item.is_none(){return;},
            }
            let Some(cfg) = resolve_config() else {
                continue;
            };
            let Ok(Ok(login)) =
                tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, bot.get_login_info()).await
            else {
                continue;
            };
            if !login.status.eq_ignore_ascii_case("ok") || login.retcode != 0 {
                continue;
            }
            let Some(account) = login
                .data
                .get("user_id")
                .and_then(as_id)
                .filter(|id| *id > 0)
            else {
                continue;
            };
            if let Err(e) = drain(
                &cfg,
                &bot.api_tx,
                &account.to_string(),
                bot.get_main_admin().ok(),
            )
            .await
            {
                warn!("[jarvis-bridge] 发件箱同步失败 {e}");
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

    #[tokio::test]
    async fn timeout_and_lost_channel_never_send_twice() {
        let (tx, mut rx) = mpsc::channel(4);
        for dropped in [true, false] {
            let a = action();
            let permit = tx.reserve().await.unwrap();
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

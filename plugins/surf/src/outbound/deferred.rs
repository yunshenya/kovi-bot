// SPDX-License-Identifier: GPL-3.0-only
//! 将多气泡打字等待（`pace_text`）与 OneBot 文本投递移出全局会话锁。
//!
//! 准备阶段在锁内完成敏感词脱敏与随机打字延迟计算（保持 `host.rng_mut()`
//! 确定性），随后返回不借用 `Host` 的 [`PendingDelivery`]；宿主释放全局锁后
//! 执行真实睡眠与发信，再带回每条气泡的真实发送时刻回锁内记账。

use super::*;
use crate::tools::ToolOutcome;

#[derive(Clone, Debug)]
struct PlannedBubble {
    raw: String,
    clean: String,
    delay_ms: f64,
    reply_to: Option<String>,
    at_user: Option<String>,
}

/// 已在锁内校验、脱敏并算好打字延迟的文本发送计划；不借用 `Host`，可在锁外执行。
pub struct PendingDelivery {
    key: String,
    user_id: Option<i64>,
    instant_outbound: bool,
    queued: f64,
    base_now: f64,
    item: Val,
    bubbles: Vec<PlannedBubble>,
    truncated: Val,
    note: Val,
    original_outcome: ToolOutcome,
}

struct BubbleAttempt {
    raw: String,
    clean: String,
    receipt: DeliverResult,
    elapsed_ms: f64,
}

/// 锁外执行完所有气泡的打字等待与发送后带回的结果。
pub struct DeliveryReceipt {
    pending: Box<PendingDelivery>,
    unchanged: bool,
    attempts: Vec<BubbleAttempt>,
}

impl PendingDelivery {
    /// 在锁内从最新的 `"send"` 预留项构造锁外投递计划。
    /// 非 `"send"` 或空消息原样退回 `Err(outcome)`，交给原路径处理。
    pub(crate) fn prepare(
        host: &mut Host,
        key: &str,
        queued: f64,
        outcome: ToolOutcome,
        now: f64,
    ) -> Result<Box<Self>, ToolOutcome> {
        let Some(item) = latest_held(host, key) else {
            return Err(outcome);
        };
        if item.get("kind").as_str() != Some("send") {
            return Err(outcome);
        }
        let messages: Vec<String> = item
            .get("messages")
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|m| m.to_string_or_empty())
                    .filter(|m| !m.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if messages.is_empty() {
            return Err(outcome);
        }
        let reply = nonempty(item.get("replyToMessageId"));
        let at = nonempty(item.get("atUserId"));
        let gaps = item
            .get("delays")
            .as_array()
            .unwrap_or_default()
            .iter()
            .map(Val::to_number);
        let mut gaps = std::iter::once(0.0).chain(gaps);
        let instant_outbound = host.cfg.instant_outbound;
        let mut bubbles = Vec::with_capacity(messages.len());
        for (index, raw) in messages.into_iter().enumerate() {
            let clean = tools::redact(host, &single_line_for_qq(&Val::str(&raw)));
            let gap = gaps.next().filter(|ms| ms.is_finite()).unwrap_or_default();
            let delay_ms = if instant_outbound {
                0.0
            } else {
                crate::typing::delay_ms(&clean, host.rng_mut())
                    .max(gap)
                    .min(60_000.0)
            };
            bubbles.push(PlannedBubble {
                raw,
                clean,
                delay_ms,
                reply_to: if index == 0 { reply.clone() } else { None },
                at_user: if index == 0 { at.clone() } else { None },
            });
        }
        let truncated = outcome.value.get("truncated").clone();
        let note = outcome.value.get("note").clone();
        Ok(Box::new(Self {
            key: key.to_string(),
            user_id: private_user(key),
            instant_outbound,
            queued,
            base_now: now,
            item,
            bubbles,
            truncated,
            note,
            original_outcome: outcome,
        }))
    }

    /// 在全局会话锁外执行全部打字等待、私聊输入状态刷新与 OneBot 投递。
    pub async fn execute<Q: QqPort>(self: Box<Self>, qq: &mut Q) -> DeliveryReceipt {
        let started = Instant::now();
        let mut attempts = Vec::with_capacity(self.bubbles.len());
        let mut any_sent = false;
        let mut any_error = false;
        for bubble in &self.bubbles {
            pace_without_host(qq, self.user_id, self.instant_outbound, bubble.delay_ms).await;
            let receipt = qq
                .deliver(&Outbound::Text {
                    key: self.key.clone(),
                    text: bubble.clean.clone(),
                    reply_to: bubble.reply_to.clone(),
                    at_user: bubble.at_user.clone(),
                })
                .await;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            if matches!(receipt, DeliverResult::Unsupported) && !any_sent && !any_error {
                return DeliveryReceipt {
                    pending: self,
                    unchanged: true,
                    attempts,
                };
            }
            match &receipt {
                DeliverResult::Sent { .. } => any_sent = true,
                DeliverResult::Failed { .. } | DeliverResult::Unsupported => any_error = true,
            }
            attempts.push(BubbleAttempt {
                raw: bubble.raw.clone(),
                clean: bubble.clean.clone(),
                receipt,
                elapsed_ms,
            });
        }
        DeliveryReceipt {
            pending: self,
            unchanged: false,
            attempts,
        }
    }
}

impl DeliveryReceipt {
    /// 回到全局会话锁内，用每条气泡真实发出后的时间戳落账。
    pub(crate) fn finish(self, host: &mut Host, now: f64) -> ToolOutcome {
        let Self {
            pending,
            unchanged,
            attempts,
        } = self;
        let PendingDelivery {
            key,
            instant_outbound,
            queued,
            base_now,
            item,
            truncated,
            note,
            original_outcome,
            ..
        } = *pending;
        if unchanged {
            return original_outcome;
        }
        let mut sent_ids = Vec::new();
        let mut failed = Vec::new();
        let mut first_error = None;
        for (index, attempt) in attempts.into_iter().enumerate() {
            let sent_at = if instant_outbound {
                now.max(base_now)
            } else {
                (base_now + attempt.elapsed_ms).max(base_now)
            };
            let msg_time = if instant_outbound {
                sent_at + index as f64 * 1000.0
            } else {
                sent_at
            };
            match attempt.receipt {
                DeliverResult::Unsupported => {
                    let error = "出站端口不再接收".to_string();
                    fail_one(host, &key, "send", &error, sent_at);
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    failed.push(attempt.raw);
                }
                DeliverResult::Sent { message_id } => {
                    commit_text(
                        host,
                        &key,
                        &attempt.clean,
                        message_id,
                        sent_at,
                        msg_time,
                        None,
                    );
                    note_success(host, &key);
                    audit(host, &key, "send", "sent", "", message_id, sent_at);
                    sent_ids.push(message_id);
                }
                DeliverResult::Failed { error } => {
                    fail_one(host, &key, "send", &error, sent_at);
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    failed.push(attempt.raw);
                }
            }
        }
        rewrite_send_item(
            host,
            &key,
            &item,
            &failed,
            first_error.as_deref(),
            &sent_ids,
        );
        let effect = match first_error {
            Some(error) => DrainEffect::Failed {
                error,
                sent: sent_ids.len() as f64,
            },
            None => DrainEffect::Sent {
                count: sent_ids.len() as f64,
                ids: sent_ids,
            },
        };
        let mut merged = into_tool(effect, &key, queued, original_outcome);
        if !truncated.is_nullish() {
            merged.value.set("truncated", truncated);
        }
        if !note.is_nullish() {
            merged.value.set("note", note);
        }
        merged
    }
}

async fn pace_without_host<Q: QqPort>(
    qq: &mut Q,
    user_id: Option<i64>,
    instant_outbound: bool,
    delay_ms: f64,
) {
    if instant_outbound {
        if let Some(id) = user_id {
            qq.show_typing(id).await;
        }
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(delay_ms.max(0.0) as u64);
    let Some(id) = user_id else {
        sleep_until(deadline).await;
        return;
    };
    const REFRESH: Duration = Duration::from_secs(3);
    loop {
        let started = Instant::now();
        if started >= deadline {
            break;
        }
        let next = (started + REFRESH).min(deadline);
        if timeout_at(next, qq.show_typing(id)).await.is_err() {
            tracing::info!(
                "[surf] set_input_status outcome=timeout elapsed_ms={}",
                started.elapsed().as_millis()
            );
        }
        sleep_until(next).await;
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::{
        AgentOptions, Completion, ToolCall, TurnPrep, absorb_completion, begin_run, prep_turn,
        resume_delivery, resume_external_tool,
    };
    use crate::inbound::{Host, HostCfg};
    use crate::js::Val;
    use crate::persona::RolePack;
    use crate::qq_port::{BoxFuture, DeliverResult, Outbound, QqAnswer, QqPort, QqQuery};
    use crate::rng::SplitMix64;
    use crate::rollout::RolloutStage;
    use crate::runtime::{InboundMessage, Kind};
    use crate::store::memory::InMemoryMemoryCardStore;

    #[derive(Default)]
    struct CapturePort {
        sent: Vec<String>,
        typing_calls: usize,
    }

    impl QqPort for CapturePort {
        fn query<'a>(&'a mut self, _query: QqQuery) -> BoxFuture<'a, QqAnswer> {
            Box::pin(async { QqAnswer::Missing })
        }

        fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
            let text = match item {
                Outbound::Text { text, .. } => text.clone(),
                _ => String::new(),
            };
            self.sent.push(text);
            let id = self.sent.len() as i64;
            Box::pin(async move {
                DeliverResult::Sent {
                    message_id: Some(id),
                }
            })
        }

        fn show_typing<'a>(&'a mut self, _user_id: i64) -> BoxFuture<'a, ()> {
            self.typing_calls += 1;
            Box::pin(async {})
        }
    }

    fn deferred_host() -> Host {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.self_user_id = "99999".into();
        cfg.rollout = RolloutStage::Full;
        cfg.deliver_outbound = true;
        cfg.instant_outbound = false;
        cfg.defer_external_io = true;
        Host::new(pack, cfg, Box::new(SplitMix64::new(42)))
    }

    fn dm(user: i64, text: &str, id: i64) -> InboundMessage {
        InboundMessage {
            kind: Kind::Private,
            conversation_id: user,
            user_id: user,
            self_id: 99999,
            message_id: id,
            display_name: "主人".into(),
            plain: text.into(),
            segments: Val::Arr(Vec::new()),
            is_owner: user == 10001,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    /// 回归：锁外打字睡眠期间其他会话可立即读写 Host，且落盘时间戳为真实发信时刻（含打字耗时）。
    /// 变异 1：删掉 `finish_held` 里的 `defer_external_io` 分支 ⇒ `absorb_completion` 不再返回 `TurnPrep::Deliver`，本条红。
    /// 变异 2：把 `DeliveryReceipt::finish` 的 `sent_at` 改回 `base_now` ⇒ 气泡时间戳不推进，本条红。
    #[tokio::test(start_paused = true)]
    async fn deferred_delivery_releases_host_and_records_post_sleep_timestamps() {
        let mut host = deferred_host();
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = CapturePort::default();
        let base_now = 1_700_000_000_000.0;
        let _ = host.handle_message(&dm(10001, "在吗", 1), &mut store, base_now);

        let live = begin_run(
            &mut host,
            "private:10001",
            "唤醒",
            &mut port,
            base_now,
            AgentOptions::default(),
        )
        .await;
        let TurnPrep::NeedCompletion { live, .. } =
            prep_turn(&mut host, &mut store, &mut port, live, base_now).await
        else {
            panic!("应先请求模型");
        };
        let token = host.conversations["private:10001"]
            .get("agentToken")
            .to_string_or_empty();
        let completion = Completion {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "qq_send_message".into(),
                arguments: serde_json::json!({
                    "key": "private:10001",
                    "token": token,
                    "messages": ["我在呀", "刚才在忙一会儿呢"]
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
            model: "test".into(),
        };

        let prep = absorb_completion(
            &mut host,
            &mut store,
            &mut port,
            *live,
            Ok(completion),
            base_now,
        )
        .await;
        let TurnPrep::Deliver { pending, live } = prep else {
            panic!("启用 defer_external_io 后应交还锁外投递");
        };
        assert!(port.sent.is_empty(), "锁内准备阶段不应提前发信");

        // 证明在锁外投递前，Host 已完全自由：另一个会话可立即入站。
        let _ = host.handle_message(&dm(20002, "另一个会话消息", 2), &mut store, base_now + 50.0);
        assert!(host.conversations.contains_key("private:20002"));

        let receipt = pending.execute(&mut port).await;
        assert_eq!(port.sent, vec!["我在呀", "刚才在忙一会儿呢"]);
        assert!(port.typing_calls >= 2, "私聊两条气泡应触发输入状态");

        let next =
            resume_delivery(&mut host, &mut store, &mut port, *live, receipt, base_now).await;
        assert!(matches!(next, TurnPrep::NeedCompletion { .. }));

        let recent = host.conversations["private:10001"]
            .get("recentMessages")
            .as_array()
            .unwrap();
        let self_times: Vec<f64> = recent
            .iter()
            .filter(|m| m.get("isSelf").is_true())
            .map(|m| m.get("time").to_number())
            .collect();
        assert_eq!(self_times.len(), 2);
        assert!(
            self_times[0] >= base_now + crate::typing::MIN_MS - 1.0,
            "第一条时间戳应包含真实打字耗时: {:?}",
            self_times
        );
        assert!(
            self_times[1] >= self_times[0] + crate::typing::MIN_MS - 1.0,
            "第二条时间戳应晚于第一条至少一个打字窗口: {:?}",
            self_times
        );
    }

    /// 回归：慢外部工具（如 web_search）在 `defer_external_io = true` 时让出 Host 锁执行。
    /// 变异：删掉 `web_search` 的 `defer_external_io` 分支 ⇒ 不再返回 `TurnPrep::ExternalTool`，本条红。
    #[tokio::test]
    async fn deferred_external_tool_yields_out_of_host() {
        let mut host = deferred_host();
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = CapturePort::default();
        let base_now = 1_700_000_000_000.0;
        let _ = host.handle_message(&dm(10001, "帮我搜一下天气", 3), &mut store, base_now);

        let live = begin_run(
            &mut host,
            "private:10001",
            "唤醒",
            &mut port,
            base_now,
            AgentOptions::default(),
        )
        .await;
        let TurnPrep::NeedCompletion { live, .. } =
            prep_turn(&mut host, &mut store, &mut port, live, base_now).await
        else {
            panic!("应先请求模型");
        };
        let completion = Completion {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "c-search".into(),
                name: "web_search".into(),
                arguments: serde_json::json!({ "query": "成都新都天气" }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
            model: "test".into(),
        };
        let prep = absorb_completion(
            &mut host,
            &mut store,
            &mut port,
            *live,
            Ok(completion),
            base_now,
        )
        .await;
        let TurnPrep::ExternalTool { task, live } = prep else {
            panic!("web_search 在 defer_external_io=true 时应返回 TurnPrep::ExternalTool");
        };

        // 锁外执行期间另一个会话可以自由入站。
        let _ = host.handle_message(&dm(30003, "并发入站", 4), &mut store, base_now + 10.0);
        assert!(host.conversations.contains_key("private:30003"));

        let result = task.execute().await;
        let next = resume_external_tool(
            &mut host,
            &mut store,
            &mut port,
            *live,
            result,
            base_now + 20.0,
        )
        .await;
        assert!(matches!(next, TurnPrep::NeedCompletion { .. }));
    }

    /// 回归：同步 `drain_latest` 在 `instant_outbound = false` 下同样记录发后真实时间戳。
    /// 变异：把 `drain_texts` 的 `sent_at` 改回 `now` ⇒ 本条红。
    #[tokio::test(start_paused = true)]
    async fn sync_drain_texts_records_post_sleep_timestamp() {
        let mut host = deferred_host();
        host.cfg.defer_external_io = false;
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = CapturePort::default();
        let base_now = 1_700_000_000_000.0;
        let _ = host.handle_message(&dm(10001, "测试", 5), &mut store, base_now);

        let outcome =
            crate::tools::deliver_plain(&mut host, &mut port, "private:10001", "收到啦", base_now)
                .await;
        assert!(!outcome.is_error);
        let sent_time = host.conversations["private:10001"]
            .get("recentMessages")
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m.get("isSelf").is_true())
            .unwrap()
            .get("time")
            .to_number();
        assert!(
            sent_time >= base_now + crate::typing::MIN_MS - 1.0,
            "同步路径发信后时间戳应包含打字睡眠: {sent_time}"
        );
    }
}

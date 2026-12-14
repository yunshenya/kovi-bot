// SPDX-License-Identifier: GPL-3.0-only
//! 群聊错字只由已通过发送检查的闲聊触发。首次回执和后续动作分开，
//! 让宿主可以在全局会话锁外等待撤回。没有可重放的后台任务。
use super::*;
use crate::qq_port::RecallOutcome;
use crate::tools::ToolOutcome;

#[cfg(test)]
mod tests;

/// 只能由本次群发的有效回执构造，不能从工具参数、引用或历史记录恢复。
pub struct Correction {
    key: String,
    id: i32,
    original: String,
    wrong: String,
    word: &'static str,
    at: f64,
    due: Instant,
}

pub struct CorrectionResult {
    pending: Box<Correction>,
    recall: RecallOutcome,
}

fn plain(key: &str, text: &str) -> Outbound {
    Outbound::Text {
        key: key.into(),
        text: text.into(),
        reply_to: None,
        at_user: None,
    }
}

fn confirmed(delivery: DeliverResult) -> Result<i32, String> {
    match delivery {
        DeliverResult::Sent { message_id } => message_id
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| "缺少有效的发送回执，不再重试".into()),
        DeliverResult::Failed { error } => Err(error),
        DeliverResult::Unsupported => Err("发送端口不可用".into()),
    }
}

impl Correction {
    pub(crate) async fn start<Q: QqPort>(
        host: &mut Host,
        qq: &mut Q,
        key: &str,
        original: &str,
        wrong: String,
        word: &'static str,
        now: f64,
    ) -> ToolOutcome {
        let start = Instant::now();
        pace_text(host, qq, None, &wrong, 0.0).await;
        let delivery = qq.deliver(&plain(key, &wrong)).await;
        let when = now + start.elapsed().as_secs_f64() * 1000.;
        // 超时也可能已经发出，保守地启用冷却，但没有明确回执绝不撤回或补发。
        let st = host.conversations.get_mut(key).expect("已在该会话预留发送");
        st.set("lastTypoAt", Val::Num(when));
        let id = match confirmed(delivery) {
            Ok(id) => id,
            Err(error) => {
                fail_one(host, key, "send", &error, now);
                rewrite_status(host, key, "failed", Some(&error), &[]);
                return ToolOutcome {
                    settle_turn: true,
                    ..ToolOutcome::err(error)
                };
            }
        };
        st.set("lastTypoId", Val::str(id.to_string()));
        // 已发出的错句计入实际频率；hold 的原始预留留给更正。
        record_send_time(st, when);
        audit(host, key, "typo", "sent", "", Some(id.into()), when);
        rewrite_status(host, key, "correcting", None, &[Some(id.into())]);
        let delay = crate::rng::rand_int(host.rng_mut(), 1000., 3000.) as u64;
        let pending = Box::new(Self {
            key: key.to_owned(),
            id,
            original: original.into(),
            wrong,
            word,
            at: now,
            due: Instant::now() + Duration::from_millis(delay),
        });
        ToolOutcome {
            correction: Some(pending),
            ..ToolOutcome::from_parts(Val::Null, false, false, false)
        }
    }

    /// 在会话锁外等待并撤回，随后由原会话在锁内核对权限、补正和记账。
    pub async fn recall<Q: QqPort>(self: Box<Self>, qq: &mut Q) -> CorrectionResult {
        sleep_until(self.due).await;
        let recall = tokio::time::timeout(Duration::from_secs(2), qq.recall_typo(self.id))
            .await
            .unwrap_or(RecallOutcome::Unknown);
        CorrectionResult {
            pending: self,
            recall,
        }
    }
}

impl CorrectionResult {
    pub(crate) async fn finish<Q: QqPort>(
        self,
        host: &mut Host,
        qq: &mut Q,
        now: f64,
    ) -> ToolOutcome {
        let Self { pending, recall } = self;
        let key = &pending.key;
        let text = if recall == RecallOutcome::Recalled {
            pending.original
        } else {
            format!("*{}", pending.word)
        };
        let delivery = if host.key_allowed(key)
            && !host.cfg.paused
            && host.cfg.role_mode != "silent"
            && host.cfg.deliver_outbound
            && qq.supports_typo_recall()
        {
            qq.deliver(&plain(key, &text)).await
        } else {
            DeliverResult::Failed {
                error: "会话不在允许范围内，取消补发".into(),
            }
        };
        let original_id = Some(i64::from(pending.id));
        let state = match recall {
            RecallOutcome::Recalled => "recalled",
            RecallOutcome::Rejected => "rejected",
            RecallOutcome::Unknown => "unknown",
        };
        audit(host, key, "recall", state, "", original_id, now);
        let mut messages = Vec::new();
        let mut ids = Vec::new();
        if recall != RecallOutcome::Recalled {
            let meta = Val::obj().with("recall", state);
            record_visible_text(
                host,
                key,
                &pending.wrong,
                original_id,
                pending.at,
                pending.at,
                Some(meta),
            );
            messages.push(Val::str(pending.wrong));
            ids.push(Val::str(pending.id.to_string()));
        }
        let error = match confirmed(delivery) {
            Ok(id) => {
                if let Some(st) = host.conversations.get_mut(key) {
                    rollback_reservation(st, pending.at);
                    record_send_time(st, now);
                }
                let message_id = Some(i64::from(id));
                record_visible_text(host, key, &text, message_id, now, now, None);
                note_success(host, key);
                audit(host, key, "send", "sent", "", message_id, now);
                messages.push(Val::str(text));
                ids.push(Val::str(id.to_string()));
                None
            }
            Err(error) => {
                fail_one(host, key, "correction", &error, pending.at);
                Some(error)
            }
        };
        let sent = ids.len() as f64;
        let id_list = Val::Arr(ids);
        // 锁外等待时其他动作可能入队，不能按“最后一条”覆盖它们。
        if let Some(st) = host.conversations.get_mut(key) {
            let mut queued = array(st.get("heldOutbound"));
            if let Some(item) = queued.iter_mut().rev().find(|item| {
                item.get("status").as_str() == Some("correcting")
                    && item
                        .get("messageIds")
                        .as_array()
                        .and_then(|ids| ids.first())
                        .is_some_and(|id| id.to_number() == f64::from(pending.id))
            }) {
                item.set(
                    "status",
                    Val::str(if error.is_some() { "failed" } else { "sent" }),
                );
                item.set("messages", Val::Arr(messages));
                item.set("messageIds", id_list.clone());
                item.set("recall", Val::str(state));
                item.set("error", error.as_ref().map_or(Val::Null, Val::str));
                st.set("heldOutbound", Val::Arr(queued));
            }
        }
        let mut value = Val::obj()
            .with("key", key.as_str())
            .with("ok", error.is_none())
            .with("held", false)
            .with("sent", sent)
            .with("messageIds", id_list)
            .with("recall", state);
        if let Some(error) = &error {
            value.set("error", Val::str(error));
        }
        let mut outcome = ToolOutcome::from_parts(value, error.is_some(), false, false);
        outcome.settle_turn = error.is_some();
        outcome
    }
}

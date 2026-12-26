// SPDX-License-Identifier: GPL-3.0-only
//! 小型独立存储采用写时复制。只在文件不存在时初始化，坏文件保留在原处。
use super::*;
use crate::jarvis::tools::ApprovalTicket;
use serde::de::DeserializeOwned;
use std::io;

pub(super) fn save_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("存储目录无效"))?;
    let tmp = path.with_extension("json.tmp");
    checkpoint::stage(&tmp, &serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(tmp, path)?;
    checkpoint::sync_dir(parent)
}

pub(super) trait Stored: Clone + Default + Serialize + DeserializeOwned {
    fn load(path: &Path) -> io::Result<Self> {
        Ok(checkpoint::read_json(path)?.unwrap_or_default())
    }
    fn save(&self, path: &Path) -> io::Result<()> {
        save_json(path, self)
    }
    fn update<T>(
        &mut self,
        path: &Path,
        f: impl FnOnce(&mut Self) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut next = self.clone();
        let result = f(&mut next)?;
        next.save(path)?;
        *self = next;
        Ok(result)
    }
}
impl Stored for NoteStore {}
impl Stored for ReminderStore {}
impl Stored for ApprovalStore {}
impl Stored for PersonaConfig {}
impl Stored for Vec<String> {}

pub(super) fn http_error(error: io::Error) -> StatusCode {
    eprintln!("[yunxi-jarvis] 存储未成功提交 {error}");
    StatusCode::INTERNAL_SERVER_ERROR
}

pub(super) fn recover_approvals(store: &mut ApprovalStore, dir: &Path) -> io::Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    let mut interrupted = false;
    for t in &mut store.tickets {
        if !ids.insert(&t.id) || t.id.is_empty() {
            return Err(io::Error::other("审批工单 ID 无效或重复"));
        }
        if t.status == "executing" {
            t.status = "unknown".into();
            t.execution_result = Some("执行期间服务重启，需核对副作用，禁止自动重试".into());
            interrupted = true;
        }
    }
    if interrupted {
        store.save(&dir.join("approvals.json"))?;
    }
    Ok(())
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

impl JarvisAppState {
    pub(super) fn add_watch(&self, g: &mut JarvisInner, url: &str) -> io::Result<()> {
        if !g.watch_urls.iter().any(|s| s == url) {
            g.dynamic_urls
                .update(&self.state_dir.join("url-watches.json"), |urls| {
                    urls.push(url.to_owned());
                    Ok(())
                })?;
            g.watch_urls.push(url.to_owned());
        }
        Ok(())
    }

    pub(super) fn delete_reminder(&self, g: &mut JarvisInner, id: &str) -> io::Result<bool> {
        if !g.reminders.items.iter().any(|item| item.id == id) {
            return Ok(false);
        }
        g.reminders
            .update(&self.state_dir.join("reminders.json"), |s| Ok(s.remove(id)))?;
        // 启动恢复也核查提醒是否仍存在，已删除的任务不可再被领取。
        g.outbox.cancel_reminder(id);
        Ok(true)
    }

    /// 普通调用和获批调用共用参数约束及写入路径。此处没有外部执行或再次提审。
    pub(super) fn local_write(
        &self,
        g: &mut JarvisInner,
        tool: &str,
        args: &Value,
        room: &str,
        now: i64,
    ) -> Result<String, String> {
        let persist = |err: io::Error| format!("写入未完成，操作未确认：{err}");
        match tool {
            "schedule_self" | "create_reminder" => {
                let review = tool == "schedule_self";
                let title = if review {
                    let topic = text(args, "topic")
                        .or_else(|| text(args, "title"))
                        .ok_or("缺少自主复查主题")?;
                    format!("[自主复查] {topic}")
                } else {
                    text(args, "title").ok_or("缺少提醒正文")?.to_owned()
                };
                let seconds = args.get("in_seconds").and_then(Value::as_i64);
                let delay = if review {
                    seconds.unwrap_or(600).clamp(15, 7 * 86_400)
                } else {
                    seconds
                        .or_else(|| {
                            args.get("in_minutes")?
                                .as_i64()
                                .map(|m| m.saturating_mul(60))
                        })
                        .unwrap_or(300)
                        .clamp(3, 30 * 86_400)
                };
                let id = g
                    .reminders
                    .update(&self.state_dir.join("reminders.json"), |r| {
                        let item = r.add(title.clone(), now.saturating_add(delay * 1000), now);
                        let row = r.items.last_mut().expect("added");
                        row.review = Some(review);
                        row.room_id = Some(room.into());
                        Ok(item.id)
                    })
                    .map_err(persist)?;
                Ok(format!("已安排 {id}「{title}」，{delay} 秒后到期"))
            }
            "delete_reminder" => {
                let id = text(args, "id").ok_or("缺少提醒 ID")?.trim();
                if !self.delete_reminder(g, id).map_err(persist)? {
                    return Err(format!("未找到提醒 {id}"));
                }
                Ok(format!("已删除提醒 {id}"))
            }
            "add_url_watch" => {
                let url =
                    validate_public_http_url(text(args, "url").ok_or("缺少网址")?)?.to_string();
                self.add_watch(g, &url).map_err(persist)?;
                Ok(format!("已将 {url} 加入健康监控清单"))
            }
            "save_note" => {
                let key = text(args, "key").unwrap_or("general").trim().to_owned();
                let content = text(args, "content")
                    .ok_or("笔记内容不能为空")?
                    .trim()
                    .to_owned();
                let note = g
                    .notes
                    .update(&self.state_dir.join("notes.json"), |n| {
                        Ok(n.upsert(key, content, now))
                    })
                    .map_err(persist)?;
                let ctx = g.last_world_obs.unwrap_or_default();
                g.neural_suite.hopfield.store_memory(
                    note.key.clone(),
                    note.content.clone(),
                    &ctx,
                    g.last_jepa_surprise.unwrap_or_default().max(0.55),
                    now,
                );
                Ok(format!(
                    "已保存工作笔记 [{}]：{}",
                    note.key,
                    truncate_chars(&note.content, 100)
                ))
            }
            _ => Err(format!("该工具不能通过本地写入执行：{tool}")),
        }
    }

    pub(super) fn raise_ticket(
        &self,
        g: &mut JarvisInner,
        room: &str,
        call: &ToolCallRequest,
        sources: &[String],
        now: i64,
    ) -> Result<ApprovalTicket, String> {
        let tool = call.tool.trim();
        let (args, reason) = if tool == "restart_service" {
            let default = g.default_watched_service();
            let unit = validate_systemd_unit(text(&call.args, "unit").unwrap_or(&default))?;
            (
                json!({"unit":unit}),
                text(&call.args, "reason")
                    .unwrap_or("芸汐建议重启该服务")
                    .to_owned(),
            )
        } else {
            (
                call.args.clone(),
                format!(
                    "CaMeL 污点流防线：上下文含来自 {} 的未验证数据，需确认写入范围",
                    sources.join(", ")
                ),
            )
        };
        let ticket = g
            .approvals
            .update(&self.state_dir.join("approvals.json"), |store| {
                store.create(room, tool.into(), args, reason, now)
            })
            .map_err(|e| format!("审批工单未保存：{e}"))?;
        self.emit_sse(&SseEventPayload {
            kind: "approval".into(),
            room_id: room.into(),
            sender_name: "审批门禁".into(),
            layer: "Layer0ApprovalGate".into(),
            signal_kind: ticket.id.clone(),
            text: format!("{} 等待审批：{}", ticket.tool, ticket.reason),
            at_ms: now,
        });
        Ok(ticket)
    }
}

type Failure = (StatusCode, String);
fn storage_error(e: io::Error) -> Failure {
    (
        http_error(e),
        "工单状态提交失败，请重新核对，切勿重复执行".into(),
    )
}

fn pending(store: &ApprovalStore, id: &str) -> Result<usize, Failure> {
    let ix = store
        .tickets
        .iter()
        .position(|t| t.id == id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "工单不存在".into()))?;
    if store.tickets[ix].status != "pending" {
        return Err((
            StatusCode::CONFLICT,
            format!("工单状态为 {}，不可重复处理", store.tickets[ix].status),
        ));
    }
    Ok(ix)
}

pub(super) fn describe(t: &ApprovalTicket) -> Value {
    let mut v = json!(t);
    let impact = match t.tool.as_str() {
        "save_note" => Some("写入或替换工作笔记"),
        "create_reminder" => Some("定时将提醒原文投递到主人 QQ"),
        "schedule_self" => Some("定时触发大脑自主复查"),
        "delete_reminder" => Some("删除提醒并取消尚未提交的任务"),
        "add_url_watch" => Some("持久添加周期网址监控"),
        "restart_service" if cfg!(target_os = "linux") => Some("重启白名单服务，期间短暂中断"),
        _ => None,
    };
    v["can_approve"] = json!(t.status == "pending" && impact.is_some());
    v["impact"] = json!(impact.unwrap_or("本机不支持执行，可拒绝此工单"));
    v
}

pub(super) fn claim_ticket(
    state: &JarvisAppState,
    g: &mut JarvisInner,
    id: &str,
) -> Result<ApprovalTicket, Failure> {
    let ix = pending(&g.approvals, id)?;
    if describe(&g.approvals.tickets[ix])["can_approve"] != true {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "当前平台不支持此工单".into(),
        ));
    }
    g.approvals
        .update(&state.state_dir.join("approvals.json"), |store| {
            let t = &mut store.tickets[ix];
            t.status = "executing".into();
            t.execution_id = Some(format!("exec-{}-{}", t.id, now_epoch_ms()));
            Ok(t.clone())
        })
        .map_err(storage_error)
}

pub(super) fn finish_ticket(
    state: &JarvisAppState,
    g: &mut JarvisInner,
    claim: &ApprovalTicket,
    status: &str,
    result: String,
) -> Result<ApprovalTicket, Failure> {
    let ix = g
        .approvals
        .tickets
        .iter()
        .position(|t| {
            t.id == claim.id
                && t.status == "executing"
                && claim.execution_id.is_some()
                && t.execution_id == claim.execution_id
        })
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                "工单已被删除或执行 ID 不一致，未回写".into(),
            )
        })?;
    let saved = g
        .approvals
        .update(&state.state_dir.join("approvals.json"), |store| {
            let t = &mut store.tickets[ix];
            t.status = status.into();
            t.execution_result = Some(result);
            t.resolved_at_ms = Some(now_epoch_ms());
            Ok(t.clone())
        });
    if saved.is_err() {
        let t = &mut g.approvals.tickets[ix];
        t.status = "unknown".into();
        t.execution_result = Some("执行后未能保存回执，等待对账".into());
    }
    let updated = saved.map_err(storage_error)?;
    if claim.room_id.as_ref().is_some_and(|r| {
        g.agent
            .cfg
            .distillation_consent
            .allowed_live_spaces
            .contains(&SpaceId(r.clone()))
    }) {
        g.neural_suite
            .propensity_log
            .observe_tool_result(&claim.id, status);
        state
            .persist_snapshot_and_reminders(g, now_epoch_ms())
            .map_err(storage_error)?;
    }
    Ok(updated)
}

pub(super) async fn approve(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, Failure> {
    verify_auth(&headers, None, &state.auth_token).map_err(|s| (s, "unauthorized".into()))?;
    let mut g = state.inner.lock().await;
    let claim = claim_ticket(&state, &mut g, &id)?;
    let room = claim.room_id.as_deref().unwrap_or(CONSOLE_SPACE_ID);
    let (status, result) = if claim.tool == "restart_service" {
        let units = g.watch_services.clone();
        let unit = text(&claim.args, "unit").unwrap_or("");
        drop(g);
        let response = tokio::time::timeout(
            Duration::from_secs(60),
            run_approved_restart_service(unit, &units),
        )
        .await;
        g = state.inner.lock().await;
        match response {
            Ok(Ok(msg)) => ("executed", msg),
            Ok(Err(msg)) => ("failed", msg),
            Err(_) => ("unknown", "重启超时，等待人工核对，请勿重发".into()),
        }
    } else {
        match state.local_write(&mut g, &claim.tool, &claim.args, room, now_epoch_ms()) {
            Ok(msg) => ("executed", msg),
            Err(msg) => ("failed", msg),
        }
    };
    let updated = finish_ticket(&state, &mut g, &claim, status, result)?;
    state.emit_sse(&SseEventPayload {
        kind: "approval".into(),
        room_id: room.into(),
        sender_name: "审批执行".into(),
        layer: "Layer0ApprovalGate".into(),
        signal_kind: id,
        text: status.into(),
        at_ms: now_epoch_ms(),
    });
    Ok(Json(json!({"ok":status=="executed","ticket":updated})))
}

pub(super) async fn reject(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, Failure> {
    verify_auth(&headers, None, &state.auth_token).map_err(|s| (s, "unauthorized".into()))?;
    let mut g = state.inner.lock().await;
    let ix = pending(&g.approvals, &id)?;
    let updated = g
        .approvals
        .update(&state.state_dir.join("approvals.json"), |store| {
            let t = &mut store.tickets[ix];
            t.status = "rejected".into();
            t.resolved_at_ms = Some(now_epoch_ms());
            t.execution_result = Some("主人已拒绝执行".into());
            Ok(t.clone())
        })
        .map_err(storage_error)?;
    Ok(Json(json!({"ok":true,"ticket":updated})))
}

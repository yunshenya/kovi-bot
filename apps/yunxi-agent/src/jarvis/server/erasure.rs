// SPDX-License-Identifier: GPL-3.0-only
//! 先持久化清理意图。完成快照与媒体删除后才确认成功。
//! 如果中途退出，启动必须先完成同一次幂等清理，不能恢复旧任务。
use super::*;
use std::{collections::BTreeSet, fs, io};

const PENDING: &str = "jarvis-erasure.pending";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Erasure {
    room: String,
    media: BTreeSet<String>,
}

impl JarvisInner {
    fn erase_room(&mut self, rid: &str) -> Value {
        // 即使擦除前后缓冲长度和模型版本一致，旧副本也不可回写。
        self.erasures = self.erasures.wrapping_add(1);
        self.cancel_turn(rid);
        let sid = SpaceId(rid.to_owned());
        self.outbox.erase_room(rid);
        self.initiative_plans.remove(rid);
        self.inbox.targets.remove(rid);
        self.inbox.media.remove(rid);
        self.inbox.feedback.remove(rid);
        self.history.retain(|m| m.room_id != rid);
        self.brain_log.retain(|m| m.room_id != rid);
        self.tool_log.retain(|m| m.room_id.as_deref() != Some(rid));
        self.room_messages.remove(rid);
        self.rooms.remove(rid);
        self.last_preference_id.remove(&sid);
        self.last_learning_episode.remove(&sid);
        self.room_multimodal_affect.remove(rid);
        self.workspace_by_room.remove(rid);
        self.last_global_workspace = None;
        self.neural_suite.global_workspace.last_broadcast = None;
        self.open_brain.environments.remove(rid);
        self.cameras.remove(rid);
        self.open_brain
            .environments
            .remove(&format!("camera:{rid}"));
        self.recent_identity_probes
            .retain(|k, _| !k.starts_with(&format!("{rid}:p:")));
        self.reminders
            .items
            .retain(|r| r.room_id.as_deref() != Some(rid));
        self.approvals
            .tickets
            .retain(|ticket| ticket.room_id.as_deref() != Some(rid));
        self.agent.purge_space(&sid);
        // 全局调试视图没有稳定的来源标签，清空瞬时读数，防止接口返还旧原文。
        self.last_hopfield_recall = None;
        self.last_set_attention = None;
        self.last_tom_belief = None;
        self.last_initiative_eval = None;
        self.last_route_prediction = None;
        self.last_open_route = None;
        self.last_turn_eou = None;
        let suite = &mut self.neural_suite;
        suite.sleep_candidates = None;
        suite.initiative.pending_outreach.remove(rid);
        suite.initiative.rooms.remove(rid);
        let prefix = turns::rhythm_key(rid, "");
        suite
            .turn_eou
            .speaker_profiles
            .retain(|key, _| !key.starts_with(&prefix));
        suite.turn_eou.replay_buffer.retain(|r| {
            !r.source_profile
                .as_ref()
                .is_some_and(|key| key.starts_with(&prefix))
        });
        suite
            .pref_buffer
            .records
            .retain(|r| r.live_space.as_ref() != Some(&sid));
        suite
            .pref_buffer
            .kto_samples
            .retain(|r| r.live_space.as_ref() != Some(&sid));
        suite
            .pref_buffer
            .dpo_pairs
            .retain(|r| r.live_space.as_ref() != Some(&sid));
        suite
            .tool_router
            .distill_buffer
            .retain(|r| r.live_space.as_ref() != Some(&sid));
        suite
            .bi_router
            .distill_buffer
            .retain(|r| r.live_space.as_ref() != Some(&sid));
        suite.propensity_log.records.retain(|r| r.space_id != rid);
        json!({
            "ok": true,
            "room_id":rid,
            "purged_traces": suite.hopfield.purge_room(rid),
            "purged_prospective_slots":suite.prospective.purge_room(rid),
            "purged_relational_schema":suite.relational_schema.purge_room(rid),
            "purged_tom_state":suite.theory_of_mind.purge_room(rid),
            "purged_mood_inertia":suite.mood_inertia_acc.purge_room(rid),
            "scope":"room_history_memory_media_pending_work_and_attributed_samples",
            "excluded":["shared_weights","unattributed_legacy_data","explicit_owner_notes","external_exports","submitted_requests"],
        })
    }
}

impl JarvisAppState {
    pub(super) fn recover_erasure(&self) -> io::Result<()> {
        if let Some(pending) = checkpoint::read_json::<Erasure>(&self.state_dir.join(PENDING))? {
            let mut guard = self.inner.try_lock().map_err(io::Error::other)?;
            self.finish_erasure(&mut guard, pending)?;
        }
        Ok(())
    }

    pub(super) fn purge(&self, g: &mut JarvisInner, rid: &str) -> io::Result<Value> {
        let path = self.state_dir.join(PENDING);
        if let Some(pending) = checkpoint::read_json::<Erasure>(&path)? {
            let same = pending.room == rid;
            let completed = self.finish_erasure(g, pending)?;
            if same {
                return Ok(completed);
            }
        }
        let pending = Erasure {
            room: rid.to_owned(),
            media: g.inbox.media.get(rid).cloned().unwrap_or_default(),
        };
        let tmp = path.with_extension("pending.tmp");
        checkpoint::stage(&tmp, &serde_json::to_vec(&pending)?)?;
        fs::rename(tmp, path)?;
        checkpoint::sync_dir(&self.state_dir)?;
        self.finish_erasure(g, pending)
    }

    fn finish_erasure(&self, g: &mut JarvisInner, pending: Erasure) -> io::Result<Value> {
        if pending.room.is_empty() || pending.room == CONSOLE_SPACE_ID {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid erasure scope",
            ));
        }
        let mut report = g.erase_room(&pending.room);
        self.persist_snapshot_and_reminders(g, now_epoch_ms())?;
        let mut removed = 0;
        for name in pending.media {
            if !g.inbox.media.values().any(|other| other.contains(&name)) {
                self.media_store.remove_safe(&name)?;
                removed += 1;
            }
        }
        if removed > 0 {
            checkpoint::sync_dir(&self.state_dir.join("media"))?;
        }
        fs::remove_file(self.state_dir.join(PENDING))?;
        checkpoint::sync_dir(&self.state_dir)?;
        report["purged_media"] = json!(removed);
        Ok(report)
    }
}

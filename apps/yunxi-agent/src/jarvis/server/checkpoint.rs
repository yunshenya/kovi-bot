// SPDX-License-Identifier: GPL-3.0-only
//! 两份快照均准备好并持久化提交标记后再发布。崩溃可发生在任一 rename 之间。
//! 仅接受固定文件名，启动和下次写入前完成中断的提交，不用默认状态覆盖坏数据。
use super::*;
use std::fs;
use std::io::{self, Write};
use std::sync::atomic::Ordering;

mod writer;
pub(super) use writer::Writer;

const FILES: [&str; 2] = ["jarvis-snapshot.json", "neural-suite.json"];
const JOURNAL: &str = "jarvis-checkpoint.pending";

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 扩展与运行时写入同一文件，同一提交标记覆盖去重状态与排队消息。
#[derive(Default, Deserialize)]
pub(super) struct SavedService {
    #[serde(default)]
    pub inbox: ingress::Inbox,
    #[serde(default)]
    pub outbox: outbox::Outbox,
    #[serde(default)]
    pub room_index: BTreeMap<String, RoomMeta>,
}
#[derive(Serialize)]
struct RuntimeFile {
    #[serde(flatten)]
    agent: AgentSnapshot,
    inbox: ingress::Inbox,
    outbox: outbox::Outbox,
    room_index: BTreeMap<String, RoomMeta>,
}

struct Auxiliary {
    reminders: ReminderStore,
    notes: NoteStore,
    approvals: ApprovalStore,
    persona: PersonaConfig,
}

struct Checkpoint {
    runtime: RuntimeFile,
    neural: NeuralBrainSuite,
    auxiliary: Option<Auxiliary>,
}

impl Checkpoint {
    fn capture(g: &JarvisInner, now: i64, include_auxiliary: bool) -> Box<Self> {
        Box::new(Self {
            runtime: RuntimeFile {
                agent: g.snapshot_with_expired_media(now),
                inbox: g.inbox.clone(),
                outbox: g.outbox.clone(),
                room_index: g.rooms.clone(),
            },
            neural: g.neural_suite.clone(),
            auxiliary: include_auxiliary.then(|| Auxiliary {
                reminders: g.reminders.clone(),
                notes: g.notes.clone(),
                approvals: g.approvals.clone(),
                persona: g.persona.clone(),
            }),
        })
    }

    fn save(&self, dir: &Path) -> io::Result<usize> {
        recover(dir)?;
        let runtime = serde_json::to_vec(&self.runtime)?;
        let neural = serde_json::to_vec(&self.neural)?;
        if let Some(aux) = &self.auxiliary {
            aux.reminders.save(&dir.join("reminders.json"))?;
            aux.notes.save(&dir.join("notes.json"))?;
            aux.approvals.save(&dir.join("approvals.json"))?;
            aux.persona.save(&dir.join("persona.json"))?;
        }
        stage_pair(dir, [&runtime, &neural])?;
        publish(dir)?;
        Ok(runtime.len() + neural.len())
    }
}

pub(super) fn read_service(dir: &Path) -> io::Result<SavedService> {
    Ok(read_json(&dir.join(FILES[0]))?.unwrap_or_default())
}

pub(super) fn load(dir: &Path) -> io::Result<(Option<AgentSnapshot>, Option<NeuralBrainSuite>)> {
    recover(dir)?;
    Ok((
        read_json(&dir.join(FILES[0]))?,
        read_json(&dir.join(FILES[1]))?,
    ))
}

pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub(super) fn stage(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn recover(dir: &Path) -> io::Result<()> {
    let Some(expected) = read_json::<[[u8; 32]; 2]>(&dir.join(JOURNAL))? else {
        return Ok(());
    };
    for (name, hash) in FILES.iter().zip(expected) {
        let dest = dir.join(name);
        let tmp = dest.with_extension("json.tmp");
        let source = if tmp.try_exists()? { &tmp } else { &dest };
        if digest(&fs::read(source)?) != hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("未完成的快照校验失败: {name}"),
            ));
        }
    }
    publish(dir)
}

fn publish(dir: &Path) -> io::Result<()> {
    for name in FILES {
        let dest = dir.join(name);
        let tmp = dest.with_extension("json.tmp");
        if tmp.try_exists()? {
            fs::rename(tmp, dest)?;
        }
    }
    sync_dir(dir)?;
    fs::remove_file(dir.join(JOURNAL))?;
    sync_dir(dir)
}

fn stage_pair(dir: &Path, pair: [&[u8]; 2]) -> io::Result<()> {
    for (name, bytes) in FILES.iter().zip(pair) {
        stage(&dir.join(name).with_extension("json.tmp"), bytes)?;
    }
    let tmp = dir.join("jarvis-checkpoint.pending.tmp");
    stage(&tmp, &serde_json::to_vec(&pair.map(digest))?)?;
    sync_dir(dir)?;
    fs::rename(tmp, dir.join(JOURNAL))?;
    sync_dir(dir)
}

impl JarvisInner {
    /// 运行时空间是唯一来源。旧快照可缺少索引，不从全局历史推断房间或补发事件。
    pub(super) fn restore_room_index(
        &mut self,
        mut saved: BTreeMap<String, RoomMeta>,
    ) -> io::Result<()> {
        for (id, state) in &self.agent.spaces {
            if self.rooms.contains_key(&id.0) {
                continue;
            }
            let space = &state.space;
            let group = space.kind == SpaceKind::Group;
            let meta = saved.remove(&id.0).unwrap_or_else(|| RoomMeta {
                id: id.0.clone(),
                title: id.0.clone(),
                platform: match space.platform {
                    PlatformKind::Qq => "qq",
                    PlatformKind::Minecraft => "minecraft",
                    PlatformKind::VoiceCall => "voice_call",
                    PlatformKind::LocalCli => "local_cli",
                    PlatformKind::Workshop => id
                        .0
                        .split(':')
                        .next()
                        .filter(|tag| matches!(*tag, "discord" | "dingtalk" | "wecom" | "feishu"))
                        .unwrap_or("web"),
                }
                .into(),
                is_group: group,
                member_count: space.member_count.unwrap_or(2),
            });
            if space.id != *id || meta.id != id.0 || meta.is_group != group {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "房间索引和运行时空间不一致",
                ));
            }
            self.rooms.insert(id.0.clone(), meta);
        }
        Ok(())
    }
}

impl JarvisAppState {
    /// 持有业务锁直至写线程确认。关机、擦除等提交点还须同步独立配置和提醒。
    pub(super) fn persist_snapshot_and_reminders(
        &self,
        guard: &JarvisInner,
        now_ms: i64,
    ) -> io::Result<()> {
        self.save_state(guard, now_ms, true)
    }

    /// 成功响应必须覆盖已有的排队快照。取消不应创建笔记、审批等无关文件。
    pub(super) fn persist_cancel_for_api(
        &self,
        guard: &JarvisInner,
        now_ms: i64,
    ) -> Result<(), StatusCode> {
        self.save_state(guard, now_ms, false)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }

    fn save_state(
        &self,
        guard: &JarvisInner,
        now_ms: i64,
        include_auxiliary: bool,
    ) -> io::Result<()> {
        self.snapshots.advance();
        let snapshot = Checkpoint::capture(guard, now_ms, include_auxiliary);
        let result = self
            .snapshots
            .barrier(snapshot)
            .and_then(|_| self.clear_input_journal());
        self.finish_write(result)
    }

    fn finish_write(&self, result: io::Result<()>) -> io::Result<()> {
        self.snapshot_write_failed
            .store(result.is_err(), Ordering::Relaxed);
        if let Err(err) = &result {
            eprintln!("[yunxi-jarvis] 保存运行状态失败: {err}");
        }
        result
    }

    /// 周期快照只写主文件对。独立配置在业务变更点原子保存，不能用旧副本回刷。
    /// 接收新消息或处理取消时无需等待这个 future，也不会先清掉尚未覆盖的入站日志。
    pub(super) async fn save_latest(&self) -> io::Result<()> {
        let permit = self.snapshots.background.clone().lock_owned().await;
        let (revision, through, rx) = {
            let g = self.inner.lock().await;
            let snapshot = Checkpoint::capture(&g, now_epoch_ms(), false);
            let revision = self.snapshots.advance();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let failed = self.snapshot_write_failed.clone();
            if let Err(err) = self.snapshots.submit(snapshot, move |result| {
                // 即使等待方已经断开，失败也必须影响就绪探针。成功仅由最新完成者确认。
                if result.is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
                drop(permit);
                let _ = tx.send(result);
            }) {
                return self.finish_write(Err(err));
            }
            (revision, g.inbox.sequence(), rx)
        };
        let result = rx.await.unwrap_or_else(|_| Err(writer::stopped()));
        let g = self.inner.lock().await;
        if !self.snapshots.current(revision) {
            // 新的持久提交或入站错误有权决定健康状态和日志边界。
            return result;
        }
        self.finish_write(result.and_then(|_| {
            if g.inbox.sequence() == through {
                self.clear_input_journal()?;
            }
            Ok(())
        }))
    }

    pub(super) fn persist_for_api(
        &self,
        guard: &JarvisInner,
        now_ms: i64,
    ) -> Result<(), StatusCode> {
        self.persist_snapshot_and_reminders(guard, now_ms)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_pair_finishes_or_rejects_corruption() {
        let root = std::env::temp_dir().join(format!(
            "yunxi-checkpoint-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        fs::create_dir(&root).unwrap();
        let snap = root.join(FILES[0]);
        let neural = root.join(FILES[1]);
        fs::write(&neural, b"old").unwrap();
        let data: [&[u8]; 2] = [b"snapshot", b"suite"];
        stage_pair(&root, data).unwrap();
        fs::rename(snap.with_extension("json.tmp"), &snap).unwrap();
        recover(&root).unwrap();
        assert_eq!(fs::read(&neural).unwrap(), b"suite");
        assert_eq!(fs::read(&snap).unwrap(), b"snapshot");
        assert!(!root.join(JOURNAL).exists());
        recover(&root).unwrap();

        stage_pair(&root, [b"next", b"next-suite"]).unwrap();
        fs::write(neural.with_extension("json.tmp"), b"truncated").unwrap();
        assert_eq!(
            recover(&root).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&snap).unwrap(), b"snapshot");
        assert!(root.join(JOURNAL).exists());
        fs::remove_dir_all(root).unwrap();
    }
}

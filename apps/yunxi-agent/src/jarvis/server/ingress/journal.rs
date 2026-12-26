// SPDX-License-Identifier: GPL-3.0-only
//! 平台受理与下一次快照之间的有限恢复日志。只在持有 inner 锁时修改。
//! 不保存平台的原始 JSON、图床链接或图像字节。未确认的临时文件不参与恢复。
use super::*;
use std::{fs, io, io::Write};

const FILE: &str = "jarvis-ingress.json";
const TEMP: &str = "jarvis-ingress.json.tmp";
const MAX_EVENTS: usize = 64;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Accepted {
    sequence: u64,
    at_ms: i64,
    message: NormalizedInbound,
    origin: Origin,
    key: [u8; 32],
    image: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    events: Vec<Accepted>,
    checksum: [u8; 32],
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "入站恢复日志校验失败")
}

fn digest(events: &[Accepted]) -> io::Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(events)?).into())
}

fn read(dir: &Path) -> io::Result<Vec<Accepted>> {
    let path = dir.join(FILE);
    match fs::metadata(&path) {
        Ok(meta) if meta.len() > MAX_BYTES as u64 => return Err(invalid()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let Some(journal) = checkpoint::read_json::<Journal>(&path)? else {
        return Ok(Vec::new());
    };
    let events = journal.events;
    if events.is_empty()
        || events.len() > MAX_EVENTS
        || events.windows(2).any(|w| w[0].sequence >= w[1].sequence)
        || events
            .iter()
            .any(|e| e.sequence == 0 || e.origin.message_id.is_none())
        || digest(&events)? != journal.checksum
    {
        return Err(invalid());
    }
    Ok(events)
}

fn encode(events: Vec<Accepted>) -> io::Result<Vec<u8>> {
    let checksum = digest(&events)?;
    Ok(serde_json::to_vec(&Journal { events, checksum })?)
}

fn stage(dir: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(TEMP);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let publish = || -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, dir.join(FILE))?;
        checkpoint::sync_dir(dir)
    };
    if let Err(err) = publish() {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn unlink(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

impl JarvisAppState {
    pub(in crate::jarvis::server) fn has_uncheckpointed_input(&self) -> bool {
        self.state_dir.join(FILE).try_exists().unwrap_or(true)
    }

    pub(in crate::jarvis::server) fn clear_input_journal(&self) -> io::Result<()> {
        let dir = &self.state_dir;
        if unlink(&dir.join(FILE))? {
            checkpoint::sync_dir(dir)?;
        }
        Ok(())
    }

    pub(in crate::jarvis::server) fn journal_input(
        &self,
        guard: &JarvisInner,
        message: &NormalizedInbound,
        admission: &Admission,
        image: bool,
    ) -> io::Result<()> {
        if admission.origin.message_id.is_none() {
            return Ok(());
        }
        let dir = &self.state_dir;
        let mut events = read(dir)?;
        let now = guard.clock(now_epoch_ms());
        let accepted = || -> io::Result<Accepted> {
            Ok(Accepted {
                sequence: guard.inbox.sequence.checked_add(1).ok_or_else(invalid)?,
                at_ms: now,
                message: message.clone(),
                origin: admission.origin.clone(),
                key: admission.hash,
                image,
            })
        };
        if events
            .last()
            .is_some_and(|last| last.sequence > guard.inbox.sequence)
        {
            return Err(invalid());
        }
        events.push(accepted()?);
        let full = events.len() > MAX_EVENTS;
        let mut bytes = encode(events)?;
        if full || bytes.len() > MAX_BYTES {
            bytes = encode(vec![accepted()?])?;
            if bytes.len() > MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "入站事件超过恢复上限",
                ));
            }
            // 快照失败时绝不淘汰尚未收录的旧事件。
            self.persist_cancel_for_api(guard, now)
                .map_err(|_| io::Error::other("无法轮换入站日志"))?;
        }
        stage(dir, &bytes)
    }

    pub(in crate::jarvis::server) fn recover_inputs(&self) -> io::Result<()> {
        let dir = &self.state_dir;
        if unlink(&dir.join(TEMP))? {
            checkpoint::sync_dir(dir)?;
        }
        let events = read(dir)?;
        if events.is_empty() {
            return Ok(());
        }
        let mut guard = self.inner.try_lock().map_err(io::Error::other)?;
        for event in events {
            // 可能已原子发布快照，但在删除日志前断电。已提交的 ID 不得再次观察。
            if event.sequence <= guard.inbox.sequence {
                continue;
            }
            guard.inbox.sequence = event.sequence - 1;
            let id =
                guard
                    .inbox
                    .accept(&event.message.room_id, event.origin, event.key, event.at_ms);
            Self::observe_input(
                &mut guard,
                &event.message,
                None,
                id,
                event.at_ms,
                false,
                event.image,
            );
        }
        Ok(())
    }
}

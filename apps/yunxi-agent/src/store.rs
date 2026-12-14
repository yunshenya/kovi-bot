// SPDX-License-Identifier: GPL-3.0-only
//! 合成世界专用。本机每个槽一个写者，锁文件固定，快照可原子替换。
//! 摘要检测损坏及意外覆盖，不提供针对同一系统用户的身份认证。
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Error, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

const DIR: &str = "target/yunxi-lab";
const VERSION: u32 = 1;
const MAX_SNAPSHOT: u64 = 16 << 20;
const MAX_EXPORT: usize = 256 << 20;
type Hash = [u8; 32];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u32,
    slot: String,
    sha256: Hash,
    // 对序列化原文做摘要，避免二次编码改变浮点数或字段顺序。
    snapshot: String,
}

pub(crate) struct Store {
    slot: String,
    previous: Cell<Option<Hash>>,
    _lock: File,
}

impl Store {
    pub(crate) fn open(name: &str) -> io::Result<Self> {
        let lock_path = slot_path(name)?.with_extension("lock");
        check_file(&lock_path, 0)?;
        let lock = writable().create(true).truncate(false).open(lock_path)?;
        lock.try_lock()?;
        Ok(Self {
            slot: name.to_owned(),
            previous: Cell::new(None),
            _lock: lock,
        })
    }

    pub(crate) fn load<T: DeserializeOwned>(&self) -> io::Result<Option<T>> {
        self.previous.set(None);
        let Some(bytes) = read_checkpoint(&slot_path(&self.slot)?.with_extension("json"))? else {
            return Ok(None);
        };
        let data: Checkpoint = serde_json::from_slice(&bytes)?;
        if data.version != VERSION
            || data.slot != self.slot
            || digest(data.snapshot.as_bytes()) != data.sha256
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "实验快照版本、槽名或摘要不匹配",
            ));
        }
        let value = serde_json::from_str(&data.snapshot)?;
        self.previous.set(Some(digest(&bytes)));
        Ok(Some(value))
    }

    pub(crate) fn save<T: Serialize>(&self, snapshot: &T) -> io::Result<()> {
        let snapshot = serde_json::to_string(snapshot)?;
        let bytes = serde_json::to_vec(&Checkpoint {
            version: VERSION,
            slot: self.slot.clone(),
            sha256: digest(snapshot.as_bytes()),
            snapshot,
        })?;
        if bytes.len() as u64 > MAX_SNAPSHOT {
            return Err(Error::new(ErrorKind::FileTooLarge, "实验快照超过 16 MiB"));
        }
        publish(
            &slot_path(&self.slot)?.with_extension("json"),
            &bytes,
            self.previous.get(),
        )?;
        self.previous.set(Some(digest(&bytes)));
        Ok(())
    }

    pub(crate) fn export<T: Serialize>(name: &str, rows: &[T]) -> io::Result<PathBuf> {
        let mut batch = Export::default();
        for row in rows {
            batch.push(row)?;
        }
        batch.finish(name)
    }
}

#[derive(Default)]
pub(crate) struct Export(Vec<u8>);

impl Export {
    pub(crate) fn push(&mut self, row: &impl Serialize) -> io::Result<()> {
        serde_json::to_writer(&mut self.0, row)?;
        self.0.push(b'\n');
        if self.0.len() > MAX_EXPORT {
            return Err(Error::new(ErrorKind::FileTooLarge, "经验导出超过 256 MiB"));
        }
        Ok(())
    }
    pub(crate) fn finish(self, name: &str) -> io::Result<PathBuf> {
        let path = slot_path(name)?.with_extension("jsonl");
        publish(&path, &self.0, None)?;
        Ok(path)
    }
}

fn digest(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

fn slot_path(name: &str) -> io::Result<PathBuf> {
    if !(1..=64).contains(&name.len())
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "槽名只允许 1–64 个 ASCII 字母、数字、下划线或短横线",
        ));
    }
    for dir in ["target", DIR] {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(dir) {
            Ok(()) => {
                #[cfg(unix)]
                File::open(if dir == DIR { "target" } else { "." })?.sync_all()?;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "实验目录不接受符号链接或普通文件",
            ));
        }
    }
    Ok(Path::new(DIR).join(name))
}

fn writable() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts
}

fn check_file(path: &Path, limit: u64) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidData, "实验存储只接受普通文件"));
    }
    if meta.len() > limit {
        return Err(Error::new(ErrorKind::FileTooLarge, "实验文件过大"));
    }
    Ok(true)
}

fn read_checkpoint(path: &Path) -> io::Result<Option<Vec<u8>>> {
    if !check_file(path, MAX_SNAPSHOT)? {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_SNAPSHOT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SNAPSHOT {
        return Err(ErrorKind::FileTooLarge.into());
    }
    Ok(Some(bytes))
}

// 新文件用 hard_link 发布，目标已存在时原子失败。只有成功读过且未改变的
// 既有快照才走 rename。崩溃残留的临时文件不会被加载或覆盖。
fn publish(path: &Path, bytes: &[u8], previous: Option<Hash>) -> io::Result<()> {
    for index in 0..128 {
        let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), index));
        let mut file = match writable().create_new(true).open(&temp) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let commit = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            if let Some(expected) = previous {
                if read_checkpoint(path)?.as_deref().map(digest) != Some(expected) {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "实验快照已变化，拒绝覆盖",
                    ));
                }
                fs::rename(&temp, path)
            } else {
                fs::hard_link(&temp, path)
            }
        })();
        if commit.is_err() || previous.is_none() {
            fs::remove_file(&temp)?;
        }
        commit?;
        #[cfg(unix)]
        File::open(DIR)?.sync_all()?;
        return Ok(());
    }
    Err(Error::new(ErrorKind::AlreadyExists, "无法分配实验临时文件"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(tag: &str) -> String {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("test-{}-{tag}-{nonce}", std::process::id())
    }

    #[test]
    fn lock_survives_replacement_and_restart_requires_loading() -> io::Result<()> {
        let name = slot("save");
        let path = slot_path(&name)?;
        let store = Store::open(&name)?;
        assert_eq!(store.load::<u32>()?, None);
        store.save(&3)?;
        store.save(&4)?;
        assert!(Store::open(&name).is_err());
        drop(store);
        let store = Store::open(&name)?;
        assert!(store.save(&5).is_err());
        assert_eq!(store.load::<u32>()?, Some(4));
        fs::write(path.with_extension("json"), "foreign")?;
        assert!(store.save(&6).is_err());
        assert_eq!(fs::read(path.with_extension("json"))?, b"foreign");
        drop(store);
        fs::remove_file(path.with_extension("json"))?;
        fs::remove_file(path.with_extension("lock"))
    }

    #[test]
    fn rejects_corrupt_incompatible_and_oversized_checkpoints() -> io::Result<()> {
        let name = slot("verify");
        let path = slot_path(&name)?.with_extension("json");
        let store = Store::open(&name)?;
        store.save(&3)?;
        let mut data: Checkpoint = serde_json::from_slice(&fs::read(&path)?)?;
        data.snapshot = "4".into();
        fs::write(&path, serde_json::to_vec(&data)?)?;
        assert!(store.load::<u32>().is_err());
        data.snapshot = "3".into();
        data.version += 1;
        fs::write(&path, serde_json::to_vec(&data)?)?;
        assert!(store.load::<u32>().is_err());
        writable().open(&path)?.set_len(MAX_SNAPSHOT + 1)?;
        assert_eq!(
            store.load::<u32>().unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        drop(store);
        fs::remove_file(&path)?;
        fs::remove_file(path.with_extension("lock"))
    }

    #[test]
    fn export_is_confined_and_never_replaces_a_file() -> io::Result<()> {
        for bad in ["", ".", "../outside", "abc.json", "a/b", "空"] {
            assert!(slot_path(bad).is_err());
        }
        let name = slot("rows");
        let path = Store::export(&name, &[1, 2])?;
        assert_eq!(
            Store::export(&name, &[3]).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path)?, b"1\n2\n");
        fs::remove_file(path)
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_redirect_a_lock_or_a_read() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let name = slot("links");
        let path = slot_path(&name)?;
        let lock = path.with_extension("lock");
        let state = path.with_extension("json");
        symlink("missing", &lock)?;
        assert!(Store::open(&name).is_err());
        fs::remove_file(&lock)?;
        let store = Store::open(&name)?;
        symlink("missing", &state)?;
        assert_eq!(
            store.load::<u32>().unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        drop(store);
        fs::remove_file(state)?;
        fs::remove_file(lock)
    }
}

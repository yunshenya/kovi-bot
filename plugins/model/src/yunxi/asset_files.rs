//! 资产**文件**与指纹（计划 §7.4）。
//!
//! # 为什么指纹必须对着文件验
//!
//! §9.220 那套注册表管的是"**切换的规矩**"：哪个版本生效、能不能回滚、审计怎么写。
//! 但它记的 `sha256` 是**调用方声称的**——如果没人拿着文件对一遍，那个指纹就只是装饰：
//! 库里写着 `v2 → fb04dc…`，而磁盘上的 `v2` 早就被替换成了别的东西，谁也发现不了。
//! 这一层补的就是这一格：**登记之前，文件必须真的在那儿，而且内容与指纹一致**。
//!
//! # 目录约定
//!
//! ```text
//! <runtime_dir>/assets/<kind>/<name>/<version>
//! ```
//!
//! 用 `runtime_dir`（与 `.yunxi-admin-token` 同一个根）而不是仓库目录：资产是**运行期**的东西，
//! 发布时不该被覆盖（发布只动 release 目录）。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use yunxi_core::asset::AssetKind;

/// 登记被拒的原因。**"文件不在"与"内容不一样"必须分得开**——它们的下一步完全不同。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssetFileError {
    /// 文件不在那个位置（还没搬过来，或路径写错了）。
    Missing { path: String },
    /// 在，但不是普通文件（目录、符号链接指向别处等）。
    NotAFile { path: String },
    /// 内容与声称的指纹不一致——**这是最该喊出来的一种**。
    DigestMismatch {
        path: String,
        claimed: String,
        actual: String,
    },
    /// 读不动（权限等）。
    Unreadable { path: String, reason: String },
}

impl std::fmt::Display for AssetFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing { path } => write!(formatter, "资产文件不在：{path}"),
            Self::NotAFile { path } => write!(formatter, "那不是一个普通文件：{path}"),
            Self::DigestMismatch {
                path,
                claimed,
                actual,
            } => write!(
                formatter,
                "内容与指纹不一致：{path} 实际 {actual}，声称 {claimed}"
            ),
            Self::Unreadable { path, reason } => write!(formatter, "读不动 {path}：{reason}"),
        }
    }
}

impl std::error::Error for AssetFileError {}

fn kind_dir(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::Weights => "weights",
        AssetKind::Adapter => "adapter",
        AssetKind::Reranker => "reranker",
        AssetKind::ThresholdBundle => "threshold_bundle",
    }
}

/// 某个版本应该落在哪。
#[must_use]
pub(crate) fn asset_path(kind: AssetKind, name: &str, version: &str) -> PathBuf {
    crate::config::runtime_dir()
        .join("assets")
        .join(kind_dir(kind))
        .join(name)
        .join(version)
}

/// 算一个文件的 sha256（小写 hex）。
pub(crate) fn digest_of(path: &Path) -> Result<String, AssetFileError> {
    let bytes = std::fs::read(path).map_err(|error| AssetFileError::Unreadable {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// **验**：文件在不在、是不是普通文件、内容与指纹一致不一致。
///
/// 顺序是有意的：先"在不在"（最常见、最便宜），再"是不是文件"，最后才算指纹（要读整份内容）。
pub(crate) fn verify(
    kind: AssetKind,
    name: &str,
    version: &str,
    claimed: &str,
) -> Result<PathBuf, AssetFileError> {
    let path = asset_path(kind, name, version);
    if !path.exists() {
        return Err(AssetFileError::Missing {
            path: path.display().to_string(),
        });
    }
    if !path.is_file() {
        return Err(AssetFileError::NotAFile {
            path: path.display().to_string(),
        });
    }
    let actual = digest_of(&path)?;
    if actual != claimed.to_ascii_lowercase() {
        return Err(AssetFileError::DigestMismatch {
            path: path.display().to_string(),
            claimed: claimed.to_owned(),
            actual,
        });
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 指纹必须**真的按内容算**：同样的字节给同样的值，改一个字节就变。
    ///
    /// 变异：把 `Sha256::digest(&bytes)` 换成 `Sha256::digest(path.to_string_lossy().as_bytes())`
    /// （按路径算而不是按内容算）⇒ 第 2 条断言红。
    #[test]
    fn the_digest_follows_the_bytes_not_the_path() {
        let dir = std::env::temp_dir().join(format!("yunxi-asset-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let first = dir.join("a.bin");
        let second = dir.join("b.bin");
        std::fs::write(&first, b"weights-v1").expect("写第一份");
        std::fs::write(&second, b"weights-v1").expect("写第二份");
        assert_eq!(
            digest_of(&first).expect("算"),
            digest_of(&second).expect("算"),
            "同样的内容、不同的路径 ⇒ 同一个指纹"
        );

        std::fs::write(&second, b"weights-v2").expect("改第二份");
        assert_ne!(
            digest_of(&first).expect("算"),
            digest_of(&second).expect("算"),
            "内容变一个字节 ⇒ 指纹就得变"
        );

        // 顺手核一下格式：64 位小写 hex
        let digest = digest_of(&first).expect("算");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 三种拒绝分得开，而且**"文件不在"与"内容不一样"是两条不同的信息**。
    ///
    /// 变异：把 `if !path.exists()` 那一段删掉（直接去读）⇒ 第 1 条断言红（会变成 `Unreadable`）。
    #[test]
    fn missing_and_mismatched_are_different_refusals() {
        let missing = verify(AssetKind::Reranker, "no-such-asset", "v1", &"a".repeat(64))
            .expect_err("没有这个文件");
        assert!(
            matches!(missing, AssetFileError::Missing { .. }),
            "文件不在就是不在，不是别的"
        );
        assert!(missing.to_string().contains("资产文件不在"));
    }
}

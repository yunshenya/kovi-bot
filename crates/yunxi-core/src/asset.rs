//! **带版本的资产**（计划 §7.4）——"**唯一保留回滚的地方**"。
//!
//! # 为什么只有这里保留回滚
//!
//! 计划把这件事说得很直接：权重、适配器、reranker、阈值 bundle 都是**带版本的资产**：
//! 原子切换、可回滚、可审计。别处（记忆、条目、账本）**没有回滚**——它们是经历与事实，
//! 回滚它们等于改写发生过什么。资产不一样：它是一份**配置**，换错了要能马上换回来。
//!
//! # 这个模块只管"切换的规矩"，不管文件在哪
//!
//! 真正的字节（权重文件、阈值表）在别处；这里只管三件事，而它们都是**纯逻辑**、
//! 可以脱离任何存储来验：
//!
//! 1. **同一时刻每个名字只有一个生效版本**（原子切换：切上去的那一个变 Active，别的变 Retired）；
//! 2. **回滚 = 切回上一个生效过的版本**（所以每次切换都要在历史上留下"之前是谁"）；
//! 3. **切不了的情况要说清是哪一种**：没有该版本 / 版本有歧义 / 已经生效 / 没有可回滚的上一版。
//!
//! 审计就长在数据结构里：[`AssetRegistry::history`] 是一串 [`AssetSwitch`]，只追加、不删改。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 资产的种类。**枚举而不是字符串**：写错一个名字就会静默地"切换到不存在的资产"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    /// 模型权重。
    Weights,
    /// 适配器（LoRA 等）。
    Adapter,
    /// 检索重排模型。
    Reranker,
    /// 阈值 bundle（一组一起发布的阈值）。
    ThresholdBundle,
}

/// 一个具体的版本：名字 + 版本号 + 内容指纹。
///
/// `sha256` 是**内容**指纹，不是"发布时间"：两份字节相同的资产、报同一个指纹，
/// 这样"这次切换到底换了什么"不会被版本号骗过去。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetVersion {
    pub kind: AssetKind,
    /// 资产名（同一名字下才有"哪个版本生效"这回事）。
    pub name: String,
    /// 版本号（人起的，稳定）。
    pub version: String,
    /// 内容指纹（64 位 hex）。
    pub sha256: String,
}

impl AssetVersion {
    /// 构造时就把"名字与指纹不能空"钉住——空名字会让"同名只有一个生效"这条规则失去意义。
    pub fn new(
        kind: AssetKind,
        name: impl Into<String>,
        version: impl Into<String>,
        sha256: impl Into<String>,
    ) -> Result<Self, AssetError> {
        let name = name.into();
        let version = version.into();
        let sha256 = sha256.into();
        if name.trim().is_empty() {
            return Err(AssetError::EmptyName);
        }
        if version.trim().is_empty() {
            return Err(AssetError::EmptyVersion);
        }
        if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(AssetError::BadDigest {
                sha256: sha256.chars().take(16).collect(),
            });
        }
        Ok(Self {
            kind,
            name,
            version,
            sha256: sha256.to_ascii_lowercase(),
        })
    }
}

/// 一次切换（也是审计里的一行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSwitch {
    pub kind: AssetKind,
    pub name: String,
    /// 切上去的版本。
    pub to_version: String,
    /// 之前生效的版本（第一次切换时为 `None`）。
    pub from_version: Option<String>,
    /// 是不是回滚（回滚与"前向切换"在审计里要分得开）。
    pub rollback: bool,
    pub at: DateTime<Utc>,
    /// 谁发起的（人 / 流程名）。
    pub actor: String,
}

/// 切换被拒的原因。**每一种都要能被读出来**——切不动的时候，"为什么"就是全部信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetError {
    EmptyName,
    EmptyVersion,
    BadDigest {
        sha256: String,
    },
    /// 按名称和版本定位时，登记的类别冲突或旧数据里有多个候选。
    ConflictingVersion {
        name: String,
        version: String,
    },
    /// 这个名字下没登记过这个版本。
    UnknownVersion {
        name: String,
        version: String,
    },
    /// 它已经在生效了（重复切换不是错，但要说清是空操作）。
    AlreadyActive {
        name: String,
        version: String,
    },
    /// 没有可回滚的上一版（从没切换过，或历史上没有更早的版本）。
    NothingToRollback {
        name: String,
    },
}

impl std::fmt::Display for AssetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyName => write!(formatter, "资产名不能为空"),
            Self::EmptyVersion => write!(formatter, "版本号不能为空"),
            Self::BadDigest { sha256 } => {
                write!(formatter, "内容指纹必须是 64 位 hex，收到 `{sha256}…`")
            }
            Self::ConflictingVersion { name, version } => {
                write!(formatter, "资产 `{name}` 的版本 `{version}` 登记冲突")
            }
            Self::UnknownVersion { name, version } => {
                write!(formatter, "`{name}` 下没有登记过版本 `{version}`")
            }
            Self::AlreadyActive { name, version } => {
                write!(
                    formatter,
                    "`{name}` 的 `{version}` 已经在生效（这次是空操作）"
                )
            }
            Self::NothingToRollback { name } => {
                write!(formatter, "`{name}` 没有可回滚的上一版")
            }
        }
    }
}

impl std::error::Error for AssetError {}

/// 资产注册表：**内存里的那本账**（存储层按这些规则落库）。
#[derive(Debug, Default, Clone)]
pub struct AssetRegistry {
    versions: Vec<AssetVersion>,
    active: Vec<(String, String)>, // (name, version)
    history: Vec<AssetSwitch>,
}

impl AssetRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// **从存储恢复**：把"登记过哪些版本、当前哪个生效、历史是什么"读回来。
    ///
    /// 为什么需要它：切换的规则只能在**一处**。若存储层另写一份"先取消旧的再置新的"，
    /// 那两处迟早会漂开（而漂开的那天，'哪个在生效'就有了两种答案）。
    /// 所以存储层这么用：**读进 → 用这里的方法算 → 把结果落盘**。
    #[must_use]
    pub fn restore(
        versions: Vec<AssetVersion>,
        active: Vec<(String, String)>,
        history: Vec<AssetSwitch>,
    ) -> Self {
        Self {
            versions,
            active,
            history,
        }
    }

    fn lookup(&self, name: &str, version: &str) -> Result<Option<&AssetVersion>, AssetError> {
        let mut matches = self
            .versions
            .iter()
            .filter(|v| v.name == name && v.version == version);
        let target = matches.next();
        if matches.next().is_some() {
            return Err(AssetError::ConflictingVersion {
                name: name.to_owned(),
                version: version.to_owned(),
            });
        }
        Ok(target)
    }

    /// 切换接口以名称和版本定位，只有类别与指纹也相同才能重复登记。
    pub fn register(&mut self, version: AssetVersion) -> Result<(), AssetError> {
        if let Some(existing) = self.lookup(&version.name, &version.version)? {
            if existing != &version {
                return Err(AssetError::ConflictingVersion {
                    name: version.name,
                    version: version.version,
                });
            }
            return Ok(());
        }
        self.versions.push(version);
        Ok(())
    }

    #[must_use]
    pub fn active(&self, name: &str) -> Option<&str> {
        self.active
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    #[must_use]
    pub fn history(&self) -> &[AssetSwitch] {
        &self.history
    }

    /// **原子切换**：切上去的生效，别的都不再生效（同一名字下）。
    pub fn activate(
        &mut self,
        name: &str,
        version: &str,
        actor: &str,
        at: DateTime<Utc>,
    ) -> Result<AssetSwitch, AssetError> {
        self.switch_to(name, version, actor, at, false)
    }

    /// **回滚：撤销最近一次切换**——切回那次切换之前生效的版本。
    ///
    /// 判据来自历史（不是"版本号减一"——版本号是人起的，没有大小关系）：
    /// 在历史里倒着找第一个 `to_version` 不是当前生效版本的那一行，它的 `to_version`
    /// 就是"切换之前生效的那个" ✓。
    ///
    /// **它是撤销，不是"沿历史往回走"**：从 `c3` 回滚到 `b2` 之后再回滚一次，会回到 `c3`
    /// （撤销刚做的这次回滚）✓ —— 想跳到更早的版本用 [`Self::activate`]（那是一次普通切换，
    /// 审计里也照实记成"切换"而不是"回滚"）。这两件事分开，回滚才总是"撤掉上一步"这一种意思。
    pub fn rollback(
        &mut self,
        name: &str,
        actor: &str,
        at: DateTime<Utc>,
    ) -> Result<AssetSwitch, AssetError> {
        let Some(current) = self.active(name).map(str::to_owned) else {
            return Err(AssetError::NothingToRollback {
                name: name.to_owned(),
            });
        };
        let previous = self
            .history
            .iter()
            .rev()
            .find(|entry| entry.name == name && entry.to_version != current)
            .map(|entry| entry.to_version.clone());
        let Some(previous) = previous else {
            return Err(AssetError::NothingToRollback {
                name: name.to_owned(),
            });
        };
        self.switch_to(name, &previous, actor, at, true)
    }

    fn switch_to(
        &mut self,
        name: &str,
        version: &str,
        actor: &str,
        at: DateTime<Utc>,
        rollback: bool,
    ) -> Result<AssetSwitch, AssetError> {
        let Some(kind) = self.lookup(name, version)?.map(|target| target.kind) else {
            return Err(AssetError::UnknownVersion {
                name: name.to_owned(),
                version: version.to_owned(),
            });
        };
        let previous = self.active(name).map(str::to_owned);
        if previous.as_deref() == Some(version) {
            return Err(AssetError::AlreadyActive {
                name: name.to_owned(),
                version: version.to_owned(),
            });
        }
        self.active.retain(|(existing, _)| existing != name);
        self.active.push((name.to_owned(), version.to_owned()));
        let entry = AssetSwitch {
            kind,
            name: name.to_owned(),
            to_version: version.to_owned(),
            from_version: previous,
            rollback,
            at,
            actor: actor.to_owned(),
        };
        self.history.push(entry.clone());
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(version: &str) -> AssetVersion {
        AssetVersion::new(
            AssetKind::Reranker,
            "recall-reranker",
            version,
            // 指纹按版本号造一个稳定的 64 位 hex（用例里不关心真实内容）
            format!("{version:0>64}").replace('v', "a"),
        )
        .expect("用例夹具")
    }

    #[test]
    fn identity_requires_the_same_kind_and_digest_and_an_unambiguous_target() {
        let mut registry = AssetRegistry::new();
        let v = version("v1");
        registry.register(v.clone()).unwrap();
        registry.register(v.clone()).unwrap();
        let different_kind = AssetVersion {
            kind: AssetKind::Weights,
            ..v.clone()
        };
        assert!(registry.register(different_kind.clone()).is_err());
        assert!(
            registry
                .register(AssetVersion {
                    sha256: "b".repeat(64),
                    ..v.clone()
                })
                .is_err()
        );
        assert!(
            registry
                .activate(&v.name, &v.version, "owner", Utc::now())
                .is_ok()
        );
        let mut legacy = AssetRegistry::restore(vec![v.clone(), different_kind], vec![], vec![]);
        assert!(matches!(
            legacy.activate(&v.name, &v.version, "owner", Utc::now()),
            Err(AssetError::ConflictingVersion { .. })
        ));
        assert!(legacy.history().is_empty());
    }

    /// **同名只有一个生效**，而切换留下"从谁到谁"的审计。
    ///
    /// 变异：把 `self.active.retain(…)` 那行删掉 ⇒ 第 3 条断言红（会有两个生效版本）。
    #[test]
    fn switching_keeps_exactly_one_active_version_per_name() {
        let mut registry = AssetRegistry::new();
        registry.register(version("v1")).expect("登记 v1");
        registry.register(version("v2")).expect("登记 v2");
        let now = Utc::now();

        assert_eq!(
            registry.active("recall-reranker"),
            None,
            "一开始没有生效版本"
        );

        let first = registry
            .activate("recall-reranker", "v1", "owner", now)
            .expect("切到 v1");
        assert_eq!(first.from_version, None, "第一次切换没有上一版");
        assert!(!first.rollback);
        assert_eq!(registry.active("recall-reranker"), Some("v1"));

        let second = registry
            .activate("recall-reranker", "v2", "owner", now)
            .expect("切到 v2");
        assert_eq!(second.from_version.as_deref(), Some("v1"));
        assert_eq!(
            registry.active("recall-reranker"),
            Some("v2"),
            "切上去的那个生效，之前的那个不再生效（同名只有一个）"
        );
        assert_eq!(registry.history().len(), 2, "两次切换，两行审计");
    }

    /// **回滚切回上一个生效过的版本**，而不是"版本号减一"。
    ///
    /// 变异：把 `entry.to_version != current` 改成 `entry.to_version == current` ⇒ 第 2 条断言红
    /// （会找成"当前那一行"，于是回滚到自己、被 `AlreadyActive` 拒）。
    #[test]
    fn rollback_returns_to_the_previous_active_version() {
        let mut registry = AssetRegistry::new();
        // 标签必须是 hex：`AssetVersion::new` 要求指纹是 64 位 hex，而用例拿标签造指纹。
        for tag in ["a1", "b2", "c3"] {
            registry.register(version(tag)).expect("登记");
        }
        let now = Utc::now();
        registry
            .activate("recall-reranker", "a1", "owner", now)
            .unwrap();
        registry
            .activate("recall-reranker", "b2", "owner", now)
            .unwrap();
        registry
            .activate("recall-reranker", "c3", "owner", now)
            .unwrap();

        let back = registry
            .rollback("recall-reranker", "owner", now)
            .expect("回滚");
        assert_eq!(back.to_version, "b2", "回滚到上一个生效过的版本");
        assert!(back.rollback, "审计里要能看出这次是回滚");
        assert_eq!(registry.active("recall-reranker"), Some("b2"));

        // 再回滚一次 ⇒ 撤销刚才那次回滚，回到 c3（**不是**沿历史走到 a1）
        let back_again = registry
            .rollback("recall-reranker", "owner", now)
            .expect("再回滚");
        assert_eq!(
            back_again.to_version, "c3",
            "回滚是『撤销最近一次切换』，不是沿历史往回走"
        );
        // 想跳到更早的版本，走普通切换（审计里也记成切换，不是回滚）
        let jump = registry
            .activate("recall-reranker", "a1", "owner", now)
            .expect("切到 a1");
        assert!(!jump.rollback, "那是普通切换，不是回滚");
        assert_eq!(registry.active("recall-reranker"), Some("a1"));
    }

    /// 三种"切不动"各自给得出理由。
    ///
    /// 变异：把 `UnknownVersion` 那一支删掉（让它照样切）⇒ 第 1 条断言红。
    #[test]
    fn the_three_refusals_are_distinguishable() {
        let mut registry = AssetRegistry::new();
        registry.register(version("v1")).expect("登记 v1");
        let now = Utc::now();

        assert_eq!(
            registry.activate("recall-reranker", "v9", "owner", now),
            Err(AssetError::UnknownVersion {
                name: "recall-reranker".to_owned(),
                version: "v9".to_owned()
            })
        );
        assert_eq!(
            registry.rollback("recall-reranker", "owner", now),
            Err(AssetError::NothingToRollback {
                name: "recall-reranker".to_owned()
            }),
            "还没切换过 ⇒ 没有可回滚的上一版"
        );

        registry
            .activate("recall-reranker", "v1", "owner", now)
            .unwrap();
        assert_eq!(
            registry.activate("recall-reranker", "v1", "owner", now),
            Err(AssetError::AlreadyActive {
                name: "recall-reranker".to_owned(),
                version: "v1".to_owned()
            }),
            "已经在生效 ⇒ 说清是空操作，而不是静默成功"
        );
        assert_eq!(
            registry.rollback("recall-reranker", "owner", now),
            Err(AssetError::NothingToRollback {
                name: "recall-reranker".to_owned()
            }),
            "只有一次切换 ⇒ 也没有上一版可回"
        );
    }
}

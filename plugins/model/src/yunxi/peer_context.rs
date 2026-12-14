//! Core 记忆作用域的一致性入口。
//!
//! 把"宿主世界的编号（QQ 号）↔ Core 的 person/conversation 作用域"收在一处，
//! 并给召回一个统一入口（`recall_filtered`）：探针与后续读者走的都是它，
//! 免得各写一条检索、各自证明自己能用。

use crate::yunxi::identity_store::PostgresIdentityStore;
use crate::yunxi::memory_store::PostgresMemoryStore;
use anyhow::{Context, Result};
use yunxi_core::{IdentityStore, Memory, MemoryKind, MemoryQuery, MemoryScope};

/// 能寻址到的两类对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTarget {
    User(i64),
    Group(i64),
}

#[derive(Clone)]
pub struct PeerContext {
    identities: std::sync::Arc<PostgresIdentityStore>,
    store: std::sync::Arc<PostgresMemoryStore>,
}

impl PeerContext {
    /// 生产入口：从已注册的 Core store 组装。任何一件没就绪就返回 `None`。
    pub(crate) fn from_runtime() -> Option<Self> {
        let identities = super::identity_store()?;
        let store = super::memory_store()?;
        Some(Self { identities, store })
    }

    /// QQ 号 → person 作用域。解析不出人就是 `None`。
    pub async fn person_scope(&self, user_id: i64) -> Result<Option<MemoryScope>> {
        let external = crate::yunxi::qq::person(user_id)?;
        let person_id = self
            .identities
            .resolve_external_identity(&external)
            .await
            .context("解析 QQ 用户归属失败")?;
        Ok(Some(MemoryScope::Person(person_id)))
    }

    /// QQ 群号 → conversation 作用域。
    pub async fn conversation_scope(&self, group_id: i64) -> Result<Option<MemoryScope>> {
        let external = crate::yunxi::qq::group(group_id)?;
        let conversation_id = self
            .identities
            .resolve_external_conversation(&external)
            .await
            .context("解析 QQ 群归属失败")?;
        Ok(Some(MemoryScope::Conversation(conversation_id)))
    }

    pub async fn scope_for(&self, target: PeerTarget) -> Result<Option<MemoryScope>> {
        match target {
            PeerTarget::User(user_id) => self.person_scope(user_id).await,
            PeerTarget::Group(group_id) => self.conversation_scope(group_id).await,
        }
    }

    /// 按关键词召回参考记忆，把类别与重要度下限推给 Core 的查询。
    pub async fn recall_filtered(
        &self,
        target: PeerTarget,
        query_text: &str,
        limit: usize,
        kinds: &[MemoryKind],
        min_importance: Option<u8>,
    ) -> Result<Vec<Memory>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(Vec::new());
        };
        let mut query =
            MemoryQuery::new_truncating(scope, query_text, limit).with_kinds(kinds.iter().copied());
        if let Some(minimum) = min_importance {
            query = query.with_min_importance(minimum)?;
        }
        Ok(self.store.recall(&query).await?)
    }
}

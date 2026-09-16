//! 主动链路（`proactive_chat` / `topic_generator`）读 Core 的**一致性入口**。
//!
//! 这一层存在的理由与其它 host 端口一样：把"宿主世界的编号（QQ 号）↔ Core 的
//! person/conversation 作用域"以及"Core 里到底哪个字段是这条信息的真相"收在一处。
//! 主动模块散落着十几处"读档案 / 读最近记忆 / 读主动状态"，各写各的 SQL 就会各错各的。
//!
//! **逐字段的真相来源**（2026-09-16 用户口径 2 第三条：结构化记录是唯一真相）：
//!
//! | 主动判据要的字段 | Core 的真相 | 说明 |
//! |---|---|---|
//! | 关系等级 | `yunxi_relations.trust` | 由 `relationship_level` 投影而来（`(level-1)/9`），门限取等价阈值 |
//! | 最近私聊时间 / 互动次数 | **事实推导** | person 作用域记忆的最近时间与条数；不再单独维护一个会漂移的字段 |
//! | 群活跃度 | `yunxi_world_scenes.activity_level`（0..1） | 语义从"曾经活跃过"改成"此刻活跃"，门限等价换算 |
//! | 昵称 | 记忆正文里的 `"QQ昵称"`（私聊行）/ `群名片=`、`QQ昵称=`（群聊行） | 与 `memory_writeback` 同源，改名字自然更新 |
//! | 群名 | 记忆行上的 `group_name:` 标签 | 同上 |
//! | 群性格 / 常聊话题 | conversation 作用域的 `Profile` 记忆 | Profile 是给人（模型）读的散文，**不再被解析回结构化字段** |
//! | 会话摘要 | person / conversation 作用域的 `Profile` 记忆（单一记录，按作用域幂等覆盖） | 同一条记录可读可写，读回来的就是写下去的那条 |

use crate::yunxi::identity_store::PostgresIdentityStore;
use crate::yunxi::memory_writeback::{bounded_text, reply_line};
use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use yunxi_core::{
    IdentityStore, MAX_MEMORY_CONTENT_CHARS, Memory, MemoryDraft, MemoryKind, MemoryQuery,
    MemoryScope, MemoryStore, RelationState,
};

/// 主动链路读写记忆时打的标签。
///
/// 它是**读者用来把"她说过的开场白"和"对方说过的话"分开**的唯一稳定判据：
/// legacy 用 `context.starts_with("proactive_")`，而 Core 的 `MemoryKind` 里
/// 没有"主动"这个维度（也不该新增——那是宿主语义），所以用标签表达。
pub const PROACTIVE_TAG: &str = "proactive";

/// 用户档案快照记忆的标签（每条 person 作用域只有一条，按 id 幂等覆盖）。
pub const PROFILE_TAG: &str = "profile";
/// 会话摘要记忆的标签（同上）。
pub const SUMMARY_TAG: &str = "summary";
/// 记忆行上携带昵称的标签前缀。
///
/// **生产从来没有写过这个标签**（见 [`PeerContext::nickname`]）：名字实际写在记忆正文里
/// （私聊行是 JSON 的 `"QQ昵称"`，群聊行是 `群名片=`/`QQ昵称=`）。留着这个常量是为了
/// 兼容"万一有旧数据写过"的兜底读取，新代码不要往里写。
pub const NICKNAME_TAG: &str = "nickname_qq:";

/// 从一条私聊入站行里取出 QQ 昵称。
///
/// 新格式是 JSON（`{"发送者":{"QQ昵称":"…"}}`）。这里不猜、不用正则：解析不出来就当
/// 没有——名字读错比读不到更糟（会被当成"她就是这个人"）。
#[must_use]
pub fn private_line_nickname(content: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let nickname = value.get("发送者")?.get("QQ昵称")?.as_str()?.trim();
    (!nickname.is_empty()).then(|| nickname.to_string())
}

/// 主动链路能寻址到的两类对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTarget {
    User(i64),
    Group(i64),
}

/// 一条可给主动模块用的记忆锚点。
///
/// 它是 `Memory` 的**只读投影**，只保留主动判据真正读的字段（正文、时间、重要度、
/// 标签、类型、是否主动消息）。不带 subject/context：那两个字段是 legacy 的寻址方式，
/// 而现在作用域由调用方按 `PeerTarget` 解析好再查。
#[derive(Debug, Clone)]
pub struct MessageAnchor {
    pub content: String,
    pub occurred_at: DateTime<Local>,
    pub importance: u8,
    pub tags: Vec<String>,
    pub kind: MemoryKind,
    /// 这条是不是她自己主动发出去的开场白。
    pub proactive: bool,
}

/// 关系快照：主动判据要的那几项。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RelationSnapshot {
    /// 关系等级 0..=10。由 Core 的 `yunxi_relations` 反投影而来，用于模板文案与日志。
    pub relationship_level: u8,
    /// Core 的信任维度（`-1..=1`）。**主动候选的门限用这个**，见
    /// [`TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2`]。
    pub trust: f32,
    pub familiarity: f32,
    pub affinity: f32,
}

/// legacy `relationship_level > 2` 的**等价阈值**。
///
/// `legacy_relation_projection` 把等级投影成 `trust = (level - 1) / 9`，于是
/// `level > 2` ⟺ `trust > 2/9`。取等价阈值而不是新拍一个数，是为了让"谁能进主动
/// 候选"这个筛选结果在迁移前后**不变**：这是行为敏感的门限，改它等于悄悄换掉她
/// 会主动找谁说话。
///
/// 一个**有意**的差别：`trust` 现在也会被相处证据推动（`relation_store::nudge`），
/// 所以门限读的是"此刻的信任"而不是"建档时的等级"。对主动消息来说这是更对的口径
/// ——信任被证据改变之后，主动候选也该跟着变。
///
/// 取"略低于 2/9"而不是正好等于：门限是**严格大于**（legacy 也是 `> 2`），
/// 而 `f32` 算出来的 `2.0 / 9.0` 与等级 3 的投影值逐位相同，正好相等会让等级 3
/// 恰好卡在门外——那正是这个常量要避免的偏差。
pub const TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2: f32 = 2.0 / 9.0 - 0.001;

/// 群活跃度的门限：legacy 的 `activity_level > 3`（0..=10）换算到 world scene 的 0..1。
///
/// 语义变化是**有意的且更对**：legacy 的 `activity_level` 是单调累加（"曾经活跃过
/// 几次"），而 `yunxi_world_scenes.activity_level` 是**此刻**的活跃度且会衰减。
/// 对一个"现在群里有人在聊才插话"的判据来说，后者才是对的问题。
pub const ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3: f32 = 0.35;

#[derive(Clone)]
pub struct PeerContext {
    identities: std::sync::Arc<PostgresIdentityStore>,
    store: std::sync::Arc<dyn MemoryStore>,
    pool: sqlx_postgres::PgPool,
}

impl PeerContext {
    /// 生产入口：从已注册的 Core store 组装。任何一件没就绪就返回 `None`——
    /// 主动消息是"打扰"，配置残缺时宁可不开口，也不要读半份状态去决定找谁说话。
    pub(crate) fn from_runtime() -> Option<Self> {
        let identities = super::identity_store()?;
        let store = super::memory_store()?;
        let pool = super::database::pool()?;
        Some(Self {
            identities,
            store,
            pool,
        })
    }

    /// QQ 号 → person 作用域。解析不出人就是 `None`（调用方按"这条主动消息没有归属"
    /// 处理，而不是编一个）。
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

    /// 记一条对话记忆（普通回合、主动开场白都走它）。
    ///
    /// `content` 由调用方按 `memory_writeback` 的行格式拼好（群聊/私聊入站行是她说话
    /// 方式的样本来源，格式不统一会让"语气样本"整段失效）。
    ///
    /// **群作用域的每一行都必须带 `QQ=<号码>`**（说话人用 [`crate::yunxi::memory_writeback::group_inbound_line`]，
    /// 关于某人的印象用 [`crate::yunxi::memory_writeback::group_impression_line`]）：按人检索
    /// 就是拿这个标记当关键词（`person_memory_keywords`），写成 `成员 <号码>` 之类看着等价、
    /// 检索上完全不可见（审计 A10）。她自己的话（`芸汐: …`）不需要标记——那是她说的。
    pub async fn append_messages(
        &self,
        target: PeerTarget,
        lines: &[(String, DateTime<Utc>)],
        kind: MemoryKind,
        importance: u8,
        tags: &[&str],
    ) -> Result<usize> {
        let Some(scope) = self.scope_for(target).await? else {
            anyhow::bail!("没有可归属的作用域，拒绝写入无归属记忆");
        };
        let mut written = 0_usize;
        for (content, occurred_at) in lines {
            self.write_one(scope, content, kind, importance, occurred_at, tags)
                .await?;
            written += 1;
        }
        Ok(written)
    }

    /// 她自己主动发出去的一句话。统一走这里，保证"主动"这个标签不会漏打。
    pub async fn append_proactive_line(
        &self,
        target: PeerTarget,
        content: &str,
        importance: u8,
    ) -> Result<()> {
        let line = format!("主动发起话题: {}", bounded_text(content));
        let line = if line.chars().count() > MAX_MEMORY_CONTENT_CHARS {
            reply_line(content)
        } else {
            line
        };
        let Some(scope) = self.scope_for(target).await? else {
            anyhow::bail!("没有可归属的作用域，拒绝写入无归属记忆");
        };
        self.write_one(
            scope,
            &line,
            MemoryKind::Conversation,
            importance,
            &Utc::now(),
            &[PROACTIVE_TAG],
        )
        .await
    }

    async fn write_one(
        &self,
        scope: MemoryScope,
        content: &str,
        kind: MemoryKind,
        importance: u8,
        occurred_at: &DateTime<Utc>,
        tags: &[&str],
    ) -> Result<()> {
        let draft = MemoryDraft::new(scope, kind, content, *occurred_at)?
            .with_importance(importance)?
            .with_tags(tags.iter().copied())?;
        self.store.remember(&draft).await?;
        Ok(())
    }

    /// 取作用域内最近的记忆锚点。
    ///
    /// 这里**直接读表**而不是走 `recall`：`MemoryQuery` 的 limit 上限是 32，而"召回"
    /// 与"读最近历史"是两个问题——前者要相关性排序，后者只要一个有界的时间窗口。
    /// 话题生成要看 100 条历史来判断"这个开场白是不是刚说过"，用召回语义去要 32 条
    /// 词面命中的记忆既不对也不够。`limit` 由调用方给，但始终夹到 [`MAX_ANCHOR_LIMIT`]，
    /// 免得一条主动消息把整段历史拉进内存。
    pub async fn recent_anchors(
        &self,
        target: PeerTarget,
        since: Option<DateTime<Local>>,
        limit: usize,
    ) -> Result<Vec<MessageAnchor>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(Vec::new());
        };
        let limit = limit.clamp(1, MAX_ANCHOR_LIMIT);
        let (scope_kind, scope_id) = scope_columns(scope);
        let rows = sqlx_core::query::query(
            "SELECT id, kind, content, importance, tags, occurred_at
             FROM yunxi_memories
             WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
               AND occurred_at >= COALESCE($3::TIMESTAMPTZ, '-infinity'::TIMESTAMPTZ)
             ORDER BY occurred_at DESC, id DESC
             LIMIT $4",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(since.map(|value| value.with_timezone(&Utc)))
        .bind(i64::try_from(limit).unwrap_or(MAX_ANCHOR_LIMIT as i64))
        .fetch_all(&self.pool)
        .await?;
        use sqlx_core::row::Row;
        let mut anchors = Vec::with_capacity(rows.len());
        for row in &rows {
            let kind: String = row.try_get("kind")?;
            let Ok(kind) = kind.parse::<MemoryKind>() else {
                // 认不出的 kind 说明这行是手改过或更老的数据：跳过这一条，而不是让
                // 整段历史读失败（同 `PostgresMemoryStore` 的行还原口径）。
                continue;
            };
            let tags = tag_list(row.try_get("tags")?);
            anchors.push(MessageAnchor {
                content: row.try_get("content")?,
                occurred_at: row
                    .try_get::<DateTime<Utc>, _>("occurred_at")?
                    .with_timezone(&Local),
                importance: u8::try_from(row.try_get::<i16, _>("importance")?).unwrap_or(0),
                proactive: tags.iter().any(|tag| tag == PROACTIVE_TAG),
                tags,
                kind,
            });
        }
        Ok(anchors)
    }

    /// 写一条对话记忆（旧版回复路径的入口）。
    ///
    /// 与 [`Self::append_messages`] 的唯一差别是**取当前时刻**：V1 那条路径写的是
    /// "刚刚发生的这条消息"，没有自己的时间戳。抽成命名方法是为了让调用点读起来
    /// 仍然是"记一条对话"，而不是到处写 `Utc::now()`。
    pub async fn append_conversation(
        &self,
        target: PeerTarget,
        content: &str,
        importance: u8,
        tags: &[String],
    ) -> Result<()> {
        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        self.append_messages(
            target,
            &[(content.to_string(), Utc::now())],
            MemoryKind::Conversation,
            importance,
            &tag_refs,
        )
        .await
        .map(|_| ())
    }

    /// 按关键词召回参考记忆（旧版回复路径的入口）。
    ///
    /// 与主动链路那次"读最近历史"不同：这里是**召回**，要的是相关性排序，所以走
    /// `MemoryStore::recall`（词面 + 语义两条路）。`limit` 会被 Core 夹到 0..=32——
    /// 这是每轮对话都要走的路径，不该由调用方要多少给多少。
    pub async fn recall_related(
        &self,
        target: PeerTarget,
        query_text: &str,
        limit: usize,
    ) -> Result<Vec<Memory>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(Vec::new());
        };
        // **必须用 truncating 那份构造器**：查询词常常直接来自消息正文，超过 512 字节时严格
        // 构造器会报错，而这里每个调用方都 `.unwrap_or_default()` 吞掉错误——结果是"这一轮
        // 什么都想不起来"，静默、无日志。Core 早就为这个线上症状写了 `new_truncating`
        // （台账 §19 审计发现 2），这里以前用错了那一份。
        let query = MemoryQuery::new_truncating(scope, query_text, limit);
        Ok(self.store.recall(&query).await?)
    }

    /// 与 [`Self::recall_related`] 相同，但把**类别**与**重要度下限**推给 Core 的查询。
    ///
    /// 为什么不能召回之后再筛：取数是"先按候选窗口截断、再排序"的，筛在截断之后就等于
    /// 从一小撮里挑——库里明明有该类记忆，只因为前几条是别的类别，模型拿到空结果（审计 A8）。
    /// 谓词进了查询，SQL 的每一条取数分支才会一起按它取数。
    ///
    /// 时间窗口不在这里：Core 的 `MemoryQuery` 没有时间维，那一条只能由调用方后置收窄。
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

    /// 会话摘要：单一记录，按作用域幂等覆盖。
    ///
    /// 用**确定性 id** 而不是"先查再插"：同一作用域只该有一条摘要，而"查到旧的就更新"
    /// 在并发下会造出两条。确定性 id + `ON CONFLICT` 让数据库自己保证唯一。
    pub async fn summary(&self, target: PeerTarget) -> Result<Option<String>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(None);
        };
        self.profile_content(scope, SUMMARY_TAG).await
    }

    /// person 作用域的档案快照（`profile` 标签那条）。
    pub async fn profile(&self, target: PeerTarget) -> Result<Option<String>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(None);
        };
        self.profile_content(scope, PROFILE_TAG).await
    }

    /// 覆盖会话摘要（单一记录）。
    ///
    /// 与 [`Self::summary`] 成对：同一条记录可读可写，读回来的就是写下去的那条。
    pub async fn update_summary(&self, target: PeerTarget, summary: &str) -> Result<()> {
        let Some(scope) = self.scope_for(target).await? else {
            anyhow::bail!("没有可归属的作用域，拒绝写入无归属摘要");
        };
        let summary = summary.trim();
        if summary.is_empty() {
            anyhow::bail!("会话摘要不能为空");
        }
        self.upsert_singular(scope, SUMMARY_TAG, summary).await
    }

    /// 单一记录（摘要 / 档案快照）的幂等覆盖。
    ///
    /// 用**确定性 id** 而不是"先查再插"：同一作用域只该有一条摘要，而"查到旧的就更新"
    /// 在并发下会造出两条。确定性 id + `ON CONFLICT` 让数据库自己保证唯一。
    async fn upsert_singular(&self, scope: MemoryScope, tag: &str, content: &str) -> Result<()> {
        let id = deterministic_singular_id(scope, tag);
        let (scope_kind, scope_id) = scope_columns(scope);
        sqlx_core::query::query(
            "INSERT INTO yunxi_memories
                (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
             VALUES ($1, $2, $3, 'profile', $4, $5, $6, NOW())
             ON CONFLICT (id) DO UPDATE SET
                content = EXCLUDED.content,
                tags = EXCLUDED.tags,
                occurred_at = EXCLUDED.occurred_at",
        )
        .bind(id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(content)
        .bind(i16::from(SINGULAR_IMPORTANCE))
        .bind(serde_json::json!([tag]))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 单条 Profile 记忆的正文（按标签取，按时间取最新的一条）。
    ///
    /// 走 SQL 而不是 `recall`：`recall` 要相关性排序，而这里要的是"这个作用域里
    /// 带这个标签的那一条 Profile"——词面无关，用召回语义去要它只是在碰运气。
    async fn profile_content(&self, scope: MemoryScope, tag: &str) -> Result<Option<String>> {
        let (scope_kind, scope_id) = scope_columns(scope);
        let row = sqlx_core::query::query(
            "SELECT content FROM yunxi_memories
             WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
               AND kind = 'profile'
               AND tags @> $3::jsonb
             ORDER BY occurred_at DESC, id DESC
             LIMIT 1",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(serde_json::json!([tag]))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            use sqlx_core::row::Row;
            row.try_get::<String, _>("content").map_err(Into::into)
        })
        .transpose()
    }

    /// 昵称：从**最近的私聊入站行**里解析（`memory_writeback` 的私聊行是 JSON，
    /// 带 `"QQ昵称"`）。
    ///
    /// 为什么不再读 `nickname_qq:` 标签：**全仓从来没有人写过那个标签**（标签订单来自
    /// 理解模型的 `memory_tags`，提示词里从没要求它吐这个前缀），于是这个方法恒返回
    /// `None`，主动链路的画像一直显示"昵称：（未知）"，给私聊记忆行写的 `QQ昵称` 也一直
    /// 是空串（仓库自己的全仓评审记过这条，`docs/code-review-2026-09-16-full-tree.md`）。
    /// 名字本来就在记忆正文里，直接读它，不要指望一个没人写的标签。
    pub async fn nickname(&self, user_id: i64) -> Result<Option<String>> {
        for content in self
            .recent_contents(PeerTarget::User(user_id), TAG_SCAN_LIMIT)
            .await?
        {
            if let Some(name) = private_line_nickname(&content) {
                return Ok(Some(name));
            }
        }
        // 兜底：旧数据里若真有人写过标签，仍然认（生产实测 0 行，留着不吃亏）。
        Ok(self
            .tag_values(PeerTarget::User(user_id), NICKNAME_TAG)
            .await?
            .into_iter()
            .next())
    }

    /// 某个作用域里最近的记忆正文（新的在前）。
    ///
    /// 与 [`Self::tag_values`] 同源同序，只是读 `content` 而不是 `tags`：名字写在正文里。
    async fn recent_contents(&self, target: PeerTarget, limit: usize) -> Result<Vec<String>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(Vec::new());
        };
        let (scope_kind, scope_id) = scope_columns(scope);
        let rows = sqlx_core::query::query(
            "SELECT content FROM yunxi_memories
             WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
             ORDER BY occurred_at DESC, id DESC
             LIMIT $3",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        use sqlx_core::row::Row;
        rows.iter()
            .map(|row| row.try_get::<String, _>("content").map_err(Into::into))
            .collect()
    }

    async fn tag_values(&self, target: PeerTarget, prefix: &str) -> Result<Vec<String>> {
        let Some(scope) = self.scope_for(target).await? else {
            return Ok(Vec::new());
        };
        let (scope_kind, scope_id) = scope_columns(scope);
        let rows = sqlx_core::query::query(
            "SELECT tags FROM yunxi_memories
             WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
             ORDER BY occurred_at DESC, id DESC
             LIMIT $3",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(TAG_SCAN_LIMIT as i64)
        .fetch_all(&self.pool)
        .await?;
        use sqlx_core::row::Row;
        let mut values = Vec::new();
        for row in &rows {
            for tag in tag_list(row.try_get("tags")?) {
                if let Some(value) = tag.strip_prefix(prefix)
                    && !value.trim().is_empty()
                {
                    values.push(value.to_string());
                }
            }
        }
        values.dedup();
        Ok(values)
    }

    /// 把主体的用户标识解析成它属于谁——只在这一个意义上成功。
    ///
    /// 同一个键同时匹配到两个人（畸形映射）时返回 `Global`：那时候"写进谁的作用域"
    /// 没有正确答案，而**编一个归属**比写进全局更糟（会把她的情绪记到别人名下）。
    pub async fn emotion_scope(&self, subject_key: Option<&str>) -> MemoryScope {
        let Some(subject_key) = subject_key else {
            return MemoryScope::Global;
        };
        let Some(user_id) = subject_key
            .split(':')
            .find_map(|part| part.trim().parse::<i64>().ok())
        else {
            return MemoryScope::Global;
        };
        match self.person_scope(user_id).await {
            Ok(Some(MemoryScope::Person(person_id))) => MemoryScope::Person(person_id),
            _ => MemoryScope::Global,
        }
    }

    /// 关系快照。没有关系行时按"还没建立关系"返回 `None`
    /// （调用方据此把她排除在主动候选之外，而不是假设一个亲密度）。
    pub async fn relation(&self, user_id: i64) -> Result<Option<RelationSnapshot>> {
        let Some(MemoryScope::Person(person_id)) = self.person_scope(user_id).await? else {
            return Ok(None);
        };
        let row = sqlx_core::query::query(
            "SELECT familiarity, affinity, trust FROM yunxi_relations WHERE person_id = $1",
        )
        .bind(person_id.into_uuid())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        use sqlx_core::row::Row;
        let trust = row.try_get::<f64, _>("trust")? as f32;
        Ok(Some(RelationSnapshot {
            relationship_level: level_from_trust(trust),
            trust,
            familiarity: row.try_get::<f64, _>("familiarity")? as f32,
            affinity: row.try_get::<f64, _>("affinity")? as f32,
        }))
    }

    /// 按 QQ 号读关系快照（调用方只有宿主编号时的便捷入口）。
    pub async fn relation_snapshot(&self, user_id: i64) -> Result<Option<RelationSnapshot>> {
        self.relation(user_id).await
    }

    /// **五维**关系状态（好感 / 信任 / 熟悉 / 自在 / 张力），QQ 号进来、Core 的
    /// `RelationState` 出去。
    ///
    /// 与 [`Self::relation`] 分开而不是把它加宽：那份 `RelationSnapshot` 是主动链路
    /// 的**判据**投影（只要等级 + 三维，且字段语义被门限绑死），这里要的是完整原值
    /// 交给模型自己读——把两者合并会让主动门限跟着关系表加列而漂移。
    ///
    /// `None` = 这个人还没有关系行（还没建立关系），**不是**"关系很差"：调用方必须
    /// 如实说"还没有关系记录"，不能把它当成全零的关系来汇报。
    pub async fn relation_state(&self, user_id: i64) -> Result<Option<RelationState>> {
        let Some(MemoryScope::Person(person_id)) = self.person_scope(user_id).await? else {
            return Ok(None);
        };
        let Some(store) = crate::yunxi::relation_store() else {
            // 关系库没初始化（测试态 / 启动早期）：如实返回"读不到"，不编一个全零。
            return Ok(None);
        };
        // 读到的是**已经过衰减**的值：`PostgresRelationStore::get` 在查询里就应用了
        // 时间衰减（见 `relation_store` 顶部那段关于 `NOW()` 的说明），与规划器每轮
        // 看到的关系视图同源。直接用原始行会读出偏高的旧值。
        yunxi_core::RelationStore::get(store.as_ref(), person_id)
            .await
            .map_err(|error| anyhow::anyhow!("读取关系状态失败: {error}"))
    }

    /// 最近一次私下互动的时间与累计互动条数——**从事实推导**，不单独维护字段。
    ///
    /// 真相是 person 作用域的对话记忆：最近一条的时间就是"最近互动"，条数就是
    /// "聊过多少轮"。以前这两个是 `kovi_bot_user_profiles` 里的两个字段，于是
    /// "记忆里有、档案里没有"和反过来都会发生——同一件事有两个真相。
    pub async fn peer_activity(&self, user_id: i64) -> Result<(Option<DateTime<Local>>, u32)> {
        let Some(MemoryScope::Person(person_id)) = self.person_scope(user_id).await? else {
            return Ok((None, 0));
        };
        let row = sqlx_core::query::query(
            "SELECT MAX(occurred_at) AS last_at, COUNT(*) AS total
             FROM yunxi_memories
             WHERE scope_kind = 'person' AND scope_id = $1 AND kind = 'conversation'",
        )
        .bind(person_id.into_uuid())
        .fetch_one(&self.pool)
        .await?;
        use sqlx_core::row::Row;
        let last_at: Option<DateTime<Utc>> = row.try_get("last_at")?;
        let total: i64 = row.try_get("total")?;
        Ok((
            last_at.map(|value| value.with_timezone(&Local)),
            u32::try_from(total.max(0)).unwrap_or(u32::MAX),
        ))
    }

    /// 群现在是否"真的有人在聊"：窗口内真人消息条数达到配置要求。
    ///
    /// 主动模块与话题生成器共用它，避免两处判定漂移。
    pub async fn group_has_live_conversation(&self, group_id: i64) -> bool {
        let config = crate::config::get().proactive().clone();
        let since =
            Local::now() - chrono::Duration::seconds(config.group_activity_window_secs() as i64);
        self.group_human_message_count(group_id, since)
            .await
            .is_ok_and(|count| count as usize >= config.group_activity_min_messages() as usize)
    }

    /// 主动**群聊**候选：`world_scenes.activity_level` 高于门限、且一天内更新过。
    ///
    /// 返回 QQ 群号（宿主世界的编号），因为在它能被用上之前还有一道"群授权"检查
    /// 是宿主的事。作用域 id 不会离开这一层。
    pub async fn active_group_candidates(
        &self,
        since: DateTime<Local>,
        minimum_activity: f32,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let rows = sqlx_core::query::query(
            "SELECT external.external_id
             FROM yunxi_world_scenes AS scene
             JOIN yunxi_external_conversations AS external
               ON external.conversation_id = scene.conversation_id
             JOIN yunxi_conversations AS conversation
               ON conversation.id = scene.conversation_id
             WHERE external.platform = 'qq'
               AND conversation.kind = 'group'
               AND scene.activity_level > $1
               AND scene.updated_at > $2
             ORDER BY scene.activity_level DESC, scene.conversation_id
             LIMIT $3",
        )
        .bind(f64::from(minimum_activity))
        .bind(since.with_timezone(&Utc))
        .bind(i64::try_from(limit.clamp(1, 64)).unwrap_or(64))
        .fetch_all(&self.pool)
        .await?;
        use sqlx_core::row::Row;
        Ok(rows
            .iter()
            .filter_map(|row| {
                row.try_get::<String, _>("external_id")
                    .ok()?
                    .parse::<i64>()
                    .ok()
            })
            .collect())
    }

    /// 主动**私聊**候选：关系信任高于门限、且窗口内真的私下聊过。
    ///
    /// `minimum_trust` 取 legacy `relationship_level > 2` 的等价阈值
    /// （见 [`TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2`]）——筛选结果与迁移前一致。
    /// "最近聊过"由事实推导（person 作用域的对话记忆），不看会漂移的档案字段。
    pub async fn active_user_candidates(
        &self,
        since: DateTime<Local>,
        excluded_user_id: Option<i64>,
        minimum_trust: f32,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let rows = sqlx_core::query::query(
            "SELECT external.external_id
             FROM yunxi_relations AS relation
             JOIN yunxi_external_identities AS external
               ON external.person_id = relation.person_id
             WHERE external.platform = 'qq'
               AND relation.trust > $1
               AND EXISTS (
                    SELECT 1 FROM yunxi_memories AS memory
                    WHERE memory.scope_kind = 'person'
                      AND memory.scope_id = relation.person_id
                      AND memory.kind = 'conversation'
                      AND memory.occurred_at > $2
               )
             ORDER BY relation.trust DESC, relation.person_id
             LIMIT $3",
        )
        .bind(f64::from(minimum_trust))
        .bind(since.with_timezone(&Utc))
        .bind(i64::try_from(limit.clamp(1, 64)).unwrap_or(64))
        .fetch_all(&self.pool)
        .await?;
        use sqlx_core::row::Row;
        Ok(rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("external_id").ok())
            .filter_map(|value| value.parse::<i64>().ok())
            .filter(|user_id| Some(*user_id) != excluded_user_id)
            .collect())
    }

    /// 群内窗口里的真人消息条数（她自己的主动消息不算"有人在聊天"）。
    pub async fn group_human_message_count(
        &self,
        group_id: i64,
        since: DateTime<Local>,
    ) -> Result<u32> {
        let Some(MemoryScope::Conversation(conversation_id)) =
            self.conversation_scope(group_id).await?
        else {
            return Ok(0);
        };
        let count: i64 = sqlx_core::query_scalar::query_scalar::<sqlx_postgres::Postgres, i64>(
            "SELECT COUNT(*) FROM yunxi_memories
             WHERE scope_kind = 'conversation' AND scope_id = $1
               AND occurred_at > $2
               AND NOT (tags @> $3::jsonb)",
        )
        .bind(conversation_id.into_uuid())
        .bind(since)
        .bind(serde_json::json!([PROACTIVE_TAG]))
        .fetch_one(&self.pool)
        .await?;
        Ok(u32::try_from(count.max(0)).unwrap_or(u32::MAX))
    }
}

/// 单一记录（会话摘要）的重要度。
///
/// 与档案同档：摘要是"她记得的整段对话"，不该像日常寒暄那样自然老去。
/// 输出成 Core 的保护阈值：低于它的记录会随保留期老去，而摘要不该像日常寒暄那样消失。
const SINGULAR_IMPORTANCE: u8 = yunxi_core::MEMORY_PROTECTED_IMPORTANCE;

/// 单一记录的确定性 id：同一作用域永远映到同一行。
fn deterministic_singular_id(scope: MemoryScope, tag: &str) -> uuid::Uuid {
    let key = match scope {
        MemoryScope::Person(id) => format!("person:{}", id.into_uuid()),
        MemoryScope::Conversation(id) => format!("conversation:{}", id.into_uuid()),
        MemoryScope::Global => "global".to_string(),
    };
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("kovi-peer-{tag}:{key}").as_bytes(),
    )
}

/// 读最近历史时一次最多看多少条。
///
/// 100 是话题生成要的量（它按这个窗口判断"这句开场白是不是刚说过"），再往上只是
/// 把内存和提示词一起撑长。硬上限放在这一层，调用方给多少都不会越界。
const MAX_ANCHOR_LIMIT: usize = 128;

/// 扫描标签（昵称/群名）时最多看多少行：昵称会改，取最近的非空值即可。
const TAG_SCAN_LIMIT: usize = 32;

/// 从 `yunxi_memories.tags` 里取标签列表；畸形（非数组）当空列表。
///
/// 手改过或更老的行不该让整段历史读失败——同 `PostgresMemoryStore` 的容错口径。
fn tag_list(value: serde_json::Value) -> Vec<String> {
    if value.is_array() {
        serde_json::from_value(value).unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// `trust → relationship_level` 的反投影（`legacy_relation_projection` 的逆）。
///
/// 只用于把等级展示给模型与日志；**判据一律用 `trust`**，别拿这个反投影去门控
/// ——那会引入一次无谓的量化误差。
fn level_from_trust(trust: f32) -> u8 {
    let level = (trust.clamp(-1.0, 1.0) * 9.0 + 1.0).round();
    level.clamp(0.0, 10.0) as u8
}

fn scope_columns(scope: MemoryScope) -> (&'static str, Option<uuid::Uuid>) {
    match scope {
        MemoryScope::Person(id) => ("person", Some(id.into_uuid())),
        MemoryScope::Conversation(id) => ("conversation", Some(id.into_uuid())),
        MemoryScope::Global => ("global", None),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3,
        TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2, level_from_trust,
    };

    /// 门限必须是 legacy `relationship_level > 2` 的**等价**换算，而不是新拍一个数。
    ///
    /// `legacy_relation_projection` 里 `trust = (level - 1) / 9`：
    /// level 2 → 1/9（不该进候选），level 3 → 2/9（该进候选）。
    #[test]
    fn trust_threshold_reproduces_the_legacy_relationship_level_gate() {
        let level_2 = (2.0 - 1.0) / 9.0;
        let level_3 = (3.0 - 1.0) / 9.0;
        assert!(level_2 <= TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2);
        assert!(level_3 > TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2);
    }

    /// 群活跃度门限：legacy `activity_level > 3`（0..=10）→ 0..1 的等价点。
    ///
    /// 门限是**严格大于**，所以它必须落在"等级 3 的下沿（0.3）之上、明显低于
    /// 一个正常活跃场景（0.5）"这个区间里——太低会把冷清的群也放进主动候选。
    #[test]
    fn activity_threshold_sits_where_the_legacy_level_3_gate_did() {
        const THRESHOLD: f32 = ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3;
        const { assert!(THRESHOLD > 0.30 && THRESHOLD < 0.50) };
        assert!((0.3 - THRESHOLD).abs() < 0.06);
    }

    /// 反投影只在展示时用：等级仍是 0..=10 的整数，且与投影互为逆。
    #[test]
    fn level_projection_round_trips_the_documented_points() {
        for (level, trust) in [(0_u8, -1.0_f32), (1, 0.0), (5, 4.0 / 9.0), (10, 1.0)] {
            assert_eq!(level_from_trust(trust), level, "trust={trust}");
        }
    }

    /// 私聊行的昵称解析：新格式（JSON）能取到；拿不到或为空就当没有。
    ///
    /// 这是主动链路画像"昵称"的唯一来源——它此前读一个全仓没人写过的标签，于是恒为
    /// `None`，画像一直是"（未知）"。
    #[test]
    fn private_line_nickname_reads_the_json_line_only() {
        let line = crate::yunxi::memory_writeback::private_inbound_line(123, "云深不知处", "在吗");
        assert_eq!(
            super::private_line_nickname(&line).as_deref(),
            Some("云深不知处")
        );

        // 空昵称（线上那条断链曾写出空串）不算名字。
        let empty = crate::yunxi::memory_writeback::private_inbound_line(123, "", "在吗");
        assert_eq!(super::private_line_nickname(&empty), None);

        // 不是 JSON、或形状不对：不猜。
        assert_eq!(
            super::private_line_nickname("[18:54:00] 群成员 QQ=1 称呼=\"甲\": 在吗"),
            None
        );
        assert_eq!(super::private_line_nickname("随便一句"), None);
    }
}

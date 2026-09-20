//! 上线请求审计：把**真正要发出去的那份请求**留成可核对的证据（P0 的第三件）。
//!
//! # 为什么不能只看源码
//!
//! "生产路径里没有提示词"是一个**关于运行时的事实**，不是关于仓库的事实：
//! 请求正文由配置、宿主常量、类型化投影、记忆、工具 schema 在运行时拼出来，
//! 源码 grep 干净不等于某一次请求干净。所以这里做两件事：
//!
//! 1. **指纹**：对最终消息序列（角色 + 内容，按顺序）取 SHA-256。同一份输入永远同一个值，
//!    所以"这条请求变了吗、从哪天开始变的"是可回答的，而不是靠回忆。
//! 2. **形状**：条数、总字节、各角色条数、人格是否在场及其字节数。
//!
//! 这是"零提示词"三段式验收里第 ② 段的取证基础（见 `docs/yunxi-eval-protocol.md` §4）：
//! 那段要求抓取并哈希真实 payload、逐字段对照允许清单。**本模块只负责取证，不负责判定**——
//! 判定在验收时对着允许清单做，写死在代码里就成了会漂的第二份真理。
//!
//! # 三条纪律
//!
//! - **不存正文**：只存指纹与计数。正文含用户内容，落库就欠一份按人删除的能力。
//! - **best-effort**：写失败只 WARN，绝不影响这一轮请求。
//! - **有保留期**：审计数据不是事实来源，按天老去。

use crate::model::{BotMemory, Roles};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;

/// 表名。
pub(super) const TABLE: &str = "yunxi_wire_audits";

/// **生成式承载点**：标签 → 固定开头。开头之后跟的是拼出来的数据
/// （唱歌模板表、语气提示、关系数值投影、批量正文序号），那部分没有常量可登记，
/// 所以识别时整段算作该承载点。
///
/// 与 `host_instruction_catalogue` 分开，是因为两者语义不同：
/// 账本里的条目是"这段字节就是这条指令"，这里是"从这里开始，后面是它的数据"。
pub(super) const GENERATED_CARRIER_PREFIXES: [(&str, &str); 5] = [
    (
        "sing_templates",
        crate::yunxi::core_model::SING_TEMPLATES_PREFIX,
    ),
    ("affect_tone", crate::yunxi::core_model::AFFECT_TONE_PREFIX),
    (
        "relation_values",
        crate::yunxi::core_model::RELATION_VALUES_PREFIX,
    ),
    (
        "plain_batch_message",
        crate::yunxi::core_model::PLAIN_BATCH_MESSAGE_PREFIX,
    ),
    (
        "core_working_memory",
        crate::yunxi::core_model::CORE_WORKING_MEMORY_PREFIX,
    ),
];

/// 建表语句。`purpose` 说明这是哪条链路的请求（普通回合 / 工具回合 / 反思……）。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id             BIGSERIAL PRIMARY KEY,
            occurred_at    TIMESTAMPTZ NOT NULL,
            purpose        TEXT NOT NULL,
            fingerprint    TEXT NOT NULL,
            message_count  INTEGER NOT NULL,
            total_bytes    INTEGER NOT NULL,
            system_count   INTEGER NOT NULL,
            user_count     INTEGER NOT NULL,
            data_count     INTEGER NOT NULL,
            assistant_count INTEGER NOT NULL,
            persona_present BOOLEAN NOT NULL,
            persona_bytes  INTEGER NOT NULL,
            created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
        )"#
    )
}

/// 附加式迁移：老库补三列。与记忆表的 `subject`/`tags` 同一做法——
/// `ADD COLUMN IF NOT EXISTS` + 可空/默认值，对已有行无破坏，部署顺序不敏感。
/// 未识别正文摘录的字符上限。
///
/// 摘录只为**指出是哪一段**，不是留档：够认出"哦，是那句"就行。
/// 太长会把日志刷成一片正文，而那是另一种没人看。
pub(super) const UNKNOWN_SAMPLE_CHARS: usize = 120;

pub(super) const COLUMN_MIGRATIONS: [&str; 3] = [
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS known_instructions TEXT[] NOT NULL DEFAULT '{}'",
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS unknown_system_count INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS unknown_system_bytes INTEGER NOT NULL DEFAULT 0",
];

/// 保留期清理用的时间索引，以及"按用途看变化"的索引。
pub(super) const INDEXES: [&str; 2] = [
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_retention_idx
     ON yunxi_wire_audits (occurred_at)",
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_purpose_idx
     ON yunxi_wire_audits (purpose, occurred_at DESC)",
];

/// 一次请求的形状（不含正文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WireAudit {
    /// 这次请求里出现了哪些**已知的宿主指令承载点**（标签，不是正文）。
    ///
    /// 这是"提示词退役"唯一的进度量尺：标签在减少就是真的在退役；
    /// 而"未识别的 system 正文"是它的反面证据——要么漏登记，要么真有一份
    /// 没人管的指令。
    pub known_instructions: Vec<String>,
    /// 未识别的 system 消息条数与字节数。
    pub unknown_system_count: u16,
    pub unknown_system_bytes: u32,
    /// **那段没人认领的 system 正文的开头**（有上限，见 [`UNKNOWN_SAMPLE_CHARS`]）。
    ///
    /// 为什么不落库、只在日志里用：这张表的纪律是"只存指纹与计数"，这里不破例。
    /// 但它必须存在——否则门禁红了只会说"有 47 字节没人认领"，
    /// 而**排查的人拿不到任何线索**，只能把整条链路重新读一遍。
    ///
    /// 摘录 system 正文不涉及用户内容：system 那一段全是宿主自己写的，
    /// 用户的话在 `user`/`data` 角色里，而这里只取判定为"没人认领"的 system。
    pub unknown_system_sample: Option<String>,
    pub fingerprint: String,
    pub message_count: u16,
    pub total_bytes: u32,
    pub system_count: u16,
    pub user_count: u16,
    pub data_count: u16,
    pub assistant_count: u16,
    pub persona_present: bool,
    pub persona_bytes: u32,
}

/// 摘录一段正文的开头：按**字符**截（不是字节——中文按字节切会切出半个字），
/// 并把换行压成空格，免得日志里一段正文占好几行。
fn bounded_sample(content: &str) -> String {
    let flattened = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut sample: String = flattened.chars().take(UNKNOWN_SAMPLE_CHARS).collect();
    if flattened.chars().count() > UNKNOWN_SAMPLE_CHARS {
        sample.push('…');
    }
    sample
}

/// 账本识别：这条 system 消息里**出现了哪些承载点** + **多少字节没人认领**。
///
/// 两条语义都是被真实 wire 逼出来的，不是口味问题：
///
/// 1. **包含匹配，不是前缀匹配。** 线上 system 消息是拼出来的：
///    `core_plain_turn_instruction` 把正文契约、语音、唱歌、贴纸、状态候选接成一条，
///    `with_chat_style` 又把口语化契约接在后面。按前缀只能认出排第一的那个，
///    后面几个再活跃也永远不会出现在账上——审计会持续少报，而少报看起来像"在退役"。
/// 2. **未识别字节按区间并集算。** 若用"整条命中就算已知"，往一条已登记的指令后面
///    续一段没人管的正文，审计会一声不响地把它算成已知。逐条覆盖再取并集，
///    剩下的才是真正没人认领的字节。
///
/// 返回的标签未排序去重，调用方负责。
fn classify(content: &str, catalogue: &[(&'static str, &'static str)]) -> (Vec<&'static str>, u32) {
    let mut labels: Vec<&'static str> = Vec::new();
    let mut covered = vec![false; content.len()];
    for (label, text) in catalogue {
        if text.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        let mut appeared = false;
        while cursor < content.len() {
            // `find` 返回的一定是字符边界，所以下面的切片不会在 UTF-8 中间断字。
            let Some(offset) = content[cursor..].find(text) else {
                break;
            };
            let start = cursor + offset;
            let end = start + text.len();
            covered[start..end].fill(true);
            appeared = true;
            cursor = end;
        }
        if appeared {
            labels.push(label);
        }
    }
    // 生成式段落（唱歌模板表）后面接的是拼出来的数据，而数据没有常量可以登记。
    // 把它后面直到**下一个承载点之前**的字节也算作它的一部分；否则每次下发模板
    // 都会报一笔"没人认领的正文"，那是假信号，会把真信号淹掉。
    for (_, prefix) in GENERATED_CARRIER_PREFIXES {
        if prefix.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        while cursor < content.len() {
            let Some(offset) = content[cursor..].find(prefix) else {
                break;
            };
            let start = cursor + offset;
            let after_prefix = start + prefix.len();
            // 从**前缀之后**开始找下一个承载点的开头——前缀自己就是被覆盖的，
            // 从 start 开始找会立刻命中它自己，于是这段数据永远吸收不进来。
            let end = (after_prefix..content.len())
                .find(|index| covered[*index])
                .unwrap_or(content.len());
            if end > start {
                covered[start..end].fill(true);
            }
            cursor = after_prefix;
        }
    }
    // 只算**整字**都没被覆盖、且不是空白的字符：拼接处会有 `\n\n` 这类分隔符
    // （`with_chat_style` 就插了两个换行），把它们算成"没人认领的正文"会让每一次
    // 请求都背上一笔假未知，把真信号淹掉。
    // 求和的是 `len_utf8()` 不是字符个数：这一列叫 `unknown_system_bytes`，
    // 中文一个字三字节，按个数记会小两倍，跟 `total_bytes` 没法对账。
    let uncovered: usize = content
        .char_indices()
        .filter(|(offset, character)| {
            let end = offset + character.len_utf8();
            !character.is_whitespace() && covered[*offset..end].iter().all(|byte| !*byte)
        })
        .map(|(_, character)| character.len_utf8())
        .sum();
    (labels, u32::try_from(uncovered).unwrap_or(u32::MAX))
}

/// 从定稿的消息序列里取出**对话部分**——供训练语料用。
///
/// # 为什么不是"把 messages 原样存下来"
///
/// 这份语料是给"人格进权重"用的，而 `messages` 里绝大部分是**宿主指令**——
/// 正是要被退役的东西。把 system 那一段当上下文写进训练集，等于**把旧提示词
/// 焊进语料**：以后拿它训出来的模型，学的还是"照着那份提示词说话"。
/// 所以这里只留对话本身：`user` / `assistant` / `data` 三种角色。
///
/// `data` 留下是有意的：那是类型化状态投影（群成员、关系数值、世界底噪），
/// 属于 §6 允许清单的 ③，退役之后仍然存在，所以它在语料里也是合法输入。
///
/// 角色拼写复用 [`role_label`]，与指纹、审计共用一份——三处各写一套迟早会漂开。
///
/// # 超长时从左边截
///
/// 与提示词装配同一条纪律：保最新的那一轮。从右边截会把当前这句话切掉，
/// 剩下的历史对"这一轮该怎么回"毫无用处。
#[must_use]
pub(super) fn conversation_projection(messages: &[BotMemory], limit_bytes: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for message in messages {
        // system 整类排除：人格、工具口径、关系口径、状态提示都在里面，
        // 它们要么是宿主指令，要么已经在别处有专门字段。
        if message.role == Roles::System {
            continue;
        }
        lines.push(format!(
            "{}: {}",
            role_label(&message.role),
            message.content
        ));
    }
    let joined = lines.join("\n\n");
    truncate_from_the_left(&joined, limit_bytes)
}

/// 从左边截到 `limit_bytes` 以内，**按字符边界**，并标出截断过。
///
/// 标记本身**要算进预算**：`format!("{MARK}{tail}")` 里两部分加起来才是结果长度，
/// 只给 tail 留预算会让结果超出上限（写这条时正好踩了一次：限 1 字节时返回了 12）。
fn truncate_from_the_left(text: &str, limit_bytes: usize) -> String {
    if text.len() <= limit_bytes {
        return text.to_owned();
    }
    // 截断要在语料里留痕，否则以后分不清"这一轮真的这么短"和"被截了"。
    const MARK: &str = "[…截断]\n";
    let (mark, budget) = if limit_bytes > MARK.len() {
        (MARK, limit_bytes - MARK.len())
    } else {
        // 放不下标记：退化成纯截断。宁可没有标记，也不要超上限。
        ("", limit_bytes)
    };
    format!("{mark}{}", last_whole_characters(text, budget))
}

/// 取最后 `budget` 字节以内的**整字**（从右往左累加，不会在 UTF-8 中间切断）。
fn last_whole_characters(text: &str, budget: usize) -> &str {
    let mut start = text.len();
    let mut used = 0usize;
    for (offset, character) in text.char_indices().rev() {
        let width = character.len_utf8();
        if used + width > budget {
            break;
        }
        used += width;
        start = offset;
    }
    &text[start..]
}

/// 对最终消息序列取证。
///
/// `persona` 传当前配置里的那一份：模块只回答"它在不在、多少字节"，
/// **不判断该不该在**——那是验收的事。
///
/// `catalogue` 是宿主指令承载点账本（标签 → 文本）。识别按**包含**匹配，
/// 未识别字节按**区间并集**算——两者的理由见 [`classify`]。
pub(super) fn inspect(
    messages: &[BotMemory],
    persona: &str,
    catalogue: &[(&'static str, &'static str)],
) -> WireAudit {
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let (mut system, mut user, mut data, mut assistant) = (0u16, 0u16, 0u16, 0u16);
    let mut persona_present = false;
    let mut known_instructions: Vec<String> = Vec::new();
    let mut unknown_system_count: u16 = 0;
    let mut unknown_system_bytes: u32 = 0;
    let mut unknown_system_sample: Option<String> = None;
    // 与 `insert_persona_context` 对齐：它落进 wire 的是 trim 过的人格，
    // 这里不 trim 的话 `contains` 会因为首尾空白而漏判。
    let persona = persona.trim();
    for message in messages {
        // 角色与内容一起进哈希：同一段文字换个角色是另一份请求。
        hasher.update(role_label(&message.role).as_bytes());
        hasher.update([0x1f]);
        hasher.update(message.content.as_bytes());
        hasher.update([0x1e]);
        total_bytes += message.content.len() as u64;
        match &message.role {
            Roles::System => {
                system = system.saturating_add(1);
                // 人格那条 system **不算未知**：它自己有 `persona_present` /
                // `persona_bytes` 两个专门字段（`insert_persona_context` 落进 wire 的
                // 就是配置原文）。若也算进未知，每次请求都会背上一条假未知，
                // 真正该盯的数（漏登记的指令）就被淹掉了。
                if !persona.is_empty() && message.content == persona {
                    // 它就是人格本身，跳过账本识别。
                } else {
                    let (labels, uncovered) = classify(&message.content, catalogue);
                    for label in labels {
                        if !known_instructions.iter().any(|known| known == label) {
                            known_instructions.push(label.to_owned());
                        }
                    }
                    // 只有**真的存在没人认领的字节**才算一条未知消息：
                    // 一条已登记指令后面被续了一段没登记的正文，也要能看见。
                    if uncovered > 0 {
                        unknown_system_count = unknown_system_count.saturating_add(1);
                        unknown_system_bytes = unknown_system_bytes.saturating_add(uncovered);
                        // 只留**第一条**：一次请求里出现多段未识别正文时，
                        // 第一条通常就是漏登记的那条；全列出来反而看不清。
                        if unknown_system_sample.is_none() {
                            unknown_system_sample = Some(bounded_sample(&message.content));
                        }
                    }
                }
            }
            Roles::User => user = user.saturating_add(1),
            Roles::Data => data = data.saturating_add(1),
            Roles::Assistant => assistant = assistant.saturating_add(1),
        }
        if !persona.is_empty() && message.content.contains(persona) {
            persona_present = true;
        }
    }
    let fingerprint: [u8; 32] = hasher.finalize().into();
    known_instructions.sort();
    WireAudit {
        known_instructions,
        unknown_system_count,
        unknown_system_bytes,
        unknown_system_sample,
        fingerprint: fingerprint
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        message_count: u16::try_from(messages.len()).unwrap_or(u16::MAX),
        total_bytes: u32::try_from(total_bytes).unwrap_or(u32::MAX),
        system_count: system,
        user_count: user,
        data_count: data,
        assistant_count: assistant,
        persona_present,
        persona_bytes: u32::try_from(persona.len()).unwrap_or(u32::MAX),
    }
}

/// 角色的稳定拼写（进哈希用）。
///
/// 用穷举 `match` 而不是 Debug：Debug 的拼写不是契约，改名会**静默**改掉所有历史指纹，
/// 而指纹的全部意义就是"同样的输入给同样的值"。
fn role_label(role: &Roles) -> &'static str {
    match role {
        Roles::System => "system",
        Roles::User => "user",
        Roles::Data => "data",
        Roles::Assistant => "assistant",
    }
}

/// 建表（幂等）。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(&ddl()).execute(pool).await?;
    for statement in COLUMN_MIGRATIONS {
        query(statement).execute(pool).await?;
    }
    for statement in INDEXES {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

/// 落一条审计。调用方负责 best-effort。
pub(super) async fn append(
    pool: &PgPool,
    occurred_at: DateTime<Utc>,
    purpose: &str,
    audit: &WireAudit,
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = query(&format!(
        "INSERT INTO {TABLE} (
            occurred_at, purpose, fingerprint, message_count, total_bytes,
            system_count, user_count, data_count, assistant_count,
            persona_present, persona_bytes,
            known_instructions, unknown_system_count, unknown_system_bytes
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)"
    ))
    .bind(occurred_at)
    .bind(purpose.to_owned())
    .bind(audit.fingerprint.clone())
    .bind(i32::from(audit.message_count))
    .bind(i32::try_from(audit.total_bytes).unwrap_or(i32::MAX))
    .bind(i32::from(audit.system_count))
    .bind(i32::from(audit.user_count))
    .bind(i32::from(audit.data_count))
    .bind(i32::from(audit.assistant_count))
    .bind(audit.persona_present)
    .bind(i32::try_from(audit.persona_bytes).unwrap_or(i32::MAX))
    .bind(audit.known_instructions.clone())
    .bind(i32::from(audit.unknown_system_count))
    .bind(i32::try_from(audit.unknown_system_bytes).unwrap_or(i32::MAX))
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// 按保留期清理。`retention_days <= 0` 表示"不清理"。
pub(super) async fn prune(
    pool: &PgPool,
    now: DateTime<Utc>,
    retention_days: i64,
) -> Result<u64, sqlx_core::error::Error> {
    if retention_days <= 0 {
        return Ok(0);
    }
    let cutoff = now - Duration::days(retention_days);
    let outcome = query(&format!("DELETE FROM {TABLE} WHERE occurred_at < $1"))
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(outcome.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::{WireAudit, inspect};
    use crate::model::{BotMemory, Roles};

    fn message(role: Roles, content: &str) -> BotMemory {
        BotMemory {
            role,
            content: content.to_owned(),
        }
    }

    /// **指纹跟着内容走，不跟着条数走。**
    ///
    /// 这是它存在的唯一理由：同一份请求永远同一个值，改一个字就变——
    /// 于是"这条请求从哪天开始不一样了"是可回答的。
    #[test]
    fn fingerprint_changes_with_content_and_role_but_not_with_noise() {
        let persona = "你叫芸汐。";
        let base = vec![
            message(Roles::System, persona),
            message(Roles::User, "在吗"),
        ];
        let first = inspect(&base, persona, &[]);
        let again = inspect(&base, persona, &[]);
        assert_eq!(first.fingerprint, again.fingerprint, "同样的输入必须同值");

        let mut with_extra = base.clone();
        with_extra.push(message(Roles::System, "新增的一条指令"));
        assert_ne!(
            first.fingerprint,
            inspect(&with_extra, persona, &[]).fingerprint,
            "多一条消息必须换指纹"
        );

        let edited = vec![
            message(Roles::System, persona),
            message(Roles::User, "在吗？"),
        ];
        assert_ne!(
            first.fingerprint,
            inspect(&edited, persona, &[]).fingerprint,
            "改一个字必须换指纹"
        );

        let role_flipped = vec![message(Roles::User, persona), message(Roles::User, "在吗")];
        assert_ne!(
            first.fingerprint,
            inspect(&role_flipped, persona, &[]).fingerprint,
            "同一段文字换个角色是另一份请求"
        );
    }

    /// 形状计数与人格在场判定。
    #[test]
    fn shape_counts_roles_and_spots_the_persona() {
        let persona = "你叫芸汐。";
        let messages = vec![
            message(Roles::System, persona),
            message(Roles::System, "工具说明"),
            message(Roles::User, "在吗"),
            message(Roles::Data, "外部资料"),
            message(Roles::Assistant, "在的"),
        ];
        let audit = inspect(&messages, persona, &[]);
        assert_eq!(audit.message_count, 5);
        assert_eq!(audit.system_count, 2);
        assert_eq!(audit.user_count, 1);
        assert_eq!(audit.data_count, 1);
        assert_eq!(audit.assistant_count, 1);
        assert!(audit.persona_present);
        assert_eq!(audit.persona_bytes as usize, persona.len());
        assert_eq!(
            audit.total_bytes as usize,
            messages.iter().map(|m| m.content.len()).sum::<usize>()
        );

        // 人格不在场时如实记 false——这一格正是"提示词退役"要看的那个数。
        let without = vec![message(Roles::User, "在吗")];
        let audit = inspect(&without, persona, &[]);
        assert!(!audit.persona_present);
        assert_eq!(
            audit.persona_bytes as usize,
            persona.len(),
            "字节数记的是配置值"
        );
    }

    /// **落库 → 读回 → 保留期清理，整条路走一遍。**
    ///
    /// 指纹是"零提示词"验收的取证基础，所以它必须真的进得了库、读得回来、
    /// 且按天老去——只在内存里算得对，等于没取证。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn wire_audit_rows_round_trip_and_age_out() {
        use super::{append, initialize_schema, inspect, prune};
        use chrono::{Duration, Utc};
        use sqlx_core::query::query;
        use sqlx_core::row::Row;
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                initialize_schema(&pool).await.expect("should initialize");

                let persona = "你叫芸汐。";
                // 三条 system：人格（走自己的字段）、一条登记过的、一条没登记的。
                // 三列新字段（标签 / 未识别条数 / 未识别字节）都必须真的进得了库。
                let registered = "登记过的指令";
                let unregistered = "一段没人登记的系统指令";
                let catalogue: &[(&'static str, &'static str)] = &[("marker", registered)];
                let purpose = format!("test-{}", uuid::Uuid::new_v4().simple());
                let messages = vec![
                    message(Roles::System, persona),
                    message(Roles::System, registered),
                    message(Roles::System, unregistered),
                    message(Roles::User, "在吗"),
                ];
                let audit = inspect(&messages, persona, catalogue);
                assert_eq!(audit.known_instructions, vec!["marker".to_owned()]);
                assert_eq!(audit.unknown_system_count, 1, "只有那条没登记的算未知");
                assert_eq!(
                    audit.unknown_system_bytes as usize,
                    unregistered.len(),
                    "未识别字节要按字节算，不是按字数"
                );
                let now = Utc::now();
                assert_eq!(
                    append(&pool, now, &purpose, &audit).await.expect("append"),
                    1
                );

                let row = query(
                    "SELECT fingerprint, message_count, system_count, user_count, \
                     persona_present, persona_bytes, known_instructions, \
                     unknown_system_count, unknown_system_bytes \
                     FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("should read the audit row");
                assert_eq!(row.get::<String, _>("fingerprint"), audit.fingerprint);
                assert_eq!(row.get::<i32, _>("message_count"), 4);
                assert_eq!(row.get::<i32, _>("system_count"), 3);
                assert_eq!(row.get::<i32, _>("user_count"), 1);
                assert!(row.get::<bool, _>("persona_present"), "人格在场要如实记");
                assert_eq!(row.get::<i32, _>("persona_bytes") as usize, persona.len());
                // 新增三列：TEXT[] 的绑定与读回最容易在类型上出错（INTEGER vs BIGINT、
                // 数组元素类型），所以这三条断言就是这一格的网。
                assert_eq!(
                    row.get::<Vec<String>, _>("known_instructions"),
                    audit.known_instructions,
                    "已识别标签要按数组原样读回"
                );
                assert_eq!(
                    row.get::<i32, _>("unknown_system_count") as u16,
                    audit.unknown_system_count
                );
                assert_eq!(
                    row.get::<i32, _>("unknown_system_bytes") as u32,
                    audit.unknown_system_bytes
                );
                assert_eq!(
                    row.get::<i32, _>("unknown_system_bytes") as usize,
                    unregistered.len(),
                    "未识别字节要如实落库"
                );

                // 保留期 0 = 不清理。
                assert_eq!(prune(&pool, now, 0).await.expect("noop"), 0);

                // 过期的行按保留期走掉，期内的留下。
                let stale = now - Duration::days(40);
                assert_eq!(
                    append(&pool, stale, &purpose, &audit).await.expect("stale"),
                    1
                );
                assert!(prune(&pool, now, 30).await.expect("prune") >= 1);
                let remaining: i64 = sqlx_core::query_scalar::query_scalar(
                    "SELECT COUNT(*) FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("count");
                assert_eq!(remaining, 1, "保留期内那一行要留下");
            });
    }

    /// **识别是"包含"，不是"前缀"**：线上 system 消息是拼出来的。
    ///
    /// `core_plain_turn_instruction` 把正文契约、语音、唱歌、贴纸、状态候选接成一条，
    /// `with_chat_style` 又把口语化契约接在后面。前缀匹配只能认出排第一的那个，
    /// 其余几个再活跃也永远不上账——而**少报看起来正好像"已经退役"**。
    #[test]
    fn classify_reports_every_carrier_inside_a_composed_message() {
        let catalogue: &[(&'static str, &'static str)] =
            &[("alpha", "甲指令"), ("beta", "乙指令"), ("gamma", "丙指令")];
        // 真实形状：常量直接接常量，`with_chat_style` 会在中间插两个换行。
        let composed = "甲指令\n\n乙指令";
        let (labels, uncovered) = super::classify(composed, catalogue);
        assert!(labels.contains(&"alpha"), "排第一的要在场");
        assert!(
            labels.contains(&"beta"),
            "被拼在后面的也要在场，否则审计会持续少报"
        );
        assert!(!labels.contains(&"gamma"), "没出现的不能凭空记上");
        assert_eq!(uncovered, 0, "拼接处那两个换行不算没人认领的正文");
    }

    /// **往已登记指令后面续一段没登记的正文，必须被算出来。**
    ///
    /// 若按"整条命中就算已知"，这段尾巴会被静默吞掉——而它恰恰是最该看见的东西
    /// （有人往提示词里加了新指令却忘了登记）。所以未识别字节按**区间并集**算。
    #[test]
    fn unregistered_prose_appended_to_a_known_instruction_is_not_masked() {
        let catalogue: &[(&'static str, &'static str)] = &[("alpha", "甲指令")];
        let tail = "这段没人登记";
        let (labels, uncovered) = super::classify(&format!("甲指令{tail}"), catalogue);
        assert_eq!(labels, vec!["alpha"]);
        assert_eq!(uncovered as usize, tail.len(), "只该算没人认领的那一段");
    }

    /// **人格那条 system 不算未知，且未识别只按"真没人认领"记。**
    ///
    /// 人格有自己两个字段；若把它也算进未知，每次请求都会背一条假未知，
    /// 真正该盯的数（漏登记的指令）就被淹掉了。
    #[test]
    fn inspect_skips_the_persona_and_counts_only_uncovered_bytes() {
        let persona = "你叫芸汐。";
        // 线上 system 消息装的是**完整的指令常量**，数据走 `Roles::Data`。
        // 夹具用半截文本会凭空造出"未识别字节"，那等于把测试变成自证。
        let greeting = "你好，我是芸汐。";
        let rules = "规则如下：只答被问到的，不额外展开。";
        let catalogue: &[(&'static str, &'static str)] =
            &[("greeting", greeting), ("rules", rules)];
        let tail = "一段没人登记的系统指令";
        let messages = vec![
            message(Roles::System, persona), // 人格：不算未知
            message(Roles::System, greeting),
            message(Roles::System, rules),
            message(Roles::System, rules), // 同一条出现两次只记一次标签
            message(Roles::System, tail),  // 完全没登记
            message(Roles::User, "你好，我是用户"), // user 不参与识别
        ];
        let audit = inspect(&messages, persona, catalogue);
        assert_eq!(
            audit.known_instructions,
            vec!["greeting".to_owned(), "rules".to_owned()],
            "命中的标签去重且有序"
        );
        assert_eq!(audit.unknown_system_count, 1, "只有真没人认领的那条算未知");
        assert_eq!(audit.unknown_system_bytes as usize, tail.len());
        // 光有"1 段 / 47 字节"排查不了任何事：必须看得出**是哪一段**。
        assert_eq!(
            audit.unknown_system_sample.as_deref(),
            Some(tail),
            "摘录要指向真没人认领的那条，不能是人格、也不能是登记过的"
        );
        assert!(audit.persona_present, "人格在场要如实记");
        // 未识别的字节**不计入**已知标签；两个数一起看才说明问题。
        assert_eq!(audit.system_count, 5);
    }

    /// **摘录是有上限的，且不按字节切。**
    ///
    /// 两个理由各有一条断言：上限是"别把日志刷成一片正文"，
    /// 按字符是"别把中文字切成半个"——后者只会在中文上现形，
    /// 而线上那一段全是中文。
    #[test]
    fn the_sample_is_bounded_and_never_splits_a_character() {
        let limit = super::UNKNOWN_SAMPLE_CHARS;
        let long: String = "字".repeat(limit + 50);
        let sample = super::bounded_sample(&long);
        assert_eq!(
            sample.chars().count(),
            limit + 1,
            "超长只能留 {} 个字，末尾那个是省略号",
            limit
        );
        assert!(sample.ends_with('…'), "截断了就要看得出来被截断了");
        assert_eq!(
            sample.chars().take(limit).collect::<String>(),
            "字".repeat(limit),
            "留下的必须是开头那几个字"
        );

        let exact = "字".repeat(limit);
        assert_eq!(
            super::bounded_sample(&exact),
            exact,
            "刚好到上限不算被截断，不该多一个省略号"
        );

        // 换行会被压成空格：一段正文横在日志里就没法看了。
        assert_eq!(
            super::bounded_sample("第一行\n\n第二行\t第三行"),
            "第一行 第二行 第三行"
        );
    }

    /// **语料里不许出现宿主指令。**
    ///
    /// 这是这条投影存在的全部理由：system 那一段正是要被退役的提示词，
    /// 把它当上下文写进训练集，等于把旧提示词焊进语料——以后训出来的模型
    /// 学的还是"照着那份提示词说话"。
    #[test]
    fn the_conversation_projection_drops_every_host_instruction() {
        // 投影**不需要账本**：它整类丢掉 system，而不是逐条比对是不是已登记指令。
        // 这样"漏登记的 system 正文"也不会漏进语料——那是这套审计唯一想抓的东西，
        // 让它同时成为语料污染源就自相矛盾了。
        let messages = vec![
            message(Roles::System, "你叫芸汐。"),
            message(Roles::System, "规则如下：一二三"),
            message(Roles::System, "一段没人登记的系统指令"),
            message(Roles::User, "在吗"),
            message(Roles::Assistant, "在的"),
            message(Roles::Data, "{world-context}今天下雨"),
        ];
        let projected = super::conversation_projection(&messages, 65_536);
        assert!(
            projected.contains("user: 在吗"),
            "用户的话要留下：{projected}"
        );
        assert!(projected.contains("assistant: 在的"), "她自己的话要留下");
        assert!(
            projected.contains("data: {world-context}今天下雨"),
            "类型化状态投影属于允许清单 ③，退役之后仍在，所以留"
        );
        for leaked in ["你叫芸汐", "规则如下", "没人登记"] {
            assert!(
                !projected.contains(leaked),
                "宿主指令漏进语料了（{leaked}）：{projected}"
            );
        }
    }

    /// **超长时保最新那一轮。** 从右边截会把"这一轮该回什么"切掉，
    /// 剩下的历史对训练毫无用处。
    #[test]
    fn the_conversation_projection_keeps_the_newest_turn_when_truncated() {
        // 判据要落在"最旧的那一头没了"，不能落在"某个子串不见了"：
        // 旧内容是一长串重复字，被保留下来的**它的尾巴**照样含那些字
        // （第一版就是这么写错的，断言以错误的理由失败）。
        let newest = "最新这一句";
        let messages = vec![
            message(Roles::User, &format!("最旧的开头{}", "很".repeat(200))),
            message(Roles::User, newest),
        ];
        let projected = super::conversation_projection(&messages, 64);
        assert!(projected.len() <= 64, "不许超上限：{}", projected.len());
        assert!(
            projected.ends_with(&format!("user: {newest}")),
            "最新的那一轮必须留到结尾：{projected}"
        );
        assert!(
            !projected.contains("最旧的开头"),
            "被截掉的应该是最旧的那一头：{projected}"
        );
    }

    /// 截断**不许在 UTF-8 中间切断**，也不许超上限——中文一个字三字节，
    /// 按字节切是最容易出 panic 的地方。
    #[test]
    fn truncation_never_splits_a_character() {
        for limit in 1..80usize {
            let messages = vec![message(Roles::User, &"中文字符".repeat(20))];
            let projected = super::conversation_projection(&messages, limit);
            assert!(
                projected.len() <= limit,
                "limit={limit} 时超了：{} 字节",
                projected.len()
            );
            // 能走到这里就说明没有在字符中间切开（否则上面构造 String 时就 panic 了）。
            assert!(std::str::from_utf8(projected.as_bytes()).is_ok());
        }
    }

    /// 四个角色各有拼写（穷举 `match`：加一个角色会编译不过，而不是静默换掉历史指纹）。
    #[test]
    fn every_role_has_a_stable_label() {
        assert_eq!(super::role_label(&Roles::System), "system");
        assert_eq!(super::role_label(&Roles::User), "user");
        assert_eq!(super::role_label(&Roles::Data), "data");
        assert_eq!(super::role_label(&Roles::Assistant), "assistant");
        // 空消息序列也要给出一个确定的指纹，而不是 panic。
        let empty: WireAudit = inspect(&[], "x", &[]);
        assert_eq!(empty.message_count, 0);
        assert_eq!(empty.fingerprint.len(), 64, "SHA-256 十六进制是 64 个字符");
    }
}

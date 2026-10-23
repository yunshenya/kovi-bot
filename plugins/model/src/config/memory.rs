use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct MemoryConfig {
    /// 本机嵌入服务开关（默认开）。关掉或服务不可用时，记忆检索退回纯词面。
    embedding_enabled: bool,
    /// 嵌入服务地址（只监听回环）。
    embedding_url: String,
    /// 嵌入模型名，随向量一起存，换模型时据此让旧向量失效。
    embedding_model: String,
    /// 单次嵌入请求超时（秒）。
    embedding_timeout_secs: u64,
    /// 一轮维护最多回填多少条记忆的向量（避免维护任务卡住）。
    embedding_backfill_batch: usize,
    /// 是否用交叉编码器对融合后的候选重排（默认开）。关掉即只用融合顺序。
    embedding_rerank_enabled: bool,
    /// 最多重排几条候选。重排是两段文本一起过模型，只该用在已经筛出来的少量候选上。
    embedding_rerank_top_n: usize,
    /// 语义那一路的最低相似度（千分比，默认 450 ≈ 0.45）。
    ///
    /// **这条阈值是必须的，不是调优**：语义检索总会返回 top-K，而 BGE 的分数是压缩的
    /// ——实测真实记忆里"完全无关"约 0.36、"确实相关"约 0.52。没有阈值，融合会把无关
    /// 记忆插到词面命中前面，**语义那一路反而让检索变差**。低于阈值就当作"没有相关的"，
    /// 老老实实退回词面结果。
    embedding_min_similarity_millis: u32,
    /// **数据库连接池上限（默认 5，与历史行为一致）。**
    ///
    /// 全进程共用这一个池：记忆、提醒、agent run/task、executive 持久化都排它。
    /// 巡检报告（`docs/known-issues-log-review-2026-09-12.md` 的 P0-3）记录过一次
    /// "5 条不够"造成的饥饿（acquire 113.93s、后台任务 pool timed out）。
    /// **调大之前先确认整机余量**：那次的根因是内存压力把 PG 拖慢，盲目加并发只会
    /// 让更多请求一起挤在慢查询上，并加重 OOM。所以这里只把它变成可调，默认不动。
    database_pool_max_connections: usize,
    /// 取连接的最长等待（秒，默认 30 = sqlx 默认值）。
    ///
    /// 调小是让它**快速失败**：后台任务宁可早报错，也别排队 30 秒把别的任务一起拖住
    /// （巡检报告里 executive 持久化被拖垮就是这条链的下游）。
    database_acquire_timeout_secs: u64,
    /// **失控保护，不是管理手段。**
    ///
    /// 以前它是 1000，于是"记不记得住"由"数到第 1000 条"决定：两张记忆表都按
    /// `ROW_NUMBER() > 1000` 直接 DELETE，等于按一个数字遗忘。
    ///
    /// 现在按 Hindsight 的思路：原始记忆是事实来源，让它自然老去——由
    /// [`Self::retention_days`]（保留期，且高重要性记忆受保护）与去重决定去留，
    /// 真正该紧的是**检索层**（每次带进上下文的条数），不是存储层。这个值只在
    /// 出现病态增长（例如某个 bug 每秒写几千条）时兜底，届时会打日志说明。
    max_entries: usize,
    /// **召回账本开关（默认开）。**
    ///
    /// 记的是"这一轮召回了哪些记忆、名次与各分量如何"（表 `yunxi_memory_recalls`）。
    /// 它是 P0 的采集项：学习型 reranker 的训练标签、以及"回忆即强化"这条假设的
    /// 对照数据都出自这里，而**回放数据无法事后补采**，所以默认就开着。
    /// 关掉即立刻停写（已写入的行按下面的保留期自然老去）。
    recall_log_enabled: bool,
    /// 召回账本的保留天数（默认 30）。它是训练数据不是事实来源，所以比记忆的
    /// `retention_days` 短；填 0 表示不清理（只建议在离线分析期间这样设）。
    recall_log_retention_days: i64,
    retention_days: i64,
    /// 群聊旁观身份行（`yunxi_dialogue_samples.purpose = speaker_attribution`）
    /// 的保留天数。默认 14，比开口语料短：它只给 shadow 对齐发言人，不是训练
    /// 样本。填 0 表示不清理这一类（开口语料仍走 [`Self::retention_days`] 无关
    /// 的 30 天语料窗）。
    speaker_attribution_retention_days: i64,
    /// Episode records have a longer, independent retention window than the
    /// short-lived V1 memory cache.
    episode_retention_days: i64,
    /// Hard maximum for known Episode statuses in one Mind scope. Protected
    /// known records are ranked first; unknown statuses are retained fail-closed
    /// and do not participate in eviction.
    episode_max_per_scope: usize,
    /// Salience at or above this value protects an episode from maintenance
    /// cleanup. The same threshold also protects strongly emotional episodes.
    episode_protected_salience: f32,
    /// 表情包素材的保留天数（有消费点，见 `sticker_ttl_days()`）。
    ///
    /// 这里曾经还有 `profile_ttl_days` / `summary_ttl_days`：两个键**全仓没有任何消费点**，
    /// 却被模板写成"画像/摘要保留天数"，让人以为它们会被清理（审计 A12）。删掉之后，
    /// 旧配置里残留的键会被往返判据报成未知键（启动只 WARN、后台保存会拒收），所以
    /// 删键的同一批里也把 `bot.conf.toml` / `bot.conf.example.toml` 里的键清掉了。
    sticker_ttl_days: i64,
    data_minimization: bool,
    runtime_history_ttl_secs: u64,
    max_conversation_messages: usize,
    max_conversation_tokens: usize,
    contextual_memory_limit: usize,
    maintenance_interval_secs: u64,
    summary_keep_recent_messages: usize,
    summary_max_chars: usize,
    /// 是否允许模型在上下文不足时自主检索当前会话范围内的长期记忆。
    autonomous_query_enabled: bool,
    /// 单次回复最多允许执行多少轮自主记忆查询。
    autonomous_query_max_rounds: u8,
    /// 每轮自主查询最多返回多少条记忆。
    autonomous_query_max_results: usize,
    /// 自主查询允许回看的最长天数。
    autonomous_query_max_days: u32,
    /// 是否把 Core 回合写进长期记忆（默认开）。
    ///
    /// Core 是线上回复主力，但聊天的记忆写入一直只有 V1 那条链路（`MEMORY_REPOSITORY`
    /// 写 `kovi_bot_memories`）。Core 接管之后 V1 只剩极少数回合，长期记忆于是停止增长，
    /// 而 Core 召回又按 context 前缀读旧表——两头都停在旧世界。打开这个开关，Core 会把
    /// 「对方说的 + 她回的」写成 v2 记忆，并借适配器自动生成的 legacy 投影回到旧表。
    ///
    /// 设计与取舍见 [docs/yunxi-memory-v2-writeback.md](../../docs/yunxi-memory-v2-writeback.md)。
    /// 关掉即立刻停写（已写入的行不受影响，按 `retention_days` 自然老去）。
    core_writeback_enabled: bool,
    /// 是否让模型自己决定记什么（`memory.remember` 工具，默认开）。
    ///
    /// [`Self::core_writeback_enabled`] 记的是"聊过什么"（每个投递成功的回合照抄一遍），
    /// 这个开关记的是"她判断值得留下的东西"——用户说出的偏好、身份细节、约定。
    /// 关掉只是不再提供这个工具，机械留档不受影响。
    model_memory_enabled: bool,
    /// 是否把"读过但没回"的回合也写进长期记忆（默认开）。
    ///
    /// Core 路的长期记忆是"投递成功才写"：被抽样进语义评估、最后判沉默的回合
    /// 什么都不留——她**读过了**（模型判定、短期上下文里也有），一小时后却像从没
    /// 发生过；反倒是没被抽样的噪声会被 Host 那条观察流留档。打开这个开关，沉默
    /// 回合也留一条入站行（不含回复行），语义上就是"她看到过"。
    ///
    /// 与 [`Self::core_writeback_enabled`] 的关系：那个开关决定"写不写"，这个决定
    /// "沉默回合算不算数"，关掉即回到旧行为（只写投递成功的回合）。
    silent_turn_writeback_enabled: bool,
    /// 沉默回合落档的重要度（0..=100，默认 15）。
    ///
    /// 故意压得比对话行低：召回是查询驱动的，低重要度让它们只在语义/字面命中
    /// 时才浮上来，不与真实对话抢 `contextual_memory_limit` 的位置。
    silent_turn_importance: u8,
    /// 同一会话每小时最多落档多少条沉默回合（默认 20）。
    ///
    /// 护栏针对的是"接续窗口内确定性放行"——热闹的群可以在一小时内让大量未点名
    /// 消息进入语义评估。超限只留日志，不落档：宁可丢冷场噪声，也不让观察流把
    /// 召回池冲淡。
    silent_turn_hourly_limit: usize,
    /// **检索质量开关（默认开）。** 关掉即立刻回到词面子串 + 字典序融合那一套，
    /// 包括 `STRPOS` 候选与不足时用最近记忆补满。这是 phase 4 的 kill switch。
    semantic_retrieval_enabled: bool,
    /// 普通查询的综合分地板（千分比，默认 350 ≈ 0.35）。低于此分的候选不进提示词。
    retrieval_min_score_millis: u32,
    /// 短 / 低信息量查询的地板（千分比，默认 550）。「差一点」这类三字句走这条。
    retrieval_short_query_min_score_millis: u32,
    /// 一轮提示词最多注入多少条检索记忆（档案除外）。
    retrieval_total_budget: usize,
    /// 注入正文的字符预算（约等于 token 预算；中文一字一记）。
    retrieval_token_budget_chars: usize,
    /// 单一来源（会话 / 人物 / …）最多留下几条。
    retrieval_per_source_budget: usize,
    /// MMR 的 λ（千分比，默认 700 ≈ 0.7）：越大越看重相关，越小越看重多样。
    retrieval_mmr_lambda_millis: u32,
    /// 硬去重的字符 n-gram Jaccard 门槛（千分比，默认 800 ≈ 0.8）。
    /// 只收近乎同一句；同主题的不同事实交给 MMR λ，不在这里砍。
    retrieval_near_duplicate_jaccard_millis: u32,
    /// 两边都有 embedding 时，余弦 ≥ 这个千分比（默认 950 ≈ 0.95）也算硬重复。
    retrieval_near_duplicate_cosine_millis: u32,
    /// 检索查询从最近几轮对话拼出来（含当前这句）。
    retrieval_window_turns: usize,
    /// 非空白字符少到这个数、且信息量不够时，当作短查询。
    retrieval_uninformative_char_ceiling: usize,
    /// 召回时丢掉她自己刚刚发出去的会话行（秒，默认 300）。
    ///
    /// 线上 2026-10-08：她刚发出的叫错名字的回复几秒后被语义召回顶到第一，
    /// 用户的更正反而排后面。填 0 关闭这条排除。
    exclude_own_outgoing_secs: i64,
    /// 召回账本除过线候选外，再保留综合分最高的这么多行（默认 16），供离线评估。
    recall_ledger_top_n: usize,
    /// 单次召回写入账本的硬上限（默认 48）。过线 ∪ top N 之后再截断。
    recall_ledger_max_rows: usize,
    /// 词面证据门槛（千分比，默认 250 ≈ 0.25）。
    ///
    /// 只统计候选池里不够常见的命中词。铺满候选池的常见词贡献 0，新鲜度和重要度
    /// 只负责给已经过门的结果排序，不能单独把弱匹配放进来。语义相似度仍走
    /// [`Self::retrieval_min_score_millis`]，够高时可以单独过门。
    retrieval_evidence_min_millis: u32,
    /// 对话、事件、情绪的新鲜度半衰期（天，默认 30）。
    ///
    /// 新鲜度约为 `2^(-天数/半衰期)`。调大则旧闲聊掉得慢，调小则更快让位给新对话。
    retrieval_freshness_half_life_days: f32,
    /// 档案、事实、偏好的新鲜度半衰期（天，默认 3650）。
    ///
    /// 长期事实不跟闲聊用同一条衰减。填 0 表示这类完全不随时间变淡。
    retrieval_fact_freshness_half_life_days: f32,
}

impl MemoryConfig {
    pub fn embedding_enabled(&self) -> bool {
        self.embedding_enabled
    }

    pub fn embedding_url(&self) -> &str {
        &self.embedding_url
    }

    pub fn embedding_model(&self) -> &str {
        &self.embedding_model
    }

    pub fn embedding_timeout_secs(&self) -> u64 {
        self.embedding_timeout_secs.max(1)
    }

    pub fn database_pool_max_connections(&self) -> usize {
        self.database_pool_max_connections
    }

    pub fn database_acquire_timeout_secs(&self) -> u64 {
        self.database_acquire_timeout_secs
    }

    pub fn embedding_backfill_batch(&self) -> usize {
        self.embedding_backfill_batch.max(1)
    }

    pub fn embedding_rerank_enabled(&self) -> bool {
        self.embedding_rerank_enabled
    }

    pub fn embedding_rerank_top_n(&self) -> usize {
        self.embedding_rerank_top_n.clamp(1, 32)
    }

    pub fn embedding_min_similarity(&self) -> f32 {
        self.embedding_min_similarity_millis.min(1_000) as f32 / 1_000.0
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn retention_days(&self) -> i64 {
        self.retention_days
    }

    pub fn speaker_attribution_retention_days(&self) -> i64 {
        self.speaker_attribution_retention_days
    }

    pub fn recall_log_enabled(&self) -> bool {
        self.recall_log_enabled
    }

    pub fn recall_log_retention_days(&self) -> i64 {
        self.recall_log_retention_days
    }

    pub fn episode_retention_days(&self) -> i64 {
        self.episode_retention_days
    }

    pub fn episode_max_per_scope(&self) -> usize {
        self.episode_max_per_scope
    }

    pub fn episode_protected_salience(&self) -> f32 {
        self.episode_protected_salience
    }

    pub fn sticker_ttl_days(&self) -> i64 {
        self.sticker_ttl_days
    }

    pub fn data_minimization(&self) -> bool {
        self.data_minimization
    }

    pub fn core_writeback_enabled(&self) -> bool {
        self.core_writeback_enabled
    }

    pub fn model_memory_enabled(&self) -> bool {
        self.model_memory_enabled
    }

    pub fn silent_turn_writeback_enabled(&self) -> bool {
        self.silent_turn_writeback_enabled
    }

    pub fn silent_turn_importance(&self) -> u8 {
        self.silent_turn_importance
    }

    pub fn silent_turn_hourly_limit(&self) -> usize {
        self.silent_turn_hourly_limit
    }

    pub fn semantic_retrieval_enabled(&self) -> bool {
        self.semantic_retrieval_enabled
    }

    pub fn retrieval_window_turns(&self) -> usize {
        self.retrieval_window_turns
    }

    /// Map host knobs onto Core's ranking policy. Kill switch → `legacy()`.
    pub fn retrieval_policy(&self) -> yunxi_core::RetrievalPolicy {
        if !self.semantic_retrieval_enabled {
            return yunxi_core::RetrievalPolicy::legacy();
        }
        let mut policy = yunxi_core::RetrievalPolicy::semantic_default();
        policy.min_score = self.retrieval_min_score_millis.min(1_000) as f32 / 1_000.0;
        policy.short_query_min_score =
            self.retrieval_short_query_min_score_millis.min(1_000) as f32 / 1_000.0;
        policy.total_budget = self.retrieval_total_budget.clamp(1, 32);
        policy.token_budget_chars = self.retrieval_token_budget_chars.clamp(64, 8_192);
        policy.per_source_budget = self.retrieval_per_source_budget.clamp(1, 16);
        policy.mmr_lambda = self.retrieval_mmr_lambda_millis.min(1_000) as f32 / 1_000.0;
        policy.near_duplicate_jaccard =
            self.retrieval_near_duplicate_jaccard_millis.min(1_000) as f32 / 1_000.0;
        policy.near_duplicate_cosine =
            self.retrieval_near_duplicate_cosine_millis.min(1_000) as f32 / 1_000.0;
        policy.window_turns = self.retrieval_window_turns.clamp(1, 16);
        policy.uninformative_char_ceiling = self.retrieval_uninformative_char_ceiling.clamp(1, 32);
        policy.exclude_own_outgoing_secs = self.exclude_own_outgoing_secs.clamp(0, 3_600);
        policy.recall_ledger_top_n = self.recall_ledger_top_n.clamp(1, 128);
        policy.recall_ledger_max_rows = self.recall_ledger_max_rows.clamp(1, 256);
        policy.evidence_min = self.retrieval_evidence_min_millis.min(1_000) as f32 / 1_000.0;
        policy.freshness_half_life_days = self.retrieval_freshness_half_life_days;
        policy.fact_freshness_half_life_days = self.retrieval_fact_freshness_half_life_days;
        policy
    }

    pub fn runtime_history_ttl_secs(&self) -> u64 {
        self.runtime_history_ttl_secs
    }

    pub fn max_conversation_messages(&self) -> usize {
        self.max_conversation_messages
    }

    pub fn contextual_memory_limit(&self) -> usize {
        self.contextual_memory_limit
    }

    pub fn max_conversation_tokens(&self) -> usize {
        self.max_conversation_tokens
    }

    pub fn maintenance_interval_secs(&self) -> u64 {
        self.maintenance_interval_secs
    }

    pub fn summary_keep_recent_messages(&self) -> usize {
        self.summary_keep_recent_messages
    }

    pub fn summary_max_chars(&self) -> usize {
        self.summary_max_chars
    }

    pub fn autonomous_query_enabled(&self) -> bool {
        self.autonomous_query_enabled
    }

    pub fn autonomous_query_max_rounds(&self) -> u8 {
        self.autonomous_query_max_rounds
    }

    pub fn autonomous_query_max_results(&self) -> usize {
        self.autonomous_query_max_results
    }

    pub fn autonomous_query_max_days(&self) -> u32 {
        self.autonomous_query_max_days
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=64).contains(&self.database_pool_max_connections) {
            return Err(anyhow::anyhow!(
                "memory.database_pool_max_connections 必须在 1 到 64 之间"
            ));
        }
        if !(1..=600).contains(&self.database_acquire_timeout_secs) {
            return Err(anyhow::anyhow!(
                "memory.database_acquire_timeout_secs 必须在 1 到 600 秒之间"
            ));
        }
        if self.max_entries == 0 {
            return Err(anyhow::anyhow!("memory.max_entries 必须大于 0"));
        }
        if self.retention_days <= 0 {
            return Err(anyhow::anyhow!("memory.retention_days 必须大于 0"));
        }
        // 0 是"不清理"，负数是笔误——分开判，别让笔误静默变成"永不清理"。
        if self.recall_log_retention_days < 0 {
            return Err(anyhow::anyhow!(
                "memory.recall_log_retention_days 不能为负（0 表示不清理）"
            ));
        }
        if !(0..=3_650).contains(&self.speaker_attribution_retention_days) {
            return Err(anyhow::anyhow!(
                "memory.speaker_attribution_retention_days 必须在 0 到 3650 天之间（0 表示不清理）"
            ));
        }
        if !(1..=3_650).contains(&self.episode_retention_days) {
            return Err(anyhow::anyhow!(
                "memory.episode_retention_days 必须在 1 到 3650 天之间"
            ));
        }
        if !(1..=4_096).contains(&self.episode_max_per_scope) {
            return Err(anyhow::anyhow!(
                "memory.episode_max_per_scope 必须在 1 到 4096 之间"
            ));
        }
        if !self.episode_protected_salience.is_finite()
            || !(0.0..=1.0).contains(&self.episode_protected_salience)
        {
            return Err(anyhow::anyhow!(
                "memory.episode_protected_salience 必须在 0 到 1 之间"
            ));
        }
        if self.sticker_ttl_days <= 0 {
            return Err(anyhow::anyhow!("memory.sticker_ttl_days 必须大于 0"));
        }
        if self.runtime_history_ttl_secs == 0 {
            return Err(anyhow::anyhow!(
                "memory.runtime_history_ttl_secs 必须大于 0"
            ));
        }
        if self.max_conversation_messages < 3 {
            return Err(anyhow::anyhow!(
                "memory.max_conversation_messages 不能小于 3"
            ));
        }
        if self.max_conversation_tokens < 512 {
            return Err(anyhow::anyhow!(
                "memory.max_conversation_tokens 不能小于 512"
            ));
        }
        if self.contextual_memory_limit == 0 {
            return Err(anyhow::anyhow!("memory.contextual_memory_limit 必须大于 0"));
        }
        if self.maintenance_interval_secs == 0 {
            return Err(anyhow::anyhow!(
                "memory.maintenance_interval_secs 必须大于 0"
            ));
        }
        if self.summary_keep_recent_messages == 0
            || self.summary_keep_recent_messages.saturating_add(2) > self.max_conversation_messages
        {
            return Err(anyhow::anyhow!(
                "memory.summary_keep_recent_messages 必须大于0，且至少为下一轮用户和机器人回复预留两个位置"
            ));
        }
        if self.summary_max_chars < 100 {
            return Err(anyhow::anyhow!("memory.summary_max_chars 不能小于 100"));
        }
        if self.autonomous_query_max_rounds == 0 || self.autonomous_query_max_rounds > 3 {
            return Err(anyhow::anyhow!(
                "memory.autonomous_query_max_rounds 必须在 1 到 3 之间"
            ));
        }
        if self.autonomous_query_max_results == 0 || self.autonomous_query_max_results > 20 {
            return Err(anyhow::anyhow!(
                "memory.autonomous_query_max_results 必须在 1 到 20 之间"
            ));
        }
        if self.autonomous_query_max_days == 0 {
            return Err(anyhow::anyhow!(
                "memory.autonomous_query_max_days 必须大于 0"
            ));
        }
        if self.silent_turn_importance > 100 {
            return Err(anyhow::anyhow!(
                "memory.silent_turn_importance 必须在 0 到 100 之间"
            ));
        }
        if self.silent_turn_hourly_limit == 0 || self.silent_turn_hourly_limit > 1_000 {
            return Err(anyhow::anyhow!(
                "memory.silent_turn_hourly_limit 必须在 1 到 1000 之间"
            ));
        }
        if self.retrieval_min_score_millis > 1_000 {
            return Err(anyhow::anyhow!(
                "memory.retrieval_min_score_millis 必须在 0 到 1000 之间"
            ));
        }
        if self.retrieval_short_query_min_score_millis > 1_000 {
            return Err(anyhow::anyhow!(
                "memory.retrieval_short_query_min_score_millis 必须在 0 到 1000 之间"
            ));
        }
        if !(1..=32).contains(&self.retrieval_total_budget) {
            return Err(anyhow::anyhow!(
                "memory.retrieval_total_budget 必须在 1 到 32 之间"
            ));
        }
        if !(64..=8_192).contains(&self.retrieval_token_budget_chars) {
            return Err(anyhow::anyhow!(
                "memory.retrieval_token_budget_chars 必须在 64 到 8192 之间"
            ));
        }
        if !(1..=16).contains(&self.retrieval_per_source_budget) {
            return Err(anyhow::anyhow!(
                "memory.retrieval_per_source_budget 必须在 1 到 16 之间"
            ));
        }
        if self.retrieval_mmr_lambda_millis > 1_000 {
            return Err(anyhow::anyhow!(
                "memory.retrieval_mmr_lambda_millis 必须在 0 到 1000 之间"
            ));
        }
        if self.retrieval_near_duplicate_jaccard_millis > 1_000 {
            return Err(anyhow::anyhow!(
                "memory.retrieval_near_duplicate_jaccard_millis 必须在 0 到 1000 之间"
            ));
        }
        if self.retrieval_near_duplicate_cosine_millis > 1_000 {
            return Err(anyhow::anyhow!(
                "memory.retrieval_near_duplicate_cosine_millis 必须在 0 到 1000 之间"
            ));
        }
        if !(1..=16).contains(&self.retrieval_window_turns) {
            return Err(anyhow::anyhow!(
                "memory.retrieval_window_turns 必须在 1 到 16 之间"
            ));
        }
        if !(1..=32).contains(&self.retrieval_uninformative_char_ceiling) {
            return Err(anyhow::anyhow!(
                "memory.retrieval_uninformative_char_ceiling 必须在 1 到 32 之间"
            ));
        }
        if !(0..=3_600).contains(&self.exclude_own_outgoing_secs) {
            return Err(anyhow::anyhow!(
                "memory.exclude_own_outgoing_secs 必须在 0 到 3600 之间"
            ));
        }
        if !(1..=128).contains(&self.recall_ledger_top_n) {
            return Err(anyhow::anyhow!(
                "memory.recall_ledger_top_n 必须在 1 到 128 之间"
            ));
        }
        if !(1..=256).contains(&self.recall_ledger_max_rows) {
            return Err(anyhow::anyhow!(
                "memory.recall_ledger_max_rows 必须在 1 到 256 之间"
            ));
        }
        if !(1..=1_000).contains(&self.retrieval_evidence_min_millis) {
            return Err(anyhow::anyhow!(
                "memory.retrieval_evidence_min_millis 必须在 1 到 1000 之间"
            ));
        }
        if !self.retrieval_freshness_half_life_days.is_finite()
            || !(1.0..=3_650.0).contains(&self.retrieval_freshness_half_life_days)
        {
            return Err(anyhow::anyhow!(
                "memory.retrieval_freshness_half_life_days 必须在 1 到 3650 天之间"
            ));
        }
        if !self.retrieval_fact_freshness_half_life_days.is_finite()
            || !(0.0..=36_500.0).contains(&self.retrieval_fact_freshness_half_life_days)
        {
            return Err(anyhow::anyhow!(
                "memory.retrieval_fact_freshness_half_life_days 必须在 0 到 36500 天之间（0 表示长期事实不衰减）"
            ));
        }
        Ok(())
    }
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            embedding_enabled: true,
            embedding_url: "http://127.0.0.1:6112".to_string(),
            embedding_model: "bge-small-zh-v1.5".to_string(),
            embedding_timeout_secs: 20,
            embedding_backfill_batch: 128,
            embedding_min_similarity_millis: 450,
            database_pool_max_connections: 5,
            database_acquire_timeout_secs: 30,
            embedding_rerank_enabled: true,
            embedding_rerank_top_n: 12,
            max_entries: 50_000,
            recall_log_enabled: true,
            recall_log_retention_days: 30,
            retention_days: 30,
            speaker_attribution_retention_days: 14,
            episode_retention_days: 365,
            episode_max_per_scope: 128,
            episode_protected_salience: 0.7,
            sticker_ttl_days: 90,
            data_minimization: true,
            runtime_history_ttl_secs: 3_600,
            max_conversation_messages: 25,
            max_conversation_tokens: 6_000,
            contextual_memory_limit: 5,
            maintenance_interval_secs: 86_400,
            summary_keep_recent_messages: 15,
            summary_max_chars: 1_500,
            autonomous_query_enabled: true,
            autonomous_query_max_rounds: 2,
            autonomous_query_max_results: 8,
            autonomous_query_max_days: 3_650,
            core_writeback_enabled: true,
            model_memory_enabled: true,
            silent_turn_writeback_enabled: true,
            silent_turn_importance: 15,
            silent_turn_hourly_limit: 20,
            semantic_retrieval_enabled: true,
            retrieval_min_score_millis: 350,
            retrieval_short_query_min_score_millis: 550,
            retrieval_total_budget: 8,
            retrieval_token_budget_chars: 1_600,
            retrieval_per_source_budget: 4,
            retrieval_mmr_lambda_millis: 700,
            retrieval_near_duplicate_jaccard_millis: 800,
            retrieval_near_duplicate_cosine_millis: 950,
            retrieval_window_turns: 6,
            retrieval_uninformative_char_ceiling: 6,
            exclude_own_outgoing_secs: 300,
            recall_ledger_top_n: 16,
            recall_ledger_max_rows: 48,
            retrieval_evidence_min_millis: 250,
            retrieval_freshness_half_life_days: 30.0,
            retrieval_fact_freshness_half_life_days: 3_650.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryConfig;

    #[test]
    fn episode_retention_defaults_are_longer_and_bounded() {
        let config = MemoryConfig::default();
        assert_eq!(config.episode_retention_days(), 365);
        assert_eq!(config.speaker_attribution_retention_days(), 14);
        assert_eq!(config.episode_max_per_scope(), 128);
        assert!((config.episode_protected_salience() - 0.7).abs() < f32::EPSILON);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn episode_retention_rejects_invalid_limits() {
        let config = MemoryConfig {
            episode_retention_days: 0,
            ..MemoryConfig::default()
        };
        assert!(config.validate().is_err());

        let config = MemoryConfig {
            episode_max_per_scope: 0,
            ..MemoryConfig::default()
        };
        assert!(config.validate().is_err());

        let config = MemoryConfig {
            episode_protected_salience: f32::NAN,
            ..MemoryConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn older_memory_configuration_uses_episode_defaults() {
        let config: MemoryConfig = kovi::toml::from_str(
            "max_entries = 50000\nretention_days = 30\nsticker_ttl_days = 90\nruntime_history_ttl_secs = 3600\nmax_conversation_messages = 25\nmax_conversation_tokens = 6000\ncontextual_memory_limit = 5\nmaintenance_interval_secs = 86400\nsummary_keep_recent_messages = 15\nsummary_max_chars = 1500\nautonomous_query_enabled = true\nautonomous_query_max_rounds = 2\nautonomous_query_max_results = 8\nautonomous_query_max_days = 3650\n",
        )
        .expect("older memory configuration should remain compatible");
        assert_eq!(config.episode_retention_days(), 365);
        assert_eq!(config.speaker_attribution_retention_days(), 14);
        assert_eq!(config.episode_max_per_scope(), 128);
        assert!((config.episode_protected_salience() - 0.7).abs() < f32::EPSILON);
        let policy = config.retrieval_policy();
        assert_eq!(policy.exclude_own_outgoing_secs, 300);
        assert_eq!(policy.recall_ledger_top_n, 16);
        assert_eq!(policy.recall_ledger_max_rows, 48);
        assert!((policy.evidence_min - 0.25).abs() < f32::EPSILON);
        assert!((policy.freshness_half_life_days - 30.0).abs() < f32::EPSILON);
        assert!((policy.fact_freshness_half_life_days - 3_650.0).abs() < f32::EPSILON);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn retrieval_policy_maps_host_knobs_and_the_kill_switch() {
        let config = MemoryConfig::default();
        let policy = config.retrieval_policy();
        assert!(policy.enabled);
        assert!((policy.min_score - 0.35).abs() < f32::EPSILON);
        assert_eq!(policy.total_budget, 8);
        assert_eq!(policy.per_source_budget, 4);
        assert_eq!(policy.window_turns, 6);
        assert_eq!(policy.exclude_own_outgoing_secs, 300);
        assert_eq!(policy.recall_ledger_top_n, 16);
        assert_eq!(policy.recall_ledger_max_rows, 48);
        assert!((policy.evidence_min - 0.25).abs() < f32::EPSILON);
        assert!((policy.freshness_half_life_days - 30.0).abs() < f32::EPSILON);
        assert!((policy.fact_freshness_half_life_days - 3_650.0).abs() < f32::EPSILON);
        assert!((policy.near_duplicate_jaccard - 0.8).abs() < f32::EPSILON);
        assert!((policy.near_duplicate_cosine - 0.95).abs() < f32::EPSILON);

        let killed = MemoryConfig {
            semantic_retrieval_enabled: false,
            ..MemoryConfig::default()
        };
        let legacy = killed.retrieval_policy();
        assert!(!legacy.enabled);
        assert_eq!(legacy.total_budget, 32);
        assert_eq!(legacy.per_source_budget, 32);
    }

    /// 删掉的两个死键仍然**能加载**（审计 A12）。
    ///
    /// 生产那份 `bot.conf.toml` 是从上一版 release 继承来的，删键那一刻它里面大概率还留着
    /// 这两行。配置加载不做 `deny_unknown_fields`：未知键只被"往返判据"报出来（启动 WARN、
    /// 后台保存拒收），不拒绝启动——所以删键不需要与停机/部署同步，但**必须**在部署后把
    /// 服务端配置里那两行清掉，否则后台改配置会 400。
    #[test]
    fn obsolete_ttl_keys_still_load_as_tolerated_unknown_keys() {
        let config: MemoryConfig =
            kovi::toml::from_str("profile_ttl_days = 90\nsummary_ttl_days = 30\n")
                .expect("残留的死键不该让配置加载失败");
        assert_eq!(config.episode_retention_days(), 365);
        assert_eq!(config.speaker_attribution_retention_days(), 14);
        assert_eq!(config.sticker_ttl_days(), 90);
    }

    #[test]
    fn speaker_attribution_retention_defaults_to_fourteen_and_rejects_invalid() {
        assert_eq!(
            MemoryConfig::default().speaker_attribution_retention_days(),
            14
        );
        assert!(
            MemoryConfig {
                speaker_attribution_retention_days: 0,
                ..MemoryConfig::default()
            }
            .validate()
            .is_ok(),
            "0 表示不清理旁观身份行"
        );
        assert!(
            MemoryConfig {
                speaker_attribution_retention_days: -1,
                ..MemoryConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            MemoryConfig {
                speaker_attribution_retention_days: 3_651,
                ..MemoryConfig::default()
            }
            .validate()
            .is_err()
        );
    }
}

# 云汐离线回放评估工具

## 概述

这套工具用于离线评估云汐的对话决策质量，支持：

1. **导出工具**：从生产数据库导出对话样本和回合回放记录，自动脱敏
2. **回放评估**：离线重放决策路径，生成混淆矩阵、倾向性加权准确率等指标
3. **对比分析**：对比不同配置版本的决策效果

## 快速开始

### 1. 导出数据集

在生产服务器上运行（只读访问数据库）：

```bash
# 设置数据库连接
export DATABASE_URL="postgresql://user:pass@host:5432/database"

# 必需：设置脱敏密钥（用于稳定的伪标识）
export REDACTION_KEY="$(openssl rand -hex 32)"
# 或使用固定密钥（多次导出保持一致）
export REDACTION_KEY="your-secret-key-keep-it-safe"

# 可选：限制导出行数（默认各取 10000 行）
export LIMIT=1000

# 导出到 JSONL 文件（强制只读模式）
cargo run --bin export-eval-dataset --release

# 或指定输出路径
OUTPUT_PATH=/tmp/eval-dataset.jsonl cargo run --bin export-eval-dataset --release
```

**测试模式**（仅用于验证工具，不用于生产）：

```bash
# 使用随机临时密钥（每次运行生成不同伪标识）
cargo run --bin export-eval-dataset --release -- --ephemeral-key
```

导出的 JSONL 文件包含：
- 对话样本（`yunxi_dialogue_samples`）：上下文和回复
- 回合回放（`yunxi_turn_replays`）：决策记录和倾向性分数

**脱敏规则**：
- QQ 号 → `user_xxxxxxxxxxxx`（HMAC-SHA-256 哈希前 12 位）
- 群号 → `group_xxxxxxxxxxxx`
- 群名片/QQ昵称 → `nick_xxxxxxxx`（哈希前 8 位）

**安全保障**：
- 数据库连接强制只读模式（`default_transaction_read_only=on`）
- 脱敏密钥必需（拒绝硬编码回退）
- 随机密钥需显式 `--ephemeral-key` 标志

### 2. 下载数据集到本地

```bash
scp server:/tmp/eval-dataset.jsonl ./
```

### 3. 运行基线评估

```bash
cargo run --bin replay-eval --release eval-dataset.jsonl

# 或指定输出路径
OUTPUT_JSON=baseline-report.json OUTPUT_MD=baseline-report.md \
  cargo run --bin replay-eval --release eval-dataset.jsonl
```

生成两个报告文件：
- `eval-report.json`：机器可读的 JSON 格式
- `eval-report.md`：人类可读的 Markdown 格式

### 4. 调整配置并重新评估

修改 `yunxi-core` 的配置参数后：

```bash
# 重新构建
cargo build --release

# 重新评估（使用同一数据集）
OUTPUT_JSON=tuned-report.json OUTPUT_MD=tuned-report.md \
  cargo run --bin replay-eval --release eval-dataset.jsonl
```

### 5. 对比两次评估结果

手动对比 JSON 文件中的关键指标：

```bash
diff <(jq '.decision_metrics.confusion_matrix' baseline-report.json) \
     <(jq '.decision_metrics.confusion_matrix' tuned-report.json)
```

或使用 `diff` 命令对比 Markdown 报告。

## 输出指标

### 决策评估

- **混淆矩阵**：实际决策（发言/沉默）vs 预期决策的交叉统计
- **准确率**：决策一致的比例
- **精确率/召回率/F1**：针对"发言"决策的分类指标
- **倾向性加权准确率**：使用逆倾向性加权的反事实估计（OPE）
- **发言率/沉默率**：整体决策分布
- **表达处置分布**：`impulse_spoken` / `impulse_silenced` / `no_impulse` 等

### 提示词统计

- Token 数量分布：最小/最大/平均/中位/P95
- 用于评估上下文窗口使用情况

### 回复统计

- 回复长度分布：最小/最大/平均
- **控制文本泄漏检测**：识别"留空"、"保持安静"等控制指令泄漏到回复中

## 测试数据

项目包含合成测试数据：

```bash
cargo run --bin replay-eval --release apps/yunxi-cli/fixtures/synthetic-eval-dataset.jsonl
```

该数据集包含 3 个对话样本和 3 个回合回放，可用于验证工具正常运行。

## 注意事项

1. **数据安全**：
   - 导出工具默认脱敏，但仍建议在受控环境运行
   - 不要将真实对话数据提交到 Git 仓库
   - `REDACTION_KEY` 必须保密：泄漏后伪标识可被反查

2. **数据库访问**：
   - 导出工具在连接和会话级别强制只读（`default_transaction_read_only=on`）
   - 启动时验证只读模式，失败则拒绝运行
   - 不会修改生产数据
   - 建议在低峰时段导出以减少数据库负载

3. **评估限制**：
   - 当前版本不支持实时调用 LLM 生成回复对比
   - 决策重放基于记录的 `shadow_decision` 和 `expression_disposition`
   - 提示词 token 估算仅为粗略值（实际 token 数取决于模型分词器）

4. **版本管理**：
   - 每次评估应记录 `policy_version` 和代码提交 SHA
   - 建议为每次配置调整创建独立的评估报告目录

## 架构说明

### 导出工具（`export-eval-dataset`）

- 直接查询 PostgreSQL 表 `yunxi_dialogue_samples` 和 `yunxi_turn_replays`
- 使用正则表达式识别并替换敏感信息
- 输出 JSONL 格式（每行一个 JSON 对象）

### 回放评估（`replay-eval`）

- 解析 JSONL 数据集
- 计算混淆矩阵：将 `chosen_action` 与 `shadow_decision`/`expression_disposition` 对比
- 倾向性加权：使用 `propensity` 字段进行逆倾向性加权
- 检测控制文本泄漏：匹配已知控制模式
- 估算 token 数：基于中英文字符数粗略估算

### 未来扩展

可能的增强方向：

- [ ] 实时 LLM 调用：支持重新生成回复并对比
- [ ] 记忆召回模拟：离线重放记忆检索过程
- [ ] 注意力系统模拟：重放注意力评估逻辑
- [ ] 自动化 diff 工具：结构化对比两个报告
- [ ] Web 界面：可视化评估结果

## 故障排除

### 导出失败

```
Error: relation "yunxi_dialogue_samples" does not exist
```

**原因**：数据库未初始化评估表。  
**解决**：确保运行的是包含评估表的 commit（>= 2b82ee9）。

```
ERROR: REDACTION_KEY environment variable is required.
```

**原因**：未设置脱敏密钥。  
**解决**：
- 生产导出：`export REDACTION_KEY="$(openssl rand -hex 32)"`
- 测试验证：添加 `--ephemeral-key` 标志

```
Error: Failed to enable read-only mode
```

**原因**：数据库不支持 `default_transaction_read_only` 参数。  
**解决**：检查 PostgreSQL 版本（需要 9.5+），或检查用户权限。

### 回放失败

```
Error: No such file or directory
```

**原因**：JSONL 文件路径错误。  
**解决**：检查文件路径，确保已从服务器下载数据集。

### Token 估算不准确

**原因**：简化的字符计数无法精确反映模型分词结果。  
**解决**：这是已知限制，实际 token 数需要使用模型的分词器计算。

## 相关文档

- [云汐长期计划](../../docs/yunxi-mindnet-v2-lifelong-plan.md)：P0/P1/P2 路线图
- [回放账本设计](../../plugins/model/src/yunxi/replay_store.rs)：评估数据来源
- [对话语料设计](../../plugins/model/src/yunxi/dialogue_store.rs)：样本数据来源

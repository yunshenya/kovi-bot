# 芸汐何时接话

普通 QQ 好友说「嗯嗯」，前一句可能是「想继续听吗？」也可能是「我先去睡啦」。这里的网络读取同一好友最近的对话，选择留白、继续等、交给现有大模型理解。它只参与第一层判断，具体说什么、最终是否发送仍由原有对话和投递流程决定。

## 运行路径

1. [入口](../../crates/yunxi-runtime/src/continuous/jepa.rs)在检查未读消息后调用[私聊策略](../../crates/yunxi-runtime/src/continuous/peer_dm.rs)。只接收 QQ 普通好友的私聊，末句必须来自当前主体。向前遇到缺少身份或不同主体的消息时截断，去掉与旧主体相连的回复。群聊、主人、显式触发、需要表情载荷的庆祝及权重校验失败的情况沿用原路径。
2. [推理](../../crates/yunxi-runtime/src/continuous/peer_dm/network.rs)使用同一个房间最多 8 条消息。每条最多 32 个 Unicode 字符，超长取首尾各 16 个，ASCII 字母转小写，词表外的字符共享未知向量。文字编码和训练时的随机未知字符替换均见 [train.py](train.py)。
3. 每个成员用一层字符级、两层消息级 Transformer。采用[《Attention Is All You Need》](https://arxiv.org/pdf/1706.03762)中的多头自注意力、残差、层归一化和正弦位置编码。这里使用因果掩码、4 个头、16 维隐藏状态、32 维 SiLU 前馈层和末位置读出。字符层和最后一层只需末位置的查询，所有位置都提供键和值。中间消息层保留全序列。
4. 消息还带 10 个观测值，包括说话方、未读标记、两种消息间隔表示、截断后长度、距最后一条消息的时间、等待是否到期，以及问号、分句标点、省略号。首条间隔固定为零。说话人 ID、房间 ID、训练类别及未来消息都不进入网络。
5. 三个成员分别在开发集上做温度校准，平均三类分数后归一化，其他动作概率为零。现有仲裁器将分数接近的情况交给大模型。等待沿用最后一条消息起算的 18 秒上限，到期重新判断，仍为等待则结束这一轮。网络没有工具或发送权限，不能越过停止指令、配额和回执约束。

## 本地复现

从仓库根目录执行。训练使用 CPU 上的 Python 3.12.14、PyTorch 2.14.0 和 safetensors 0.8.0。Rust 直接编入冻结的权重，运行时不需要 Python、联网下载或额外服务。以下命令先验证仓库中的权重，重训和参考向量写入独立临时目录。

```sh
set -eu
py=.venv-training/bin/python
dir=training/peer_turn
model=crates/yunxi-runtime/src/continuous/peer_dm
out=$(mktemp -d)
"$py" -B "$dir/evaluate.py" "$model/policy.safetensors" --show-errors
"$py" -B "$dir/evaluate.py" "$model/policy.safetensors" --regression
"$py" -B "$dir/reference.py" "$model/policy.safetensors" "$out/reference.json"
cargo test --locked -p yunxi-runtime --lib -- continuous::peer_dm:: continuous::attention_core::
cargo test --locked -p yunxi-agent --bin yunxi-agent -- jarvis::server::turn_tests::peer_dm::
"$py" -B "$dir/train.py" "$out/candidate.safetensors" --epochs 28
"$py" -B "$dir/evaluate.py" "$out/candidate.safetensors" --show-errors
"$py" -B "$dir/reference.py" "$out/candidate.safetensors" "$out/candidate.json"
```

替换权重时，将参考向量一起更新，再跑上面的 Rust 测试。九组向量覆盖问答、收尾、交错的追问、长文本、空文本、未知字符和时钟异常。逐项对比校准后分数，绝对误差须小于 `2e-4`。改动窗口、特征次序、等待期限或注意力计算时，保持训练和运行时一致。

## 权重与评估记录

[合成器](data.py)不读取 QQ 聊天记录。生成样本时改变话题、说话方、字数和两种时间间隔，也构造成对样本，只交换上下文顺序或改变消息到达的间隔。训练集去重并排除开发集的末句后有 52,262 条，开发集有 1,903 条。每个成员训练 28 轮，保留开发集负对数似然最低的一轮，再在开发集上标定温度。开发集参与选模，不能作为独立验收。

| 随机种子 | 选中轮次 | 温度 |
|---|---:|---:|
| 2718 | 24 | 0.775 |
| 3141 | 24 | 0.775 |
| 5772 | 28 | 0.825 |

词表包含 506 个字符，另有未知向量。每个成员有 14,819 个训练参数，合计 44,457 个。[随程序编入的权重](../../crates/yunxi-runtime/src/continuous/peer_dm/policy.safetensors)共 194,440 字节，SHA-256 为 `8e56f3d4341a1a32efe879e011d5b6969ecc7bad228a34f760ccd981eeebe0ae`。

[评估脚本](evaluate.py)默认读取最后留出的 146 个手工对话样例，忽略参与者、未读状态与时钟，按截断、转小写和未知字符替换后的整段文字排除与训练、开发和两轮探索的重合。`--regression` 单列曾用于调试的两组样例，分别命中 107/108、109/110，其中早期样例可能与训练数据重合。

| 同一份权重的推理方式 | 与预期一致 | 仅交换前文顺序的 36 段 |
|---|---:|---:|
| 完整模型 | 141/146 | 33/36 |
| 关闭两层消息间注意力，保留字符编码 | 118/146 | 18/36 |
| 只给最后一条消息及其自身特征 | 110/146 | 18/36 |
| 将消息间隔、等待时长和到期标记归零 | 127/146 | 33/36 |

这些对照只改变推理输入或计算路径，没有重新训练。默认仲裁的概率差估算同样命中 141/146。该估算只考虑前两类概率差低于 0.45 时转交理解，真实房间还会检查信任、指令、节奏和预算。

| 预期动作 | 留白 | 等待 | 交给大模型 |
|---|---:|---:|---:|
| 留白 | 30 | 0 | 4 |
| 等待 | 0 | 15 | 1 |
| 交给大模型 | 0 | 0 | 96 |

偏差集中在对方已说「等等我打字有点慢」时仍请求理解，以及看展话题的一句陈述之后，把四种短确认当成要继续聊天。这些样例包含同一话题的变体，所用标签反映设计判断。不能用这个分数推算真实 QQ 的回复率、延迟或真人相似度。网络本身不生成措辞，也不在线学习。

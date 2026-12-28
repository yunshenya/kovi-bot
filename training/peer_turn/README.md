# 芸汐何时接话

主人和好友的 QQ 私聊共用一套冻结的 Transformer。它看最近几轮谁说过什么、哪些消息还没读，输出留白、继续等、交给大模型理解三个概率。第一次道别、双方已经道过别、说完又想起一个问题，可以得到不同的判断。运行时不匹配告别词，不数重复次数，也不给主人单独设置沉默门槛。

## 运行路径

1. [连续环](../../crates/yunxi-runtime/src/continuous/loop_engine.rs)在私聊直达消息进入大模型前调用[同一个策略](../../crates/yunxi-runtime/src/continuous/jepa.rs)。普通未读消息从习惯策略进入。[私聊窗口](../../crates/yunxi-runtime/src/continuous/peer_dm.rs)只收同一主体的对话及已经确认发出的回答。遇到缺少身份或不同主体的消息时截断，去掉与旧主体相连的回答。群聊、其他平台、主动目标、需要表情载荷的庆祝和权重不可用的情况沿用原路径。
2. [推理](../../crates/yunxi-runtime/src/continuous/peer_dm/network.rs)最多读取 8 条消息，每条取 32 个 Unicode 字符，超长取首尾各 16 个。ASCII 字母转小写，词表外的字符共享未知向量。[训练脚本](train.py)还会随机遮去少量已知字符。
3. 三个成员各用一层字符级、两层消息级 Transformer。沿用[《Attention Is All You Need》](https://arxiv.org/abs/1706.03762)的多头缩放点积注意力、残差、层归一化和正弦位置编码。这里用因果掩码、4 个头、16 维隐藏状态、32 维 SiLU 前馈层和末位置读出。字符层与最后一层只需末位置的查询，所有位置都提供键和值。中间消息层保留全序列。
4. 每条消息带 11 个观测值，包括说话方、未读标记、两种消息间隔表示、截断后长度、距最后一条消息的时间、等待是否到期、问号、分句标点、省略号和有无附件。首条间隔固定为零。旧快照没有附件标记时按纯文字处理。附件内容、角色权限、用户与房间标识、训练类别及未来消息都不进入网络。
5. 成员分别在开发集标定温度，平均三类分数后归一化。原仲裁器把难以区分的情况交给大模型。留白会读完消息，等待会保留原触发器，最长等到最后一条消息发出后 18 秒。到期再判断，仍为等待就结束该轮。升级时沿用原触发器，主人可以继续使用已有工具，好友不会得到主人权限。停止指令、排期、预算和发送确认仍由运行时负责。

## 本地复现

训练使用 CPU、Python 3.12.14、PyTorch 2.14.0 和 safetensors 0.8.0。权重编入 Rust 程序，运行时无需 Python 和单独的推理服务。从仓库根目录执行以下命令，重训产物写入临时目录。

```sh
set -eu
py=.venv-training/bin/python
dir=training/peer_turn
model=crates/yunxi-runtime/src/continuous/peer_dm
out=$(mktemp -d)
"$py" -B "$dir/evaluate.py" "$model/policy.safetensors" --show-errors
"$py" -B "$dir/evaluate.py" "$model/policy.safetensors" --regression
"$py" -B "$dir/reference.py" "$model/policy.safetensors" "$out/reference.json"
cmp "$out/reference.json" "$model/reference.json"
cargo test --locked -p yunxi-runtime --lib -- continuous::peer_dm:: continuous::attention_core::
cargo test --locked -p yunxi-agent --bin yunxi-agent -- jarvis::server::turn_tests::peer_dm:: jarvis::server::turn_tests::vision::
"$py" -B "$dir/train.py" "$out/candidate.safetensors" --epochs 28
"$py" -B "$dir/evaluate.py" "$out/candidate.safetensors" --show-errors
"$py" -B "$dir/reference.py" "$out/candidate.safetensors" "$out/candidate.json"
```

替换权重时一并更新参考向量并重跑 Rust 测试。15 组向量覆盖问答、首次道别、反复收尾、重新开口、交错的追问、有无附件、长文本、空文本、未知字符和时钟异常。Rust 和 PyTorch 的校准后分数逐项绝对误差须小于 `2e-4`。改动窗口、特征次序、等待期限或注意力计算时，保持训练和运行时一致。

## 权重与评估记录

[合成器](data.py)不读取 QQ 聊天记录。它构造末句相同但前文顺序、间隔、说话方或附件标记不同的成对样本，并把整窗文字完全相同的对话留给评测。训练集去重并排除开发集末句。每个成员训练 28 轮，保留开发集负对数似然最低的一轮。开发集还参与温度标定。本版训练集共 90,058 条，开发集共 3,723 条。

| 随机种子 | 选中轮次 | 温度 |
|---|---:|---:|
| 2718 | 23 | 0.750 |
| 3141 | 20 | 0.975 |
| 5772 | 14 | 0.850 |

词表包含 643 个字符，另有未知向量。每个成员有 17,027 个训练参数，合计 51,081 个。[随程序编入的权重](../../crates/yunxi-runtime/src/continuous/peer_dm/policy.safetensors)共 222,604 字节，SHA-256 为 `2bb663ad62d86545e11e187d091e1c8ac980bb9f63553559d02f963b3784e0f2`。

[评估脚本](evaluate.py)对整段文字做截断、ASCII 小写化和未知字符替换，排除与合成数据、早期探索用例和其他评测组的重合。比较时忽略说话方、未读标记、附件标记和时钟。三组手工样例分别检查日常对话、收尾与重开、附件标记。样例参与过开发诊断，组内存在相同话题的多个变体。`--regression` 另列两组可能与训练样本重合的探索用例，原始分类命中 107/108、110/110。

| 对照条件 | 日常对话 | 收尾与重开 | 附件对照 |
|---|---:|---:|---:|
| 旧版好友模型 | 141/146 | 96/148 | 12/16 |
| 共享模型 | 144/146 | 148/148 | 16/16 |
| 关闭两层消息间注意力 | 119/146 | 84/148 | 16/16 |
| 只给最后一条消息 | 110/146 | 84/148 | 16/16 |
| 去掉时钟观测 | 130/146 | 132/148 | 16/16 |
| 共享模型加默认仲裁概率差 | 145/146 | 148/148 | 16/16 |

旧版按原来的十维输入运行。其余各行共用新版权重。默认仲裁估算只在前两类概率差低于 0.45 时转交理解，实际房间还会检查信任、指令、节奏和预算。

在收尾组里，保持末句、说话方和时钟不变，只交换两段前文，完整模型命中 32/32。反复道别命中 32/32，重新提问或提出新需求命中 44/44。日常组有一次说完后被判为等待，仲裁将其转交理解。另有一次说「等我找找刚才那张图」被提前转交理解。

这些分数描述的是合成对话中的接话选择。网络不生成措辞，也不会在线更新权重。真人相似度、端到端延迟和实际回复率需要另外观察。

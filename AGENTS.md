# 本项目的工作规则（kovi-bot）

跨项目的通用行为约束在 `~/.dsh/AGENTS.md`，本文件只放**这个仓库专属**的内容：CI 到底跑什么、
发布走哪条通道、哪些坑已经踩过。冲突时以用户当场的要求为准。

---

## 1. 提交前必须跑"CI 实际跑的那一套"，而不是台账/文档里的验证清单

**为什么写这一条**：2026-09-16 的"拆门 + 查关系工具"那一轮，我一路只跑
`cargo test -p model --lib` 与 `cargo clippy -p model ...`，把 `cargo fmt --check` 整个跳过了，
还对用户汇报了"验证通过"；CI 一跑就红了 13 处格式差异，其中一处已经不只是排版——一次失败的
`edit` 把某测试函数的函数体首行并到了签名同一行，**编译得过、测试也过**，只有 fmt 才现形。
后果是用户替我发现了这个问题。台账里那份验证清单是**子集**，不是全集。

**做法：本地验证要照正本，不要照二手描述。** 正本是 `.github/workflows/ci.yml`，改动前先读它。
`rust` job 里与代码直接相关、本地可复现的部分按顺序是：

| # | CI 步骤 | 本地命令 | 本机前置 |
|---|---|---|---|
| 1 | Check formatting | `cargo fmt --all -- --check` | 无 |
| 2 | Run Clippy | `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | 无 |
| 3 | 平台依赖边界 | 见下方脚本片段 | 无 |
| 4 | Verify CI gate test names exist | `./scripts/ci-check-gate-names.sh` | 无 |
| 5 | Run tests | `cargo test --workspace --all-targets --locked` | 无 |
| 6 | SSRF 边界用例 | `cargo test -p model --lib --locked image_security::tests::rejects_non_public_or_ambiguous_image_urls -- --exact` | 无 |
| 7 | 并发/黑盒用例 | `cargo test -p model --features integration-tests --test boundary_integration --locked` | 无（真连库的用例自带 `ignored`） |

**只测 `-p model --lib` 是不够的**：CI 跑的是 `--workspace --all-targets`，而 `plugins/model` 只是
其中一个包。改了共享 crate（`crates/`）或加载项时，本地那一条窄命令看不见别处的编译错误。

第 3 步的脚本（CI 用内联 bash，这里给出等价命令）：

```bash
for package in yunxi-core yunxi-cli; do
  forbidden="$({
    cargo tree -p "$package" --edges normal --prefix none --format '{p}' |
      awk '{ name = tolower($1); if (name ~ /^(kovi|onebot|sqlx|postgres|tokio-postgres|sea-orm|diesel)(-|$)/) print }'
  })"
  if [[ -n "$forbidden" ]]; then
    echo "$package contains forbidden platform or storage dependencies:"; echo "$forbidden"; exit 1
  fi
done
```

需要 PostgreSQL / Redis 的那批用例（`DATABASE_URL` / `REDIS_URL`）本机通常跑不了，它们靠 lib 内的
`ignored` 跳过；CI 里由 service 容器提供。**不要把"本机跑不了"当成"可以跳过 fmt 与 clippy"**——
这两样恰恰不需要任何服务。

### 1.1 真库用例：不要拿"读回来的时间"跟内存里的 `Utc::now()` 比

Postgres 的 `TIMESTAMPTZ` 只到**微秒**，sqlx 绑 `chrono::DateTime<Utc>` 时按微秒截断，而
**Linux 的 `Utc::now()` 是纳秒**（macOS 恰好微秒对齐）。所以

```rust
let now = Utc::now();
… INSERT …  .bind(now) …
assert_eq!(读回来的 occurred_at, now);   // ← CI 上稳定红，本机永远绿
```

会在 CI 上以 `left: …025367Z` vs `right: …025367832Z` 的形式失败（2026-09-17 在
`reinforcement_decays_by_the_strength_clock_before_raising` 上真实发生过）。
判据要写成**与时钟精度无关**的样子：入库后先读一遍，动完之后再读一遍对拍（"没碰它"的
本意就是这个）；确实需要跟内存值比的，就把夹具**故意加一点纳秒残留**
（`Utc::now() + Duration::nanoseconds(123)`），让这类写法在本地也必然失败，而不是留给 CI。

同理：**本机 `cargo test -- --ignored` 全绿不代表 CI 全绿**——本机是把 58 条门禁当成一整批
并行跑的，CI 是**逐条 `--exact`** 跑的，两者的隔离条件不同（共享库里的残留行会让"整批跑"
出现互相干扰的假失败，也会掩盖真实的顺序依赖）。要复现 CI，就逐条按名字跑。

## 2. 工具链是钉住的，别让本地与 CI 漂开

`rust-toolchain.toml` 把 channel 钉在 `1.97.1`（components: clippy、rustfmt），CI 也显式装同一个版本。
`rustup` 会自动照它选工具链，所以一般不用管；但如果 fmt 检查在本地过、CI 不过（或反过来），
**第一个要查的是两边 rustfmt 版本是否一致**，而不是去怀疑格式规则。

## 3. 发布只走本地通道

```bash
./scripts/deploy-local.sh            # 编译 + 上传 + 原子切换 + readiness 校验（失败自动回滚）
./scripts/deploy-local.sh --dry-run  # 只编译打包，不上传
./scripts/deploy-local.sh --no-build # 复用已有产物
```

**禁止用 GitHub Actions 发布。** `.github/workflows/deploy.yml` 已按仓库策略加了守卫（任何
dispatch 立刻 `exit 1`）：那条路会用模板**整份重生成** `bot.conf.toml`，而仓库里
`KOVI_ALLOWED_FRIENDS` / `KOVI_ALLOWED_GROUPS` 没有配置，生成出来会把白名单收成"只有主人、
群为空"，把现有好友与群当场挡在门外。

发布要点（都踩过）：

- 新 release 的 `bot.conf.toml` / `.env` 是从**上一版 release 继承**的（`inherit_from="$previous"`，
  在切 symlink 之前读），所以直接改服务器上 `current/bot.conf.toml` 是有效的、不会被下次发布冲掉；
  想改部署专属覆盖就放 `runtime/bot.conf.override.toml`（不随发布重写、已被 gitignore）。
- 改 schema 必须**同批**清配置里的键，否则残留键会被往返判据判成未知键。启动时只是 `[WARN]`
  （不拒绝启动），但**后台保存会拒收**（400）。
- 验证生效用 `POST /api/config/reload`（返回合并后的生效配置），比把文件读回来对一眼可靠。
- 改服务器配置前先备份到 `/var/backups/kovi-bot-toml-<时间戳>`（写这个目录要 `sudo`，`current/`
  本身 ubuntu 可写）。

## 4. 哪些"顺手就改"在这个仓库要特别小心

- `bot.conf.toml` **故意保持跟踪**（见 `.gitignore` 里的说明），它是发布配置本身，不是漏网；
  而 `server-login`、`bot.conf.override.toml` 是忽略的。提交前用 `git check-ignore -v <文件>`
  确认，别把生产地址或凭据带上去。
- 本地 `target/` 会膨胀（实测到 17 GiB 以上）。CI 有一条 `du -sm target < 16384` 的检查，但那是
  在**干净的 checkout** 上量的，本地膨胀不会让 CI 变红。需要时用 `scripts/clean-target.sh`。
- `docs/` 下常有别的线的台账/计划（`*-ledger.md`、`*-runbook.md`）。它们是**任务来源**，不是
  本轮的验证清单，也不代表当前待办；不要顺着它们自己换任务。

## 5. 需要用户拍板的事，做成选项题让他选，不要埋在段落里

**为什么写这一条**：用户 2026-09-17 明确要求——"遇到这种需要我做决定的都搞成选项题让我选择"。
在此之前我习惯把方案写成散文段落（"我倾向 A；如果你想要 B 也行"），他得自己从段落里找问题、
拼选项、再回一段话。选项题把这件事变成点一下。

**必须用选项题的时机**（都属于"需要他拍板"，不是我能替他定的）：

- 多个都合理的实现方案，或我要在几个产品口径之间取舍；
- 对外可观察行为会变、或对外契约会动；
- 有真实代价的取舍（"更快但会漏"对"更全但更慢"这类）；
- 我推荐了某个方案，但他可能有别的偏好——**尤其是我"想改需求"的时候**（例如他点名要 A
  实现，我认为 B 更贴合某条边界）：把 A 与 B 都摆成选项让他挑，**不要自己替他拍板**。

**不要用选项题的时机**：纯粹的事实澄清、只读探查结论、他已经明确指定做法且没有歧义的执行。
选项题不是"每问一句都弹窗"——只在真的有分岔要选的时候用。

**怎么组织**（这样他点得动）：

- 一次问完同一批决策（跨主题的多个决策可以放在同一次调用里），不要反复打断；
- 每个问题 2–4 个选项；
- **推荐项排第一**，标签末尾加"（推荐）"，并用 `description` 一句话讲清代价与影响，
  而不是让他点开才知道选的是什么；
- 选项文案写"会发生什么"，不写抽象名词。

判断拿不准时按这条走：拿不准 → 做成选项题，比"我自己拍板 + 事后解释"便宜得多。


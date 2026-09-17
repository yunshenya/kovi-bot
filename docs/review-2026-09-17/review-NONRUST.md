# kovi-bot 全仓评审 —— 非 Rust 分片（scripts / CI / 依赖 / 配置）

审查员：NONRUST 分片。基线：当前工作区 HEAD = `664bcdb`（工作区干净，`git status --short` 空）。
范围：`scripts/`、`tools/`、`.github/workflows/`、workspace 与各 crate 的 `Cargo.toml`、`deny.toml`、
`rust-toolchain.toml`、`bot.conf.toml` / `bot.conf.example.toml` ↔ `plugins/model/src/config/`、`AGENTS.md`、`README.md`。
全部检查为只读：未改动工作区、未提交、未执行 `deploy-local.sh`、未连接任何服务器。

findings：7 条（最高级别 **medium**）。

---

### [medium] SSRF 边界门禁没被 `ci-assert-tests-ran.sh` 包住，也没被 `ci-check-gate-names.sh` 解析——测试改名后 CI 静默全绿

- 位置：`.github/workflows/ci.yml:92-95`；`scripts/ci-check-gate-names.sh:45`、`scripts/ci-check-gate-names.sh:47-60`；`scripts/ci-assert-tests-ran.sh:5-8`
- 判据：BUG
- 证据链：
  1) ci.yml 里 `-- --exact` 共 18 处；其中 17 处的名字由 `ci-assert-tests-ran.sh` 断言（`ci.yml:104/113/122/131/139/149/160/170/180/188/205/243/256/264/277/285/293` 共 17 处调用，`--exact` 在其后一行或循环体内），唯一例外是 `ci.yml:92-95` 的 SSRF 步骤：它直接 `cargo test -p model --lib --locked image_security::tests::rejects_non_public_or_ambiguous_image_urls -- --exact`，没有断言器。
  2) `ci-check-gate-names.sh:45` 只用正则 `ci-assert-tests-ran\.sh\s+([A-Za-z0-9_:]+)` 抓名字，`ci-check-gate-names.sh:47-60` 只抓 `for test in \` 列表块；裸 `cargo test ... -- --exact` 的名字两种写法都不匹配。实跑该脚本输出「CI 门禁测试 50 条」，`image_security::tests::...` 不在其中。
  3) 该仓自己写的判据：`scripts/ci-assert-tests-ran.sh:5-8` 「`cargo test <名字>` 与 `-- --exact` 在**名字不存在**时都会跑 0 个测试并以**退出码 0** 结束」。
  4) 本机实测（只读）：`cargo test -p model --lib --locked no_such_test_name_at_all_xyz -- --exact` → `exit=0`，`test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 1325 filtered out`。
  5) 该名字当前确实存在（`cargo test ... -- --list` → `1 test`），所以现在不会红；风险全在将来改名/移动/加 `#[ignore]`。
- 触发条件：任何人重命名、移动或删除 `image_security::tests::rejects_non_public_or_ambiguous_image_urls`（或给它加 `#[ignore]`），而没同步改 ci.yml。
- 后果：CI 在这一步仍返回 0、整条流水线仍绿；SSRF 边界用例（图片 URL 只允许公网、拒绝歧义地址）的实际覆盖静默消失，且没有任何一条门禁会发现。`AGENTS.md:26` 第 6 行让本地照抄的那条命令同样会「0 个用例但退出码 0」地假通过。
- 建议修法：把 `ci.yml:92-95` 改成 `./scripts/ci-assert-tests-ran.sh <名字> cargo test ...`；并让 `ci-check-gate-names.sh` 额外解析裸 `cargo test ... -- --exact` 的名字（或干脆禁止裸 `--exact` 门禁）。
- 置信度：已复核

---

### [medium] `deploy-local.sh` 用 HEAD 的 sha 当 release 身份，却不校验产物：`--no-build` 与「同 sha 重建」都会把旧二进制当新版本发布，readiness 照样通过

- 位置：`scripts/deploy-local.sh:274-292`（只有 mtime 警告）、`scripts/deploy-local.sh:239-269`（revision 只来自 HEAD）、`scripts/deploy-local.sh:319`、`scripts/deploy-local.sh:479`（release 目录已存在就整段跳过解包）、`scripts/deploy-local.sh:507/563/580`；`plugins/model/src/lib.rs:1212-1230`
- 判据：BUG
- 证据链：
  1) `revision` 只由 `git rev-parse HEAD`（`deploy-local.sh:239-243`）+ 脏工作区后缀（`:245-269`）决定，与 `target/<triple>/release/kovi-bot` 的内容没有任何绑定。
  2) `--no-build` 时唯一的检查是 mtime 比较（`:284-292`：`binary_epoch < head_epoch` 才 `warn`）。mtime 判定在两个方向都不成立：改了源码没重编（二进制比 HEAD 旧但源码 mtime 新）不报；`git checkout` 到旧提交、rebase/cherry-pick 带旧 committer date 的提交时，二进制**比 HEAD 新**，连警告都没有。
  3) readiness 无法兜住：`plugins/model/src/lib.rs:1216` 的 `write_ready_marker` 把 **`.env` 里的 `KOVI_DEPLOY_REVISION`**（部署脚本在 `:526-534` 写入本次 revision）作为 ready 文件内容，`:1220-1230` 原子写入；服务端 `deploy-local.sh:578-580` 比对的就是这个字符串。它证明的是「进程起来了并读到了这个 .env」，不是「跑的是这份代码」。release 目录名、`REVISION` 文件、`.env`、ready 文件、`admin/status_api.rs` 的 revision 全部来自同一个字符串。
  4) 第二半：`deploy-local.sh:479` `if ! test -d "$release"` —— release 目录已存在（同一 revision 发过、或上一轮发失败回滚过）时，整段解包/继承/校验被跳过，直接 `mv -Tf` 把 `current` 指回那个**旧目录**（`:557-573`），然后报「已切换并写入 readiness」。也就是说同 sha 下重新编译出来的产物永远不会被发上去，而脚本输出与首次发布一模一样。
- 触发条件：`./scripts/deploy-local.sh --no-build`，且产物不是当前 HEAD 编出来的；或者在同一 HEAD 上先发布/失败一次、再重新编译后重跑（revision 相同）。
- 后果：release 身份（revision / REVISION 文件 / ready 文件 / 后台状态页）与实际运行的代码不一致；readiness 校验通过、部署报成功、无回滚。运维据此认为新版本已上线，实际仍是旧二进制——后续所有「新功能没生效」的排查都会先被这个假象带偏。
- 建议修法：让产物自带身份（build script 注入 git sha，ready 文件写二进制内嵌值而非 env），打包前把内嵌值与 `revision` 比对；`--no-build` 在目标 release 目录已存在时直接拒绝，而不是静默复用。
- 置信度：已复核（因果链读通；未在真机复现）

---

### [medium] 部署通道不检查「配置里有结构不认识的键」：未知键会让后台三条保存路径全部 400，而部署脚本只提示反向的缺失键

- 位置：`scripts/deploy-local.sh:536-550`；`plugins/model/src/admin/config_api.rs:588-639`（尤其 `:624-636`）；`plugins/model/src/admin/mod.rs:165-170`；`plugins/model/src/config/mod.rs:1070-1095`；`docs/core-abstractions-ledger.md:2363-2372`
- 判据：BUG
- 证据链：
  1) 服务端解包时对配置**只做缺失键提示**：`deploy-local.sh:540-544` 取 example 与继承配置的键集合后做 `comm -23`（example 有而配置没有），`:546-549` 打印提示；从未检查反方向（配置有而结构没有）。且两条 `grep -oE '^[a-z_][a-z0-9_]*[[:space:]]*='` 丢掉段落路径、按**裸键名**比较：用仓库里两份配置实测，example 315 个键 / `bot.conf.toml` 183 个键 → 会报 132 个「缺失」（每次部署都刷、只打印前 12 个）；同时 example 的 `[qq_sing] enabled = false`（`bot.conf.example.toml:856-857`）因为配置里别的段也有 `enabled`（`bot.conf.toml` 中 14 处 `^enabled =`）而被判成「存在」——假阳性与假阴性同时存在。
  2) 未知键的后果在写盘路径上是**硬拒**：`admin/config_api.rs:596-639` 的 `validate_candidate_with_override` 在类型校验通过后调 `config::unknown_keys_in_source`（`:624`），非空即 `ApiError::bad_request`（`:631-635`）→ `admin/mod.rs:166-169` 映射成 `StatusCode::BAD_REQUEST`。注释（`:622-623`）明确说「整文件保存、按字段 patch 与恢复备份都从这里过」，即三条保存路径一起被拒。
  3) 未知键在实际部署里是**预期存在**的：`config/mod.rs:1070-1075` 的 `legacy_executive_sections_are_tolerated` 断言「Existing deployments still carry the now-removed Executive sections」，而 `config/executive.rs:5-16` 的 `ExecutiveConfig` 字段清单里确实没有 `priority/consistency/candidate/reflection`；被删除的还有 `memory.profile_ttl_days`/`summary_ttl_days`（`config/mod.rs:566-575`）。
  4) 这不是假想：`docs/core-abstractions-ledger.md:2368-2372`（2026-09-17 A12 发布记录）写明「新 release 的 `bot.conf.toml` 从上一版继承，因此里面仍留着 `profile_ttl_days`/`summary_ttl_days`。已在服务端备份到 `/var/backups/...` 后删掉这两行，再 `POST /api/config/reload`」——只能登录服务器手工清。`docs/relation-gate-removal-ledger.md:98-107` 也把「服务器 current/bot.conf.toml 删残留键」列为必须与 schema 改动同批的人工步骤。
- 触发条件：任何一次发布，只要服务器上被继承的 `bot.conf.toml` 里还留着旧 schema 的键（executive 四个子表、两个 memory TTL 键，或将来被删/改名的任何键）。
- 后果：启动日志每次刷 `[WARN] 配置键 … 不被识别`（不拒绝启动，`config/mod.rs:407-414`）；管理后台的配置保存（整文件保存 / 按字段 patch / 恢复备份）全部返回 400，直到有人手工改服务器文件；本地部署脚本对这件事一个字都不提示，反而用 132 条假「缺键」把日志淹掉。
- 建议修法：部署脚本在切 symlink 之前用**新二进制的往返判据**检查继承来的配置（例如加 `kovi-bot --check-config <path>` 子命令），有未知键就拒绝切换；同时把缺失键提示改成按 `段落.键` 全路径比较。
- 置信度：已复核（机制=代码+测试+台账三重证据）；「生产此刻是否还留着 executive 段」未验证——按任务要求未连接服务器，需父 agent 或用户用只读方式核对 `current/bot.conf.toml`。

---

### [low] `AGENTS.md` 第 1 条那张表仍是子集：漏掉 ci.yml 里唯一另一条本地可复现的代码步骤 `cargo build --release --locked`

- 位置：`AGENTS.md:19-27`（表）vs `.github/workflows/ci.yml:297-302`
- 判据：BUG
- 证据链：
  1) ci.yml 的 `rust` job 步骤顺序：`:61` fmt、`:64` clippy、`:67-80` 平台依赖、`:86` 门禁名、`:89` 全量测试、`:92` SSRF、`:97` 并发/黑盒、`:102/111/120` 三条 `--ignored` 门禁（只需进程级配置、不需要服务）、`:127-295` 需要 PG/Redis 的门禁、`:297-299` `du -sm target < 16384`、`:301-302` `cargo build --release --locked`。
  2) `AGENTS.md:19-27` 的表逐字覆盖了前 7 步（其中第 3 步脚本片段 `AGENTS.md:35-43` 与 `ci.yml:70-80` 完全一致，第 6/7 行命令与 `ci.yml:92-95`/`:97-98` 一致），但没有任何一行对应 `:301-302`。
  3) `cargo build --release --locked` 是「与代码直接相关、本地可复现、不需要任何服务」的（表头 `AGENTS.md:17` 的自称范围），且是唯一编译 release profile 的地方。
- 触发条件：改动只在 release profile 下现形时（release/dev 的 cfg 差异、优化级别相关行为、release-only 依赖 feature）。
- 后果：本地按表跑完 7 步仍可能漏掉 release 构建才暴露的错误，正是这张表要防的「跑了子集却汇报验证通过」；`AGENTS.md:85-86` 甚至已经知道 `du` 那条检查存在，却没把它（或 release 构建）列进表。
- 建议修法：表里补一行 `cargo build --release --locked`；`du -sm target` 按 `AGENTS.md:85-86` 的口径注明「仅对干净 checkout 有意义，本地不作为判据」。
- 置信度：已复核

---

### [low] `README.md` 的测试清单里有改名前的旧测试名：那条命令跑 0 个用例却退出 0

- 位置：`README.md:559-560` vs `.github/workflows/ci.yml:139-141`
- 判据：BUG
- 证据链：
  1) README 写 `DATABASE_URL="…" cargo test -p model --lib memory::tests::normalized_postgres_storage_round_trips -- --ignored --exact`；CI 用的是 `yunxi::memory_store::tests::normalized_postgres_storage_round_trips`（`ci.yml:139`），测试实际住在 `plugins/model/src/yunxi/memory_store.rs:1511`。
  2) 本机实测（只读）：`cargo test -p model --lib --locked memory::tests::normalized_postgres_storage_round_trips -- --list` → `0 tests, 0 benchmarks`。
  3) `scripts/ci-check-gate-names.sh:8-10` 记着同一次改名（`95fde03` 才把 CI 里的名字跟上），README 没跟上。
- 触发条件：照 README 本地验证「规范化的 PostgreSQL 存储往返」这条迁移/存储用例。
- 后果：命令以退出码 0 结束、打印「0 passed」，使用者得到「这条通过了」的错误结论；真正的覆盖是空的（与 finding 1 同一个失效模式）。
- 建议修法：README 改成带模块前缀的名字，或直接改成「按 `ci.yml` 跑，或用 `./scripts/ci-check-gate-names.sh` 核对名字」。
- 置信度：已复核

---

### [low] `README.md` 的 clippy 命令缺 `--all-features`，审计命令缺 `--ignore RUSTSEC-2024-0436`，与 ci.yml 漂移

- 位置：`README.md:553`、`README.md:555` vs `.github/workflows/ci.yml:64-65`、`:334`；`AGENTS.md:22`
- 判据：BUG
- 证据链：
  1) ci.yml:65 = `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`（AGENTS.md:22 与之一致）；`README.md:553` 少了 `--all-features`。
  2) `plugins/model/Cargo.toml` 有 `features = ["integration-tests"]`，其 gated 代码只在 `--all-features` 下进 clippy；本地照 README 跑会漏掉这部分。
  3) ci.yml:334 = `cargo audit --deny warnings --ignore RUSTSEC-2024-0436`；`README.md:555` 少了 `--ignore`。仓库里没有 `.cargo/audit.toml`（`.cargo/` 只有 `config.toml`，内容只有 incremental 与两个 linker），所以本地照 README 跑会因 candle-core/tokenizers 传递依赖的 paste 告警报红。
- 触发条件：本地按 README 跑 clippy / cargo audit。
- 后果：clippy 方向是「本地绿、CI 红」（`AGENTS.md:8-14` 记录的正是这个病）；audit 方向是「本地红、CI 绿」，会被当成环境噪音。
- 建议修法：README 的清单与 ci.yml 逐条对齐，或删掉清单只留一句「以 `.github/workflows/ci.yml` 为正本」。
- 置信度：已复核（clippy 那条）/ 报告（audit 那条：未检验本机 cargo-audit 版本是否还会读别的审计配置）

---

### [low] `README.md` 同一节内自相矛盾：一处说 Actions 发布已禁用，另一处让运维用它改配置

- 位置：`README.md:183`、`README.md:210-212` vs `README.md:217-219`；`.github/workflows/deploy.yml:66-72`
- 判据：BUG
- 证据链：
  1) deploy.yml 的守卫是无条件 `exit 1`（`:69-72`），且第 45 行的 job `if:` 只允许 `workflow_dispatch` + `refs/heads/main`。
  2) `README.md:210-212` 的引用块写「生产发布不走这里……dispatch 会立刻失败」。
  3) 同一节 `README.md:217-219` 却写 deploy.yml「只保留手动 dispatch 作为兜底（本机不可用、或需要按 GitHub Secrets 重新生成生产配置时）」；`README.md:183` 更直接写「改配置要用 Actions 手动发布一次」。
- 触发条件：运维需要改生产配置时读到 `README.md:183`/`:217-219`。
- 后果：按 README 去 dispatch 只能拿到一次红色失败（不会静默重写白名单，所以不是数据风险），但会浪费一轮并把「预期失败」误判成故障；与 `AGENTS.md:64-67` 的口径也不一致。
- 建议修法：删除 `README.md:183` 与 `:217-219` 的相关表述，统一成「已按仓库策略禁用；改配置走 `deploy-local.sh` + 服务器 `current/` 或 `runtime/bot.conf.override.toml`」。
- 置信度：已复核

---

## 已确认不是问题

1. **`deploy.yml` 的守卫仍在且在当前路径上无法绕过（高危项核查结论）**：`deploy.yml:13-14` 只有 `workflow_dispatch` 一个 trigger（没有 `push`/`pull_request`/`schedule`/`workflow_call`）；`:44` 只有 `deploy` 一个 job；`:69-72` 是 job 的**第一个** step，无条件 `echo ::error:: … ; exit 1`，在 `checkout`（`:73`）与任何 secret 使用之前；全文没有 `continue-on-error`（只有 `:509` 的 step 级 `if: always()`，它在守卫之后、job 已失败时不会执行）。job 级 `if:`（`:45`）要求 `refs/heads/main`，所以 `--ref <别的分支/tag>` 只会让 job 被 skip（不会跑任何发布逻辑）。`ci.yml` 只做 `cargo build`（`:301-302`），`diagnose-production.yml` 只做只读采集（`diagnose-production.yml:44-187`，无写操作）。残留风险（不构成新 finding 的独立修法）：① 有人改文件本身即可去掉守卫（与所有 CI 配置同权）；② GitHub 的 "Re-run" 会用**该 run 原始 commit** 的工作流定义，所以 2026-09-16 22:53（`a38a3e4`）之前的旧 run 若被 re-run，用的是没有守卫的版本——这需要有仓库写权限的人主动操作。
2. **`ci-check-gate-names.sh` 实跑通过**：`./scripts/ci-check-gate-names.sh` → 「CI 门禁测试 50 条，逐条向 cargo 核对… 全部 50 条都存在（由 cargo 的测试列表确认）」，exit 0。脚本用的判据是 `cargo test -- --list`（`ci-check-gate-names.sh:100-102`），并由 `:81` 的命名空间守卫挡住「门禁指向别的 crate」的新情况——范围假设写清楚在 `:22-25`。
3. **`ci-assert-tests-ran.sh` 的两层判据是对的**（`ci-assert-tests-ran.sh:51-57`：既要求 `test result: ok. N passed` 且 N≥1，又要求输出里有 `test <名字> ... ok`），能同时挡住「0 个测试」和「过滤词匹配到了别的测试」。`AGENTS.md:24` 第 4 步 `./scripts/ci-check-gate-names.sh` 与此互补，覆盖了改名这一类问题（除 finding 1 那一处裸门禁）。
4. **仓库里跟踪的两份配置没有未知键（不是活雷）**：`cargo test -p model --lib --locked config::unknown_key_tests::` → `5 passed`，其中 `repository_configs_have_no_unknown_keys`（`config/mod.rs:581-598`）对 `bot.conf.toml` 与 `bot.conf.example.toml` 各跑一遍「反序列化→再序列化」的往返判据（`config/mod.rs:468-490`）。两份配置的键路径与该用例在 CI 里（`ci.yml:89-90`）都会跑。漂移是历史遗留并已在 `df40e2f`（2026-09-16）清掉（该提交同时删了 `[executive.priority]/[executive.candidate]/[executive.reflection]/[executive.consistency]` 与错段落的 `core_owned_enabled`）。**生产（服务器）那份不在本仓，见 finding 3。**
5. **`deny_unknown_fields` 的有无是明确的设计**：配置模块里 0 处 `#[serde(deny_unknown_fields)]`（仅 5 处注释提及），`ModelConfig` 是 `#[serde(default)]`（`config/mod.rs:93-95`）。所以「启动只 WARN、后台保存 400」（`config/mod.rs:378-388` + `admin/config_api.rs:616-636`）是刻意的两段式，不是遗漏；`Option` 型合法键被误判的问题也已被 `config/mod.rs:544-552` 的往返判据 + 回归用例修掉。
6. **`bot.conf.example.toml` 的结构抽查无异常**：37 个 section 是 `bot.conf.toml` 28 个的超集，多出来的 9 个正好是默认关闭的功能段（`[qq_call]/[qq_sing]/[qq_sticker]/[qq_voice]/[world_model]/[world_sensors]/[gag_ledger]/[identity]/[proactive.motive_scoring]`）；没有「example 有而结构不认识」的段（由第 4 条的往返用例覆盖）。
7. **core / cli 的平台与存储依赖边界是干净的**：直接跑 `AGENTS.md:35-43` 那段脚本（与 `ci.yml:70-80` 逐字等价）→ `yunxi-core: OK`、`yunxi-cli: OK`。`crates/yunxi-core/Cargo.toml` 的依赖只有 chrono/candle-core/image/serde/serde_json/sha2/thiserror/tokenizers/toml/tokio/uuid，`apps/yunxi-cli/Cargo.toml` 只有 chrono/serde/serde_json/thiserror/yunxi-core，与简报第 0 节的依赖边界一致。
8. **`Cargo.lock` 里的重复大版本无害，且是 `deny.toml` 的有意选择**：`tokenizers 0.22.2` 来自 `candle-core 0.11.0`（`cargo tree -i tokenizers@0.22.2` → candle-core → yunxi-core），`0.23.2` 是 workspace 直接依赖（`Cargo.toml:30` 声明 0.23.1）；`thiserror 1.0.69` 来自 `dialoguer`（kovi 传递）与 `sysctl`（gemm 传递），`2.0.20` 是 workspace 的。二者都是**语义无冲突的并存**（各自被各自的调用方使用），代价是编译时间和二进制体积，没有正确性影响；`deny.toml` 的 `[bans] multiple-versions = "warn"` 明确不因此失败，且 `ci.yml:297-299` 有 `du -sm target < 16384` 兜住体积。
9. **`deny.toml` 与 CI 的 supply-chain job 一致**：`RUSTSEC-2024-0436`（paste）的 ignore 在 `deny.toml` 的 `[advisories]` 与 `ci.yml:334` 的 `cargo audit --ignore` 两边都有、理由一致；检查项与工具版本（cargo-audit 0.22.2 / cargo-deny 0.20.2 / ripsecrets 0.1.11，`ci.yml:325-327`）和 `README.md:571` 的说法一致；`deny.toml` 的 `[graph] targets` 只留 x86_64-unknown-linux-gnu，与 CI 在 ubuntu 上跑不矛盾（平台依赖边界检查是 ci.yml 里的内联 bash，不依赖 deny.toml）。
10. **`tools/*.py` 没有吞异常 / 裸 except / 拼命令 / 泄密**：全仓 `tools/` 的 Python 里 `eval(`/`exec(`/`os.system`/`shell=True`/`subprocess` **0 命中**（所以不存在字符串拼命令）；`except Exception` 共 10 处，全部带 `# noqa: BLE001` 并在原地给出理由，处理方式都是「回错误码或降级到串行并打日志」（如 `tools/speech-service/service.py:354-357`、`tools/sing-service/service.py:804-806`），没有 `except: pass`；唯一的环境变量读取是 `SING_LOG_LEVEL`（`tools/sing-service/service.py:1036`），没有读密钥，也没有把密钥写进输出（`tools/admin-docs/extract_config_docs.py:240` 只是给文档条目标 `secret = true` 用于后台打码）。
11. **`scripts/*.sh` 的密钥与注入卫生**：没有 `set -x`，没有打印 `.env`/`TOKEN`/`PASSWORD`；host/port/revision 都做了字符白名单校验（`deploy-local.sh:155-169`、`:239-243`、`:412-422`），远端脚本用 argv / 环境变量传参而不是拼进命令串（`deploy-local.sh:374`、`:405`、`:56`）；`tools/` 与 `scripts/` 里读生产凭据的脚本都在**服务器侧**读（如 `scripts/apply-persona-config.sh:64-66` 读 `runtime/.yunxi-admin-token`），本机不落凭据（`scripts/proactive-observation.sh:33` 明说）。`scripts/apply-persona-config.sh` 默认只演练（`:98-101`），`--apply` 才写。`scripts/download-model.sh` 下载后逐个校验 sha256（`:164-183`）。
12. **`deploy-local.sh` 的原子切换 / 回滚 / 配置继承与文档描述相符**：配置继承在切 symlink **之前**从 `$previous` 读（`:510-523`，symlink 切换在 `:570-572`），与 `AGENTS.md:71-72` 的说法一致；切换是 `ln -s` + `mv -Tf`（`:570-572`）；readiness 失败会真的整体回滚（`:588-600`：`current.rollback` → `mv -Tf` → 重启 → exit 1）；`inherited` 配置缺失任何一份都拒绝继续（`:520-523`）；`sudoers` 确实授权了 `NOPASSWD: /usr/bin/systemctl restart kovi-bot.service`（`.github/deploy/kovi-bot.sudoers`），所以 `:576` 的 `sudo -n` 与免密探测（`:387-391`）成立；systemd 单元另有 `ExecStartPre=/usr/bin/rm -f …/runtime/ready`（`.github/deploy/kovi-bot.service`），与脚本 `:573` 的删除互为双保险。
13. **`scripts/clean-target.sh` 与 `AGENTS.md:85-86` 的说法一致**：只有 `cargo clean` + 一句提示（`:7-8`），不做别的破坏性动作。
14. **`scripts/verify-*.sh` / `proactive-observation.sh` 是只读验收脚本**：全部 `set -euo pipefail`，通过 `ssh -o BatchMode=yes` 只跑 `journalctl` / `psql -tAc`（只读查询）/ `curl` 探针（如 `verify-chat-shape.sh:40/93/102`、`proactive-observation.sh:83-91`），没有对生产状态的写操作，本机不接触数据库凭据（`proactive-observation.sh:33-34`）。
15. **`.gitignore` 与 `AGENTS.md:82-84` 的说法一致**：`bot.conf.toml` 故意跟踪（`.gitignore:5-9` 有说明），`server-login`（`:3`）、`bot.conf.override.toml` 及其备份（`:13-14`）、`model_profiles.toml*`（`:15-16`）、`.yunxi-admin-token`（`:17`）、`kovi.conf.toml`/`kovi.plugin.toml`（`:18-19`）都被忽略；`bot.conf.override.toml` 也确实是 `deploy-local.sh` 之外的运行时覆盖（`config/mod.rs:677-685`）。
16. **`rust-toolchain.toml` 与 `AGENTS.md:52` 一致**：channel `1.97.1`、components `clippy, rustfmt`，与 `ci.yml:52-56`、`deploy.yml:78-81` 显式安装的版本相同。

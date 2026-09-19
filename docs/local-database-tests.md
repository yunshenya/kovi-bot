# 本机跑真库用例

> **状态：** 运维 · 2026-09-18 · 本机跑 PostgreSQL / Redis 用例

`cargo test` 默认会把需要 PostgreSQL / Redis 的用例按 `ignored` 跳过。CI 用 service
容器提供它们；**本机要跑，得自己指一个库**。这份文档记的是 2026-09-18 实际跑通的步骤
与踩到的坑。

> **凭据不入库。** 下面全部用环境变量占位；密码请从你自己的记录里取，不要写进任何
> 提交进仓库的文件（`AGENTS.md` §1）。

---

## 1. 起库与建库

```bash
pg_isready -h 127.0.0.1 -p 5432          # Homebrew: /opt/homebrew/opt/postgresql@18/bin
psql -h 127.0.0.1 -U "$USER" -d postgres -c "CREATE DATABASE kovi_bot_test_fresh"
```

**角色名是 macOS 用户名，不是你平时用的中文名。** 实测：用中文名连会报
`FATAL: role "..." does not exist`，而 `-U "$USER"` 直接连得上。

**别用用过很久的旧库。** 本次实测：一个用过的 `kovi_bot_test`（59 张表）里有 9 条到期
提醒残留，而 `claim_due(now, limit=1)` 每轮只领一条——名额被占满，于是
`postgres_claim_is_atomic_across_concurrent_workers` 断言"只该有一个领取者拿到"变成 0。
**建一个新库最省事**，也比清库安全（清库是破坏性操作）。

## 2. 指给它

```bash
export DATABASE_URL='postgresql://<用户名>:<密码>@127.0.0.1:5432/kovi_bot_test_fresh'
```

## 3. 逐条跑（照 CI 的方式）

CI 是**逐条 `--exact`** 跑的，不是整批——两者隔离条件不同。照它来：

```bash
names=$(cargo test -p model --lib --locked -- --ignored --list | grep ": test$" | sed 's/: test$//')
for n in $names; do
  if cargo test -p model --lib --locked "$n" -- --exact --ignored >/tmp/one.log 2>&1
  then echo "ok   $n"; else echo "FAIL $n"; fi
done
```

或者复用仓库现成的断言脚本（它还会断言"点名的测试真的跑了"，名字写错时 `cargo test`
会跑 0 条并以退出码 0 结束）：

```bash
./scripts/ci-assert-tests-ran.sh <测试名> \
  cargo test -p model --lib --locked <测试名> -- --ignored --exact
```

## 4. 第一次跑会有一批失败——那是正常的

**全新库上第一轮会失败十几条，第二轮就正常了。** 原因是**迁移是边跑边建表的**：
先跑的用例建出自己那几张，后跑的才有得用。实测：

| 轮次 | 结果 |
|---|---|
| 全新库第一轮 | 66 / 85 |
| 同一库第二轮（schema 建齐） | **81 / 85** |

所以看到第一轮红一片，**先原样再跑一遍**再下结论。（这也说明这些用例对**库的既有
状态**敏感——与 `AGENTS.md` §1.1 那条"整批跑与逐条跑隔离条件不同"是同一类。）

## 5. 恒不通过的 4 条（按设计就不是自动化用例）

| 用例 | `ignored` 理由（原文） |
|---|---|
| `model::tool_access::tests::live_model_reaches_for_the_recall_tools` | 需要 `BOT_API_TOKEN` 与真实模型端点；**跑一次会真的花钱** |
| `model::utils::tests::live_model_calls_reply_action_tool` | 同上 |
| `redis_store::tests::redis_runtime_store_round_trips` | requires Redis via `REDIS_URL` |
| `yunxi::memory_store::tests::production_recall_diagnostic_is_read_only` | manual production diagnostic（读 `KOVI_DIAG_QUERIES`，是给人手动跑的诊断） |

**这 4 条之外全绿，才算本机真库这一关过了。**

## 6. 已知的坑（都实际踩过）

- **`42P01 relation ... does not exist` 不一定是代码问题**：`bot_state_migration_*`
  曾经不自足（要清旧程序建的 legacy 表，却没人建），已修成自己建夹具并接进 CI。
  再遇到同类报错，先看那条用例是不是也需要一张"历史遗留"的表。
- **别拿"读回来的时间"跟内存里的 `Utc::now()` 比**：Postgres `TIMESTAMPTZ` 只到微秒，
  而 Linux 的 `Utc::now()` 是纳秒。macOS 恰好微秒对齐，所以这类写法**本机永远绿、
  CI 上稳定红**。详见 `AGENTS.md` §1.1。
- **`cargo test -- --ignored` 整批跑 ≠ CI**：CI 逐条 `--exact`，隔离条件不同。

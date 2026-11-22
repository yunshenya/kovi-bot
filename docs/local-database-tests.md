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

## 5. Redis 单独提供服务

旧的 Redis 临时键往返用例已随无消费者的数据接口删除；现在门禁覆盖真实 PING、
readiness/健康状态，以及旧 Tokio 运行时退出后重新建立连接。旧版的人工诊断与真实模型
用例也已移除，不能再把它们列作失败豁免。

本机请使用**本轮独占的临时 Redis**，选择随机空闲端口，以
`redis-server --bind 127.0.0.1 --port "$REDIS_TEST_PORT" --save '' --appendonly no`
关闭持久化。不要指向共享实例；测试结束后停止自己启动的 Redis。

```bash
export REDIS_URL="redis://127.0.0.1:${REDIS_TEST_PORT:?}/0"
./scripts/ci-assert-tests-ran.sh redis_store::tests::redis_health_reconnects_across_tokio_runtimes \
  cargo test -p model --lib --locked \
  redis_store::tests::redis_health_reconnects_across_tokio_runtimes -- --ignored --exact
./scripts/ci-assert-tests-ran.sh redis_health_is_ready_through_the_black_box_api \
  cargo test -p model --features integration-tests --test boundary_integration --locked \
  redis_health_is_ready_through_the_black_box_api -- --ignored --exact
```

两条用例都不创建业务键；缺少或无法连接 `REDIS_URL` 时必须失败，不能算作通过。

## 6. 已知的坑（都实际踩过）

- **`42P01 relation ... does not exist` 不一定是代码问题**：`bot_state_migration_*`
  曾经不自足（要清旧程序建的 legacy 表，却没人建），已修成自己建夹具并接进 CI。
  再遇到同类报错，先看那条用例是不是也需要一张"历史遗留"的表。
- **别拿"读回来的时间"跟内存里的 `Utc::now()` 比**：Postgres `TIMESTAMPTZ` 只到微秒，
  而 Linux 的 `Utc::now()` 是纳秒。macOS 恰好微秒对齐，所以这类写法**本机永远绿、
  CI 上稳定红**。详见 `AGENTS.md` §1.1。
- **`cargo test -- --ignored` 整批跑 ≠ CI**：CI 逐条 `--exact`，隔离条件不同。

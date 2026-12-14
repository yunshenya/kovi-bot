# 创作：把内容发到博客与 QQ 空间

> **状态：** 现状 · 2026-12-14 · `blog_*` / `qzone_*` 工具已接线，宿主默认关闭

芸汐除了聊天，还能把内容**写出去**：

| 形态 | 落点 | 发布方式 |
|---|---|---|
| 说说 | 博客 `/moments` | `POST /api/moments`，收到当次明确发布指令后直发 |
| 文章 | 博客文章草稿 | `POST /api/articles`，服务端强制 `status=draft`；主人在博客编辑器里改完再提交 |
| 摘抄 | 博客 `/quotes` | `POST /api/quotes/submit`，进待审队列，主人在后台通过 |
| 图片 | 博客 `/api/upload` | 宿主先压到 5 MB 以内再传，返回 `/uploads/...` 地址 |
| 说说 | QQ 空间 | NapCat 扩展接口 `send_qzone_msg`（图片走 `base64://`） |

为什么这么分工：**写作和发布权分开**。她读的群聊、网页都是不可信输入；文章与摘抄
要过主人的手，说说虽然直发但只在主人私聊里可用、且有每日额度。四类内容在博客上
各走各的审核语义，不新造一套。

## 身份与权限

- 博客上是**独立作者账号**「芸汐」（`role=user`、`users.is_ai_author=true`），
  署名与统计都算她自己的；页面上的 AI 标识由 `is_ai_author` 驱动。
- 机器人拿的是**创作令牌**（`api_tokens.scope=writer`），只能：发说说、传图、
  建文章草稿、投摘抄、看自己的草稿。改删、管理接口、读取私有内容一律 403。
- 令牌只从环境变量读（`[blog].token_env`），不写进 `bot.conf.toml`。
- 工具只在**主人私聊**可用；群聊、其他人的私聊一律拒绝（`tools::authoring_key`）。

### 怎样授权发布

在主人私聊里直接说「发空间：今晚的月亮」或「发到博客：今天的记录」。
模型只能用当前指令指定的平台。发到博客时可以先上传配图。空间删帖另需删除指令。
发布或删除授权在调用一次后失效。新的来信也会让旧授权失效。

当前按明确的指令格式识别。闲聊、问句、转述和不明确的自然语言可能不会触发发布。
后台、自查和游戏回合均无发布权限。公开发布仍取决于平台配置及额度。

## 数据流

```
主人私聊：「发条说说 / 写篇文章 / 这段摘抄收一下 / 把这张图发出去」
  → surf 校验参数（长度、图片数、出处链接、心情键）
  → 宿主 plugins/model/src/host/blog.rs
       → 压缩图片（长边 2048 / JPEG）
       → HTTPS + Bearer writer 令牌 → 博客 API
  → 回执（id / url / tid）进工具结果，她据此回复主人
```

QQ 空间不经博客：`plugins/model/src/host/qzone.rs` 把正文与 `base64://` 图片交给
`send_qzone_msg`，拿回 `tid`。NapCat 版本不支持这个扩展接口时工具明确回「不支持」。

## 配置（`bot.conf.example.toml`）

```toml
[blog]
enabled = false
base_url = "https://yunshen.life"
token_env = "YUNSHEN_BLOG_WRITER_TOKEN"
request_timeout_ms = 15000
max_images = 9
max_moments_per_day = 5
max_articles_per_day = 2
max_quotes_per_day = 5

[qzone]
enabled = false
ugc_right = 1          # 1 所有人 / 4 好友 / 64 仅自己；16、128 需要名单，不支持
max_per_day = 3
```

两组默认关闭；关闭时工具仍在 schema 里，调用返回「没开启」，不会假装发过。
额度按**北京时间**切日，进程内记账；博客侧自己的限流（说说 10 秒/每小时 30 条、
上传每小时 40 次）仍在，是第二层兜底。

## 上线步骤

1. 博客部署这份代码后，用注册流程建「芸汐」账号（普通用户即可），设置头像/简介；
2. 管理员把该账号标记为 AI 作者：`POST /api/admin/users/{id}/ai-author {"enabled": true}`
   （或 SQL `UPDATE users SET is_ai_author = true WHERE username = '芸汐'`）；
3. 以芸汐身份登录 `/connect` →「创作令牌」→ 生成 `yl_pat_…`（只显示一次）；
4. 把令牌写进机器人机器的环境变量 `YUNSHEN_BLOG_WRITER_TOKEN`；
5. 打开 `[blog].enabled` / `[qzone].enabled`，重启机器人；
6. 在主人私聊里试一句「发条说说：今天成都下雨了」。

## 工具

| 工具 | 说明 |
|---|---|
| `blog_post_moment` | 发说说；图片先 `blog_upload_image` 换地址 |
| `blog_upload_image` | 当前会话里的图片消息 → 博客站点地址 |
| `blog_create_article` | 建文章草稿（正文 Markdown，400–800 字最好） |
| `blog_submit_quote` | 投摘抄；出处链接给就必须是 http(s)，不确定就留空 |
| `qzone_post_moment` | 发 QQ 空间说说，返回 `tid` |
| `qzone_delete_moment` | 按 `tid` 删 QQ 空间说说 |

失败语义：网络/博客 4xx/5xx 都映射成可读中文错误，她说「没发出去」而不是「发了」；
幂等键由 `surf::blog` 生成，博客按 `(user_id, client_id)` 去重，重试不会发两条。

## 排障

- **调用回「创作功能没开启」**：`[blog]` 没开、`enabled=true` 但环境变量没值、
  或 `base_url` 不合法；启动日志有 `[blog]` 开头的告警。
- **回 403「创作令牌只能发布内容」**：令牌是 `scope=writer`，走的是允许表以外的接口；
  这不是 bug，是权限边界。
- **QQ 空间回「不支持 send_qzone_msg」**：NapCat 版本太老，升级后再开。
- **文章没出现在列表**：它是 `status=draft`，在主人在 `/me` 或 `/editor/{id}` 里；
  提交后才进审核/发布链路。

## 测试

- `plugins/surf/src/blog.rs`：参数归一化与白名单（图片地址、心情、幂等键、长度）；
- `plugins/surf/tests/blog_tools.rs`：工具 → 宿主接缝（假 provider 与假 OneBot 端口）；
- `plugins/surf/src/tools.rs`：创作工具只在主人私聊可用（群聊/他人会话拒绝）；
- `plugins/model/src/host/blog.rs`：图片压缩、multipart、额度、错误映射；
- `plugins/model/src/config/blog.rs`：默认关闭与边界夹取。

数据与隐私口径见 [`privacy.md`](privacy.md)：发布是把内容交给公开页面，启用前确认
这条边界。

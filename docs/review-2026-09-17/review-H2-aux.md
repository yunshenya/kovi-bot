# 代码评审报告 — host 分片 H2（`reply.rs` / `sing_reply.rs` / `vision.rs`）

- 基线：`git HEAD = 664bcdb`，工作树干净；三个文件与评审基线 `476f9c8` **字节一致**（`git diff --stat 476f9c8..HEAD -- <三文件>` 为空），下列行号均为当前 HEAD 行号。
- 方法：三个文件逐行读（reply.rs 分 4 段 1-400/400-819/819-1238/1239-1560，sing_reply.rs 与 vision.rs 全文），再沿调用点核对到 `utils.rs` / `message_actions.rs` / `image_security.rs` / `voice_reply.rs` / `speech.rs` / `qq_sing.rs` / `tools/sing-service/service.py`。
- 结论：**2 条发现**（1 条重报仍存在 + 1 条新低危）；`reply.rs` 未发现真缺陷（详见末节"已确认不是问题"）。

---

## 发现

### [medium] 歌声合成服务的响应体没有大小上限：模板清单、错误体、成功体三处都全量读入内存，成功体还整份落盘 — 重报（仍存在，已验证）
- 位置：`plugins/model/src/sing_reply.rs:84`、`:143`、`:151-157`（外溢到 `plugins/model/src/voice_reply.rs:119`）
- 判据：BUG
- 证据链：
  1) `sing_reply.rs:84`：`let payload: TemplatesResponse = response.json().await?;` —— `reqwest::Response::json()` 内部先 `Response::bytes()` 全量读入再反序列化，既无 `Content-Length` 预检也无逐块累计上限；`TemplatesResponse`（`:34-37`）对 `templates` 数组的条数、每个字段长度也没有任何上限。
  2) `sing_reply.rs:143`：`let detail = response.text().await.unwrap_or_default();` —— 非 2xx 时把错误体全量读进内存，而它只用于 `:144-148` 的日志。
  3) `sing_reply.rs:151-157`：`response.bytes().await` 把成功体全量读入；`:158-161` 只判"是否为空"，不判大小；`:163` 把整段直接交给 `stage_audio_bytes`，后者在 `voice_reply.rs:119` `std::fs::write(&path, bytes)` 整份写盘，`voice_reply.rs:123` 的"只保留最近 N 个"清理发生在写盘**之后**——单次响应同时决定内存峰值与磁盘峰值。
  4) 超时兜不住字节数：`config/qq_sing.rs:57-61` 只把 `timeout_secs` 限在 `1..=180`（默认 45，`:79`），而 `reqwest` 的 `ClientBuilder::timeout` 是"从连接开始到响应体读完"的总时限——回环服务在 45 秒内可以吐出数十 GB。
  5) 同仓库两处正面样板都做了这件事，恰好反证这条路漏了：`speech.rs:142-152` 明确写"侧车是回环上的另一个进程，它的输出不能当作可信输入"并夹住 `x-sample-rate`；`vision.rs:522-542` 对视觉响应先查 `content_length`（`:523-528`）再逐块累计（`:530-540`）并有 `MAX_VISION_RESPONSE_BYTES`（`vision.rs:23`）双判。
- 触发条件：`qq_sing.enabled=true && qq_voice.enabled=true`，且任何群成员用自然语言让她唱歌（模型给出旋律标记 → `yunxi/core_model.rs:1704`/`:7878` 设 `plan.sing` → 投递期 `yunxi/delivery.rs:1679` 调 `sing_reply::build_sing_message`）。此后只要 `base_url`（回环，默认 `http://127.0.0.1:6121`，`config/qq_sing.rs:78`）返回超大响应/超大错误页，或本机另有进程占用该端口，即命中。
- 后果：`response.json()/text()/bytes()` 一次性分配任意大小 → 分配失败即 abort、或触发 OOM killer 杀掉整个 bot 进程（该进程同时承载所有会话与所有群）；同时 `stage_audio_bytes` 无上限写盘，可占满暂存目录所在分区。影响范围是整进程，不是单轮回复。
- 建议修法：三处响应读取统一改成与 `vision.rs:522-542` 同构的"先 `content_length` 预判、再逐块累计封顶"读取（模板清单另加条数与字段长度上限），超限走既有的 `None`/`Err` 回退语义。
- 置信度：已复核（我读通了因果链）

### [low] `validate_vision_endpoint` 认不出 IPv6 回环写法 `[::1]`，把合法的本机 HTTP 端点判成"必须用 HTTPS"
- 位置：`plugins/model/src/vision.rs:608`（判据主体 `:618-623`）
- 判据：BUG（fail-closed 的误拒，且与自身文案和兄弟实现不一致）
- 证据链：
  1) `vision.rs:601-602` 先 `Url::parse`；`:606-611` 只有 `"http" if is_loopback_host(url.host_str().unwrap_or_default())` 这一支放行 HTTP。
  2) `url::Url::host_str()` 对 IPv6 **带方括号**返回，这是本项目锁定的 `url 2.5.8` 自己用单测钉死的行为：`~/.cargo/registry/src/index.crates.io-*/url-2.5.8/tests/unit.rs:387`（`Url::parse("http://[0::2]").host_str() == Some("[::2]")`）与 `:785`（`set_ip_host("::1")` → `Some("[::1]")`）。
  3) `vision.rs:618-623` 的 `is_loopback_host` 只做 `host.eq_ignore_ascii_case("localhost")` 或 `host.parse::<IpAddr>()`；`"[::1]".parse::<IpAddr>()` 必然失败 → `http://[::1]:8080/v1` 落进 `:609-611` 的拒绝分支，报"非本机视觉模型端点必须使用 HTTPS"，而 `:612-614` 的文案说的是"**本机回环地址**可使用 HTTP"。
  4) 同仓库其它两处判据是正确的、不受影响：`config/qq_sing.rs:92-99` 显式剥掉 `[...]`，`image_security.rs:184`/`:227-230` 走 `url.host()` 的 `Host::Ipv6` 分支而非 `host_str()`。
  5) 方向是 fail-closed（误拒而非误放），所以不是安全洞，只是"合法配置用不了 + 报错归因错误 + 与兄弟实现漂移"。
- 触发条件：运维把 `VISION_API_URL` 设成 `http://[::1]:<port>/...`（本机回环视觉端点）。
- 后果：该端点永远不可用，只能改用 `127.0.0.1`/`localhost`；失败信息把原因错误地归到"必须 HTTPS"，排查会走偏。
- 建议修法：判据改用 `url.host()` 的 `Host::Ipv6(addr)`（或先去掉 `[]` 再 `parse::<IpAddr>()`），与 `image_security.rs` 保持同一实现。
- 置信度：已复核（`url 2.5.8` 行为有该 crate 自带单测为证，代码路径逐行读过）

---

## 已确认不是问题

以下都是我在读这三份文件时怀疑过、并沿链路核对后判定**不是缺陷**的点（含"已记录在案、不重报"的条目）：

1. **动作候选里的不可信文本（昵称/正文）进提示词**：`reply.rs:533-609` 用 `json!` 组装，`"`/`\`/控制字符被 `serde_json` 转义（换行只能以字面 `\n` 出现，无法伪造行/角色）；整体作为 `Roles::Data` 挂载（`reply.rs:617-628`），`utils.rs:3599-3603` 映射为 `user` 角色而非 system。动作只能来自工具参数，复读 `[[REPLY_ACTION]]` 由 `reply.rs:746-756` 截断且不再被解析（`reply.rs:762-784`）。`reply.rs:1363-1390` 的测试正是钉这条。
2. **`raw_arguments` 为空即可跳过复核（`reply.rs:323-329`）**：判定不可达——两条构造路径都只在 `raw` 非空时才填 `arguments`（`utils.rs:3179-3199`、`utils.rs:3358-3378`），`arguments` 非空必然意味着 `raw` 非空；截断/猜补场景 raw 非空且解析失败 → 走 `Invalid`（`reply.rs:1204-1215` 测试覆盖）。
3. **`at_user_ids` 没有宿主侧条数上限（`reply.rs:899-915`，对比 `messages` 在 `:872` 有）**：无害——输入被 `MAX_NATIVE_TOOL_ARGUMENTS_BYTES = 64 KiB`（`utils.rs:3160-3178`）或模型响应体上限夹住，`sanitize_reply_action_for_sender` 输出侧封顶 `MAX_AT_USERS=8`（`reply.rs:676-678`），未解析的 ref 只是 `continue`（`:670-672`），最坏是常数级线性扫描。
4. **`sanitize_reply_action_for_sender` 同时持两把锁（`reply.rs:635-636`）**：全仓只有这一处同时持 `REPLY_TARGETS` 与 `REPLY_MENTION_TARGETS`，其余函数（`:487-496`、`:687-736`）都是逐条语句取放，不存在反向锁序 → 无死锁。
5. **模板名兜底用的是模型原串（`sing_reply.rs:106-116`，与 Core 侧 `core_model.rs:7865-7878` 同构）**：无害——服务端 `tools/sing-service/service.py:892-898` 是 `self._data.get(template_id)` 的内存字典查表，不拼路径、不做文件访问，未知 id 只抛 `SingRequestError`（→ 宿主按 `sing_reply.rs:142-150` 回退成念歌词）。`sing_reply.rs:9-11` 的"校验模板名"文案偏乐观，但不是可利用缺陷。
6. **`vision.rs:24-30` 的 `LazyLock` 内 `.expect("视觉模型 HTTP 客户端应可创建")`**：只在 TLS 后端初始化失败这种环境性条件下触发，无任何外部输入路径可达（`Client::builder().redirect(none).no_proxy().build()` 不依赖 URL/消息内容）；同类的生产 `expect` 评审台账已在 §12.2 记为 low（`utils.rs:146`），不重复上报。
7. **视觉响应读取是有界的**：`vision.rs:516` → `:522-542` 双判（`content_length` + 逐块累计），`MAX_VISION_RESPONSE_BYTES = 2 MiB`（`:23`），`extract_response_content`（`:544-585`）全部用 `and_then`/`filter_map`，无 `unwrap`/索引 panic，解析失败返回 `Err`（`:517-519`）。
8. **视觉端点校验没有 userinfo 绕过**：`vision.rs:603-605` 显式拒绝带用户名/密码的 URL，因此台账 §3 记录的"配置侧回环校验可被 `http://127.0.0.1:80@evil.example/` 绕过"（`config/qq_sing.rs:86-101` 等三份拷贝）**不适用于**这条路——本文件只剩上面那条 `[::1]` 误拒。
9. **图片下载/SSRF 一条线仍然完整**：`image_security.rs` 的 scheme/端口/userinfo 白名单（`:157-187`）、DNS 解析后逐 IP 公网校验 + `resolve_to_addrs` 钉住（`:189-237`）、`redirect(none)`（`:194`）、`no_proxy`（`:195`）、连接与总超时（`:196-197`、`:22-23`）、`content_length` + 逐块字节上限（`:95-118`）、内容签名嗅探与 GIF 转码（`:123-141`、`:507-528`）；`vision.rs:324-371` 调它时带 `remaining` 预算、`:357-363` 在预算耗尽时报错，`resolve_image_urls` 只接受 `is_supported_url` 通过的值（`:331-356`）。`image_segments_are_resolvable`（`vision.rs:272-286`）对无法解析的图片段返回 false，是 fail-closed 的取舍而非漏洞。
10. **`strip_vision_command` 不会误删普通正文**：两个调用点都先判 `is_vision_command`（`model/private.rs:490-494`、`model/group.rs:870-874`），`vision.rs:373-396` 的差异只在"已被判定为命令之后剥前缀"。
11. **reply.rs 三张表有界**：`MAX_REPLY_TARGETS=24`/scope、`MAX_MENTION_TARGETS=16`/scope、`MAX_REPLY_TARGET_SCOPES=512`、`REPLY_TARGET_TTL=10min`（`reply.rs:20-29`），`prune_*`（`:687-736`）同时做 TTL 回收与 scope 数封顶，台账 §6 也已核实有界。
12. **真实 QQ 号不进模型上下文**：候选只给 `at_user_ref`，`sanitize_reply_action_for_sender` 做 ref→真实 id 的单向映射（`reply.rs:640-685`），`reply.rs:1410-1444`/`:1480-1516` 的测试断言上下文里不含真实 id、也不含 `"user_id"` 字段。
13. **窗口过期导致引用/@ 被静默丢弃（`reply.rs:640-679` 按当前候选复核，生成期间若候选被 `prune` 或超过 24 条淘汰）**：判定为有意的 fail-closed 白名单语义（宁可丢掉引用，也不能把未经本轮候选择优的目标发出去），代价是极窄时序下少一个引用，不构成本次要报的缺陷。
14. **已记录在案、本次不重报**：`vision_router.rs:333-334`/`:376-377` 先建后 chmod 与临时目录残留、`vision_router.rs:194-216`/`:309` `provider="disabled"` fail-open、`admin/model_api.rs` SSRF、`image_security.rs` 防线（台账 §12.1）；图片描述文本不参与信任档位（台账 H7）；`memory_query.rs:1319-1324` 混合工具轮里 `Invalid` 的 `reply_action` 无日志（台账 §12.2 已记）。

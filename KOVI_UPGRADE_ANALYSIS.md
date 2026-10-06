# Kovi 0.12.7 → 0.13.5 升级阻断分析

## 执行概要

Kovi 0.13.5 引入了**架构级破坏性变更**，从具体事件类型迁移到了泛型事件系统。升级需要重写整个 Kovi 集成层（约 5000+ 行代码），而非简单的 API 适配。

**建议**：暂停升级，等待 Kovi 提供官方迁移指南或保持 0.12.7 直到必须升级。

---

## 核心阻断问题

### 1. 事件系统完全重构（致命）

**0.12.7 架构**：
```rust
use kovi::event::{GroupMsgEvent, PrivateMsgEvent, NoticeEvent};

PluginBuilder::on_group_msg(|event: GroupMsgEvent| async move {
    // 处理群消息
});
```

**0.13.5 架构**：
- 移除了所有预定义事件类型（`GroupMsgEvent`, `PrivateMsgEvent`, `NoticeEvent` 等）
- 引入泛型 `Event` trait，要求用户自己实现所有事件类型
- 注册方式改为 `PluginBuilder::on<T: Event>(handler)`

```rust
// 需要用户自己定义：
pub struct GroupMsgEvent {
    // 字段需要根据 OneBot 11 协议重新定义
}

impl Event for GroupMsgEvent {
    fn de(event: &InternalEvent, bot_info: &BotInformation, sender: &Sender<ApiAndOptOneshot>) -> Option<Self> {
        // 需要手动实现 OneBot 11 消息解析逻辑
    }
}

PluginBuilder::on::<GroupMsgEvent>(|event| async move {
    // 处理
});
```

**影响**：需要重新实现所有 OneBot 11 事件类型（群消息、私聊、通知、元事件等），约 1500+ 行代码。

---

### 2. 消息构建 API 重构（致命）

**0.12.7 API**：
```rust
use kovi::bot::message::{Message, Segment};

let mut msg = Message::new();
msg.push_text("Hello");
msg.push_at(user_id);
msg.push_reply(message_id);
```

**0.13.5 API**：
- `message` 模块从 `kovi::bot::message` 移至 `kovi::{Message, Segment}`
- 移除了 `push_text()`, `push_at()`, `push_reply()` 等辅助方法
- 需要手动构造 `Segment` 并添加到 `Message`

```rust
use kovi::{Message, Segment};

// 需要查阅 OneBot 11 CQ 码规范，手动构造每个 Segment
let msg = Message::from(vec![
    Segment { kind: "text", data: /* ... */ },
    Segment { kind: "at", data: /* ... */ },
]);
```

**影响**：需要重写所有消息构建代码，涉及 50+ 个文件，约 2000+ 处调用。

---

### 3. ID 类型系统重构（高风险）

**0.12.7**：所有 ID 都是 `i64`
```rust
let group_id: i64 = event.group_id;
let user_id: i64 = event.user_id;
```

**0.13.5**：引入了新的 `ID` 类型（不可与 `i64` 直接比较）
```rust
error[E0277]: can't compare `ID` with `i64`
error[E0277]: a value of type `Vec<ID>` cannot be built from an iterator over elements of type `i64`
error[E0277]: a value of type `BTreeSet<i64>` cannot be built from an iterator over elements of type `ID`
```

**影响**：需要在整个代码库中处理 `ID ↔ i64` 转换，涉及数据库层、缓存层、业务逻辑层。

---

### 4. RuntimeBot API 方法缺失（阻塞）

**0.12.7 可用方法**：
- `bot.get_login_info()`
- `bot.get_version_info()`
- `bot.get_status()`
- `bot.get_group_list()`
- `bot.get_group_info()`
- `bot.get_group_member_list()`
- `bot.get_friend_list()`
- `bot.get_msg()`
- `bot.get_image()`
- `bot.delete_msg()`

**0.13.5 状态**：
```rust
error[E0599]: no method named `get_login_info` found for struct `Arc<RuntimeBot>`
error[E0599]: no method named `get_group_list` found for reference `&RuntimeBot`
```

所有这些方法在 0.13.5 的 `RuntimeBot` 上均不存在。可能需要：
- 直接构造 OneBot API 请求并发送
- 或等待 Kovi 官方补充这些辅助方法

---

### 5. toml_edit 依赖变更（可解决）

**问题**：
```rust
error[E0433]: cannot find `de` in `toml_edit`
error[E0433]: cannot find `ser` in `toml_edit`
```

**原因**：`toml_edit` 的 `de`/`ser` 模块需要 `serde` feature

**解决方案**：在 `Cargo.toml` 中添加：
```toml
toml_edit = { version = "0.22", features = ["serde"] }
```

---

### 6. Segment 字段重命名（可解决）

**0.12.7**：`segment.type_`  
**0.13.5**：`segment.kind`

**影响**：10 处代码需修改，但相对简单。

---

### 7. ApiReturn 字段变更（可解决）

**0.12.7**：`api_return.echo`  
**0.13.5**：字段可能重命名或移除

**影响**：2 处代码，需要查阅新的 `ApiReturn` 结构。

---

## 升级所需工作量估算

| 任务 | 预估代码量 | 风险等级 | 说明 |
|------|-----------|---------|------|
| 重新实现 OneBot 11 事件类型 | ~1500 LOC | 致命 | 需深入理解 OneBot 协议 |
| 重写消息构建代码 | ~2000 LOC | 致命 | 涉及 50+ 文件 |
| ID 类型迁移 | ~800 LOC | 高 | 跨数据库/缓存/业务层 |
| RuntimeBot API 替代方案 | ~500 LOC | 高 | 可能需要直接操作 OneBot API |
| toml_edit 修复 | ~5 LOC | 低 | 添加 feature |
| Segment.type_ → kind | ~10 LOC | 低 | 简单替换 |
| **总计** | **~4815 LOC** | **致命** | 相当于重写 Kovi 集成层 |

---

## 测试覆盖缺口

当前 837 个测试主要覆盖 `yunxi-core` 认知逻辑，**不覆盖 Kovi 集成层**。升级后需要：
1. 手动测试所有消息类型（文本、图片、语音、视频、@、引用、表情等）
2. 手动测试所有群聊/私聊场景
3. 手动测试所有 Bot API 调用
4. 手动测试通知事件（撤回、禁言、加群等）

---

## 推荐方案

### 方案 A：暂停升级（推荐）
- 保持 Kovi 0.12.7，等待官方迁移指南
- Kovi 0.12.7 是稳定版本，无已知安全漏洞
- 等待 Kovi 社区提供 0.13 最佳实践

### 方案 B：创建 Kovi 兼容层（备选）
- 在本项目中实现一个兼容层，封装 0.13.5 的泛型事件系统
- 向上提供与 0.12.7 类似的 API（`GroupMsgEvent`, `push_text()` 等）
- 优点：内部迁移可控，可逐步适配
- 缺点：维护成本高，相当于维护一个 mini-框架

### 方案 C：强行升级（不推荐）
- 投入 2-3 周重写 Kovi 集成层
- 风险：可能引入大量回归 bug
- 需要全面的手动测试

---

## 附录：Kovi 0.13.5 关键变更

### Event trait 定义（0.13.5）
```rust
pub trait Event: Any + Send + Sync {
    fn de(
        event: &InternalEvent,
        bot_info: &BotInformation,
        api_tx: &tokio::sync::mpsc::Sender<ApiAndOptOneshot>,
    ) -> Option<Self>
    where
        Self: Sized;
}
```

### InternalEvent 枚举（0.13.5）
```rust
pub enum InternalEvent {
    /// 来自OneBot的事件
    DriverEvent(Value),
    /// 来自Kovi发送给服务端并包含了返回结果
    DriverApiEvent(ApiAndRuturn),
}
```

### 插件注册（0.13.5）
```rust
impl PluginBuilder {
    pub fn on<T: Event, Fut>(handler: impl Fn(Arc<T>) -> Fut + Send + Sync + 'static)
    where
        Fut: Future + Send,
        Fut::Output: Send,
    {
        // ...
    }
}
```

---

## 结论

Kovi 0.13.5 的架构变更属于**框架级重构**，而非常规的 API 演进。在官方提供完整迁移指南前，强行升级将导致：
1. 大量回归风险
2. 维护成本激增
3. OneBot 11 协议实现可能不完整

**建议保持 0.12.7，专注于业务价值更高的优化（如统一日志、性能优化）。**

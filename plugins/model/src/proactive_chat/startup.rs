use crate::proactive_chat::ProactiveChatManager;
use crate::yunxi::bridge::CoreBridge;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// 启动状态标记
static IS_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) async fn get_or_create_proactive_manager_with_bridge(
    bridge: Option<Arc<CoreBridge>>,
) -> Option<Arc<ProactiveChatManager>> {
    // 原子抢占启动权，避免群聊和私聊事件并发时创建两个循环。
    if IS_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }

    // 创建新的管理器。主动链路整体改读 Core（作用域、关系、最近记忆、主动状态），
    // 所以这里要的是 `PeerContext`——它自己会在 Core store 没就绪时返回 None。
    let Some(context) = crate::yunxi::peer_context::PeerContext::from_runtime() else {
        kovi::log::warn!(
            "Yunxi proactive manager 未创建：Core 身份/记忆存储尚未就绪（主动消息保持关闭）"
        );
        // 没建成就把启动权还回去，下一次事件还能再试；真正防双循环的是
        // `calm::LoopGuard`（循环内的进程级占位）。
        IS_STARTED.store(false, Ordering::Release);
        return None;
    };
    let manager = Arc::new(ProactiveChatManager::new_with_bridge(
        Arc::new(context),
        bridge,
    ));

    // 启动主动聊天循环
    let manager_clone = Arc::clone(&manager);
    kovi::tokio::spawn(async move {
        manager_clone.start_proactive_chat_loop().await;
    });
    let autonomous_manager_clone = Arc::clone(&manager);
    kovi::tokio::spawn(async move {
        autonomous_manager_clone
            .start_autonomous_conversation_loop()
            .await;
    });

    Some(manager)
}

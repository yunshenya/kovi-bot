//! Host-side prospective-memory scheduler.
//!
//! This task only claims due Core records and submits a platform-neutral
//! `ProspectiveMemoryDue` event. It deliberately has no bot, model, or QQ
//! action capability.

use chrono::{DateTime, Duration, Utc};
use std::sync::Arc;
use yunxi_core::{
    Admission, EventPriority, EventScope, OpenLoop, OpenLoopOwner, OpenLoopStore, RuntimeHandle,
    WorldEvent, WorldEventKind,
};

pub(crate) const OPEN_LOOP_CLAIM_BATCH: usize = 32;
/// 轮询间隔 = 租约/30，夹在 1..=30 秒。
///
/// **不再写死 30 秒**：租约是 store 声明的（`OpenLoopStore::claim_lease`），调度器必须跟着它走
/// ——一个租约只有几十秒的 store，配一个固定 30 秒的轮询，会让认领在两次轮询之间失效。
/// 默认租约 15 分钟时，这个式子正好给出 30 秒，与原来的行为一致。
fn poll_interval(store: &dyn OpenLoopStore) -> std::time::Duration {
    // 租约是 chrono 的时长；轮询间隔要 std 的（tokio 用后者）。
    let seconds = store.claim_lease().as_secs().max(1) / 30;
    std::time::Duration::from_secs(seconds.clamp(1, 30))
}
const OPEN_LOOP_RETRY_DELAY_SECS: i64 = 60;

pub(crate) fn start(store: Arc<dyn OpenLoopStore>, runtime: RuntimeHandle) {
    kovi::tokio::spawn(run(store, runtime));
}

async fn run(store: Arc<dyn OpenLoopStore>, runtime: RuntimeHandle) {
    loop {
        let now = Utc::now();
        if let Err(error) = store
            .recover_stale_triggered(now, OPEN_LOOP_CLAIM_BATCH)
            .await
        {
            kovi::log::warn!("Yunxi open-loop stale-claim recovery failed: {error}");
        }

        match store.claim_due(now, OPEN_LOOP_CLAIM_BATCH).await {
            Ok(items) => {
                let mut runtime_closed = false;
                for item in items {
                    if runtime_closed {
                        if let Err(error) = store
                            .defer(
                                item.id(),
                                Some(now + Duration::seconds(OPEN_LOOP_RETRY_DELAY_SECS)),
                                Utc::now(),
                            )
                            .await
                        {
                            kovi::log::warn!(
                                "Yunxi open-loop retry defer failed for {}: {error}",
                                item.id()
                            );
                        }
                        continue;
                    }
                    match submit_due(&runtime, &item, now).await {
                        Ok(()) => {}
                        Err(error) => {
                            // 全局 owner 没有可投递的宿主路由，这是设计内的正常情况：
                            // 下面会把 due_at 清掉让它回到普通开环，不该每轮刷 WARN。
                            if matches!(error, DueSubmitError::UnsupportedOwner) {
                                kovi::log::debug!(
                                    "Yunxi open-loop due event skipped: owner has no host route"
                                );
                            } else {
                                kovi::log::warn!(
                                    "Yunxi open-loop due event could not be submitted: {error:?}"
                                );
                            }
                            let retry_at = retry_due_at(error, now);
                            if let Err(defer_error) =
                                store.defer(item.id(), retry_at, Utc::now()).await
                            {
                                kovi::log::warn!(
                                    "Yunxi open-loop retry defer failed for {}: {defer_error}",
                                    item.id()
                                );
                            }
                            if matches!(error, DueSubmitError::RuntimeClosed) {
                                runtime_closed = true;
                            }
                        }
                    }
                }
                if runtime_closed {
                    return;
                }
            }
            Err(error) => {
                kovi::log::warn!("Yunxi open-loop due claim failed: {error}");
            }
        }

        kovi::tokio::time::sleep(poll_interval(store.as_ref())).await;
    }
}

fn retry_due_at(error: DueSubmitError, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match error {
        // A global owner has no safe host delivery route. Clearing due_at
        // returns it to an ordinary open loop instead of re-claiming it.
        DueSubmitError::UnsupportedOwner => None,
        DueSubmitError::RuntimeClosed | DueSubmitError::Dropped => {
            Some(now + Duration::seconds(OPEN_LOOP_RETRY_DELAY_SECS))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DueSubmitError {
    RuntimeClosed,
    Dropped,
    UnsupportedOwner,
}

async fn submit_due(
    runtime: &RuntimeHandle,
    item: &OpenLoop,
    now: DateTime<Utc>,
) -> Result<(), DueSubmitError> {
    let Some(scope) = event_scope(item.owner()) else {
        return Err(DueSubmitError::UnsupportedOwner);
    };
    let event = WorldEvent::new(
        now,
        scope,
        EventPriority::High,
        WorldEventKind::ProspectiveMemoryDue(yunxi_core::ProspectiveMemoryEvent {
            open_loop_id: item.id(),
        }),
    );
    match runtime.submit(event).await {
        Ok(Admission::Accepted) => Ok(()),
        Ok(Admission::DroppedAtCapacity) => Err(DueSubmitError::Dropped),
        Err(yunxi_core::SubmitError::RuntimeClosed(_)) => Err(DueSubmitError::RuntimeClosed),
        Err(yunxi_core::SubmitError::InvalidEvent { .. }) => Err(DueSubmitError::Dropped),
    }
}

#[must_use]
pub(crate) const fn event_scope(owner: OpenLoopOwner) -> Option<EventScope> {
    match owner {
        OpenLoopOwner::Person(person_id) => Some(EventScope::Person { person_id }),
        OpenLoopOwner::Conversation(conversation_id) => {
            Some(EventScope::Conversation { conversation_id })
        }
        OpenLoopOwner::Global => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{DueSubmitError, event_scope, retry_due_at, submit_due};
    use chrono::{Duration, Utc};
    use yunxi_core::{
        ConversationId, EventPriority, EventScope, OpenLoop, OpenLoopKind, OpenLoopOwner, PersonId,
        ProcessingOutcome, RuntimeConfig,
    };

    #[test]
    fn due_scope_follows_core_owner_without_platform_ids() {
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        assert_eq!(
            event_scope(OpenLoopOwner::Person(person_id)),
            Some(EventScope::Person { person_id })
        );
        assert_eq!(
            event_scope(OpenLoopOwner::Conversation(conversation_id)),
            Some(EventScope::Conversation { conversation_id })
        );
        assert_eq!(event_scope(OpenLoopOwner::Global), None);
    }

    #[test]
    fn due_submission_only_enters_the_core_runtime() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let draft = yunxi_core::OpenLoopDraft::new(
                OpenLoopOwner::Person(PersonId::new()),
                OpenLoopKind::AwaitingOutcome,
                "interview",
            )
            .expect("valid draft")
            .with_due_at(Some(Utc::now()));
            let item = OpenLoop::from_draft(yunxi_core::OpenLoopId::new(), &draft, Utc::now())
                .expect("valid open loop");
            let (handle, mut cognitive_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
            assert!(submit_due(&handle, &item, Utc::now()).await.is_ok());
            let Some(ProcessingOutcome::Observed(observation)) =
                cognitive_runtime.process_next().await
            else {
                panic!("due event should be observed by Core");
            };
            assert_eq!(observation.priority, EventPriority::High);
            assert_eq!(
                observation.event_type,
                yunxi_core::EventType::ProspectiveMemoryDue
            );
        });
    }

    #[test]
    fn global_due_item_is_not_submitted_without_a_delivery_scope() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let draft = yunxi_core::OpenLoopDraft::new(
                OpenLoopOwner::Global,
                OpenLoopKind::AwaitingOutcome,
                "host-independent work",
            )
            .expect("valid draft")
            .with_due_at(Some(Utc::now()));
            let item = OpenLoop::from_draft(yunxi_core::OpenLoopId::new(), &draft, Utc::now())
                .expect("valid open loop");
            let (handle, _cognitive_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");

            assert_eq!(
                submit_due(&handle, &item, Utc::now()).await,
                Err(DueSubmitError::UnsupportedOwner)
            );
        });
    }

    #[test]
    fn unsupported_global_owner_is_reopened_without_a_due_time() {
        let now = Utc::now();
        assert_eq!(retry_due_at(DueSubmitError::UnsupportedOwner, now), None);
        assert_eq!(
            retry_due_at(DueSubmitError::Dropped, now),
            Some(now + Duration::seconds(60))
        );
    }
}

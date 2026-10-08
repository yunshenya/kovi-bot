//! Background image captioning for group/direct context.
//!
//! Captions reuse the existing chat gateway (DeepSeek by default) with the
//! same API key. The main reply profile stays `supports_vision=false`: pictures
//! never ride the speak path as native vision, only as `[图片：…]` text once a
//! background job finishes.
//!
//! Observe schedules work. The reply path only reads the cache.

use crate::config;
use crate::vision::{
    CaptionGateway, ImageAttachment, VisionImage, caption_image_via_gateway, caption_prompt,
};
use anyhow::Result;
use kovi::RuntimeBot;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use yunxi_core::ConversationId;

const MAX_OUTPUT_TOKENS: u32 = 96;
const MAX_DATA_URL_BYTES: usize = 4 * 1024 * 1024;

static BOT: OnceLock<Arc<RuntimeBot>> = OnceLock::new();
static WORKER_RUNNING: AtomicBool = AtomicBool::new(false);
static QUEUE: Mutex<VecDeque<CaptionJob>> = Mutex::new(VecDeque::new());
static QUEUED_KEYS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static DAILY: Mutex<Option<(chrono::NaiveDate, u32)>> = Mutex::new(None);
static RATE: Mutex<Option<VecDeque<Instant>>> = Mutex::new(None);
static ANALYZE_HOOK: Mutex<Option<AnalyzeHook>> = Mutex::new(None);

type AnalyzeHook = Arc<dyn Fn(String) -> Result<String> + Send + Sync>;

#[derive(Clone, Debug)]
struct CaptionJob {
    conversation_id: ConversationId,
    attachment: ImageAttachment,
}

/// Install the OneBot runtime used to resolve `file` segments. Missing bot is
/// fail-soft: attachments that already carry a URL still caption.
pub(crate) fn install_bot(bot: Arc<RuntimeBot>) {
    let _ = BOT.set(bot);
}

pub(crate) fn captioning_enabled() -> bool {
    let config = config::get();
    let vision = config.vision();
    if !vision.captioning_enabled_effective() {
        return false;
    }
    match vision.captioning() {
        "always" | "on" | "true" => true,
        "never" | "off" | "false" | "disabled" => false,
        _ => caption_source_available(),
    }
}

/// True when we can actually send a caption request somewhere.
pub(crate) fn caption_source_available() -> bool {
    resolve_caption_source().is_some()
}

#[derive(Debug, Clone)]
enum CaptionSource {
    Gateway(CaptionGateway),
    Intrinsic,
}

fn resolve_caption_source() -> Option<CaptionSource> {
    let config = config::get();
    let vision = config.vision();
    let profile = vision.captioning_profile().trim();
    match profile {
        "builtin" => builtin_gateway().map(CaptionSource::Gateway),
        "intrinsic" => intrinsic_source(),
        "host" => host_gateway(config.server_config()).map(CaptionSource::Gateway),
        id if !id.is_empty() && id != "auto" => named_profile(id)
            .map(CaptionSource::Gateway)
            .or_else(|| host_gateway(config.server_config()).map(CaptionSource::Gateway))
            .or_else(intrinsic_source),
        _ => host_gateway(config.server_config())
            .map(CaptionSource::Gateway)
            .or_else(|| builtin_gateway().map(CaptionSource::Gateway))
            .or_else(intrinsic_source),
    }
}

fn intrinsic_source() -> Option<CaptionSource> {
    crate::yunxi::intrinsic_runtime::get()
        .is_some_and(|runtime| runtime.supports_vision())
        .then_some(CaptionSource::Intrinsic)
}

fn builtin_gateway() -> Option<CaptionGateway> {
    let url = std::env::var("VISION_API_URL").unwrap_or_default();
    let model = std::env::var("VISION_MODEL_NAME").unwrap_or_default();
    if url.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    let wire_api = std::env::var("VISION_WIRE_API").unwrap_or_else(|_| "chat_completions".into());
    let token = std::env::var("VISION_API_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("OPENAI_API_KEY")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    Some(CaptionGateway {
        url,
        model,
        wire_api,
        token,
        actor_authorization: std::env::var("VISION_ACTOR_AUTHORIZATION").ok(),
    })
}

fn host_gateway(server: &crate::config::ServerConfig) -> Option<CaptionGateway> {
    if !server.enabled() {
        return None;
    }
    let url = server.url().trim();
    let model = server.model_name().trim();
    if url.is_empty() || model.is_empty() {
        return None;
    }
    let token = if server.requires_auth() {
        server.resolved_api_key()
    } else {
        None
    };
    if server.requires_auth() && token.is_none() {
        return None;
    }
    Some(CaptionGateway {
        url: url.to_owned(),
        model: model.to_owned(),
        wire_api: server.wire_api().to_owned(),
        token,
        actor_authorization: {
            let actor = server.actor_authorization().trim();
            (!actor.is_empty()).then(|| actor.to_owned())
        },
    })
}

fn named_profile(id: &str) -> Option<CaptionGateway> {
    let profile = crate::admin::model_profiles::find(id).ok().flatten()?;
    let config = config::get();
    let server = config.server_config();
    let url = if profile.url.trim().is_empty() {
        server.url()
    } else {
        profile.url.trim()
    };
    let model = if profile.model_name.trim().is_empty() {
        server.model_name()
    } else {
        profile.model_name.trim()
    };
    if url.is_empty() || model.is_empty() {
        return None;
    }
    let token = if !profile.api_key.trim().is_empty() {
        Some(profile.api_key.trim().to_owned())
    } else {
        server.resolved_api_key()
    };
    if profile.requires_auth && token.is_none() {
        return None;
    }
    Some(CaptionGateway {
        url: url.to_owned(),
        model: model.to_owned(),
        wire_api: profile.wire_api,
        token,
        actor_authorization: {
            let actor = server.actor_authorization().trim();
            (!actor.is_empty()).then(|| actor.to_owned())
        },
    })
}

/// Queue recently observed images for background captioning. Never waits.
pub(crate) fn schedule_observed(conversation_id: ConversationId, images: &[ImageAttachment]) {
    if images.is_empty() || !captioning_enabled() {
        return;
    }
    let config = config::get();
    if config.vision().captioning_lazy() {
        return;
    }
    enqueue(conversation_id, images);
}

/// Speak-candidate path when lazy mode is on: still must not wait.
pub(crate) fn schedule_if_lazy(conversation_id: ConversationId, images: &[ImageAttachment]) {
    if images.is_empty() || !captioning_enabled() {
        return;
    }
    let config = config::get();
    if !config.vision().captioning_lazy() {
        return;
    }
    enqueue(conversation_id, images);
}

fn enqueue(conversation_id: ConversationId, images: &[ImageAttachment]) {
    let config = config::get();
    let vision = config.vision();
    let queue_size = vision.captioning_queue_size().max(1) as usize;
    let Ok(mut queue) = QUEUE.lock() else {
        return;
    };
    let Ok(mut queued_keys) = QUEUED_KEYS.lock() else {
        return;
    };
    let queued = queued_keys.get_or_insert_with(HashSet::new);
    for image in images {
        if image.key.is_empty() {
            continue;
        }
        if let Some(caption) = crate::media_context::caption_memo().peek(&image.key) {
            crate::media_context::store_caption(conversation_id, &image.key, caption);
            continue;
        }
        if !queued.insert(image.key.clone()) {
            continue;
        }
        queue.push_back(CaptionJob {
            conversation_id,
            attachment: image.clone(),
        });
        while queue.len() > queue_size {
            if let Some(dropped) = queue.pop_front() {
                queued.remove(&dropped.attachment.key);
            }
        }
    }
    drop(queued_keys);
    drop(queue);
    kick_worker();
}

fn kick_worker() {
    #[cfg(test)]
    {
        // Unit tests call `drain_for_test` so hooks stay deterministic.
        let _ = WORKER_RUNNING.load(Ordering::SeqCst);
    }
    #[cfg(not(test))]
    kick_live_worker();
}

#[cfg(not(test))]
fn kick_live_worker() {
    if WORKER_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    kovi::tokio::spawn(async move {
        loop {
            let job = {
                let Ok(mut queue) = QUEUE.lock() else {
                    break;
                };
                queue.pop_front()
            };
            let Some(job) = job else {
                break;
            };
            if let Ok(mut queued) = QUEUED_KEYS.lock()
                && let Some(keys) = queued.as_mut()
            {
                keys.remove(&job.attachment.key);
            }
            run_job(job).await;
        }
        WORKER_RUNNING.store(false, Ordering::SeqCst);
        let leftover = QUEUE.lock().ok().is_some_and(|queue| !queue.is_empty());
        if leftover {
            kick_live_worker();
        }
    });
}

async fn run_job(job: CaptionJob) {
    if let Some(caption) = crate::media_context::caption_memo().peek(&job.attachment.key) {
        crate::media_context::store_caption(job.conversation_id, &job.attachment.key, caption);
        return;
    }
    let config = config::get();
    let vision = config.vision();
    if !reserve_budget(
        vision.captioning_daily_cap(),
        vision.captioning_rate_per_minute(),
        vision.captioning_timeout_ms(),
    )
    .await
    {
        return;
    }
    let timeout_ms = vision.captioning_timeout_ms();
    let max_chars = vision.captioning_max_chars() as usize;
    let max_pixels = u64::from(vision.captioning_max_pixels());
    let result = match take_analyze_hook() {
        Some(hook) => {
            let key = job.attachment.key.clone();
            kovi::tokio::task::spawn_blocking(move || hook(key))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("caption hook join failed")))
        }
        None => caption_attachment(&job.attachment, timeout_ms, max_pixels).await,
    };
    let Ok(text) = result else {
        return;
    };
    let text = crate::media_context::truncate_caption(&text, max_chars);
    if text.is_empty() {
        return;
    }
    crate::media_context::caption_memo().insert(&job.attachment.key, text.clone());
    crate::media_context::store_caption(job.conversation_id, &job.attachment.key, text);
}

fn take_analyze_hook() -> Option<AnalyzeHook> {
    ANALYZE_HOOK
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().cloned())
}

async fn reserve_budget(daily_cap: u32, rate_per_minute: u32, timeout_ms: u64) -> bool {
    if daily_cap > 0 {
        let today = chrono::Utc::now().date_naive();
        let Ok(mut daily) = DAILY.lock() else {
            return false;
        };
        let entry = daily.get_or_insert((today, 0));
        if entry.0 != today {
            *entry = (today, 0);
        }
        if entry.1 >= daily_cap {
            return false;
        }
        entry.1 = entry.1.saturating_add(1);
    }
    if rate_per_minute == 0 {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        let wait = {
            let Ok(mut rate) = RATE.lock() else {
                return false;
            };
            let stamps = rate.get_or_insert_with(VecDeque::new);
            let window = Instant::now() - Duration::from_secs(60);
            while stamps.front().is_some_and(|at| *at < window) {
                stamps.pop_front();
            }
            if stamps.len() < rate_per_minute as usize {
                stamps.push_back(Instant::now());
                return true;
            }
            stamps
                .front()
                .map(|oldest| {
                    (*oldest + Duration::from_secs(60)).saturating_duration_since(Instant::now())
                })
                .unwrap_or(Duration::from_millis(50))
        };
        if Instant::now() >= deadline {
            return false;
        }
        kovi::tokio::time::sleep(wait.min(Duration::from_millis(50))).await;
    }
}

async fn caption_attachment(
    attachment: &ImageAttachment,
    timeout_ms: u64,
    max_pixels: u64,
) -> Result<String> {
    let Some(source) = resolve_caption_source() else {
        anyhow::bail!("no caption endpoint");
    };
    let image = resolve_one_image(attachment).await?;
    let scaled = kovi::tokio::task::spawn_blocking(move || {
        crate::image_security::downscale_image_data_url_to_pixel_limit(
            &image.url,
            MAX_DATA_URL_BYTES,
            max_pixels,
        )
    })
    .await
    .map_err(|error| anyhow::anyhow!("配图缩放任务失败: {error}"))??;
    let config = config::get();
    let prompt = caption_prompt(config.vision().captioning_max_chars());
    match source {
        CaptionSource::Gateway(gateway) => {
            caption_image_via_gateway(&gateway, &scaled, &prompt, timeout_ms, MAX_OUTPUT_TOKENS)
                .await
        }
        CaptionSource::Intrinsic => {
            crate::vision_router::analyze_images(
                std::slice::from_ref(&VisionImage { url: scaled }),
                &prompt,
                None,
            )
            .await
        }
    }
}

async fn resolve_one_image(attachment: &ImageAttachment) -> Result<VisionImage> {
    if let Some(bot) = BOT.get() {
        let images =
            crate::vision::resolve_image_urls(std::slice::from_ref(attachment), bot).await?;
        images
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("图片地址解析为空"))
    } else if let Some(url) = attachment.url.as_deref().filter(|url| !url.is_empty()) {
        Ok(VisionImage {
            url: url.to_owned(),
        })
    } else {
        anyhow::bail!("没有 RuntimeBot，无法补全图片地址")
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    if let Ok(mut queue) = QUEUE.lock() {
        queue.clear();
    }
    if let Ok(mut keys) = QUEUED_KEYS.lock() {
        *keys = None;
    }
    if let Ok(mut daily) = DAILY.lock() {
        *daily = None;
    }
    if let Ok(mut rate) = RATE.lock() {
        *rate = None;
    }
    if let Ok(mut hook) = ANALYZE_HOOK.lock() {
        *hook = None;
    }
    WORKER_RUNNING.store(false, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) fn queued_len_for_test() -> usize {
    QUEUE.lock().map(|queue| queue.len()).unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn daily_count_for_test() -> u32 {
    DAILY
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|(_, count)| *count))
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn install_analyze_hook_for_test(hook: AnalyzeHook) {
    if let Ok(mut slot) = ANALYZE_HOOK.lock() {
        *slot = Some(hook);
    }
}

/// Test-only: drain the queue on this runtime so hooks run without a stray task.
#[cfg(test)]
pub(crate) async fn drain_for_test() {
    loop {
        let job = {
            let Ok(mut queue) = QUEUE.lock() else {
                return;
            };
            queue.pop_front()
        };
        let Some(job) = job else {
            return;
        };
        if let Ok(mut queued) = QUEUED_KEYS.lock()
            && let Some(keys) = queued.as_mut()
        {
            keys.remove(&job.attachment.key);
        }
        run_job(job).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vision::{ImageAttachment, build_caption_request};
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use yunxi_core::ConversationId;

    fn image(key: &str) -> ImageAttachment {
        ImageAttachment {
            key: key.to_owned(),
            file: None,
            url: Some("data:image/png;base64,aaa".to_owned()),
        }
    }

    fn with_captioning<R>(
        captioning: &str,
        lazy: bool,
        daily_cap: u32,
        rate: u32,
        queue_size: u32,
        body: impl FnOnce() -> R,
    ) -> R {
        let _lock = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut installed = previous.clone();
        installed.set_vision_for_test(|section| {
            section.set_captioning_for_test(
                captioning, "host", lazy, 200, daily_cap, rate, queue_size,
            );
        });
        crate::config::install(installed).expect("install");
        reset_for_test();
        crate::media_context::caption_memo().clear_for_test();
        let result = body();
        reset_for_test();
        crate::config::install(previous).expect("restore");
        result
    }

    #[test]
    fn host_caption_request_disables_thinking_and_sends_image_url() {
        let _lock = crate::config::config_test_lock();
        let request = build_caption_request(
            &CaptionGateway {
                url: "https://api.deepseek.com/v1".into(),
                model: "deepseek-v4-flash".into(),
                wire_api: "chat_completions".into(),
                token: Some("sk-test".into()),
                actor_authorization: None,
            },
            "data:image/png;base64,abc",
            &caption_prompt(80),
            96,
        );
        assert_eq!(request["thinking"]["type"], "disabled");
        assert_eq!(request["model"], "deepseek-v4-flash");
        assert_eq!(request["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            request["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,abc"
        );
        let prompt = request["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(prompt.contains("80"));
        assert!(prompt.contains("中文"));
        assert!(prompt.contains("文字"));
    }

    #[test]
    fn queue_is_bounded_and_cache_skips_a_second_look() {
        with_captioning("always", false, 200, 0, 2, || {
            let conversation = ConversationId::new();
            schedule_observed(
                conversation,
                &[image("image:a"), image("image:b"), image("image:c")],
            );
            assert_eq!(queued_len_for_test(), 2, "queue drops the oldest extra");
            crate::media_context::caption_memo().insert("image:a", "截图里写老登".into());
            let queued = queued_len_for_test();
            schedule_observed(conversation, &[image("image:a")]);
            assert_eq!(
                queued_len_for_test(),
                queued,
                "cached keys must not occupy another queue slot"
            );
            assert_eq!(
                crate::media_context::caption_memo()
                    .peek("image:a")
                    .as_deref(),
                Some("截图里写老登")
            );
        });
    }

    #[test]
    fn daily_cap_and_timeout_fail_soft() {
        let _lock = crate::config::config_test_lock();
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let previous = crate::config::get();
                let mut installed = previous.clone();
                installed.set_vision_for_test(|section| {
                    section.set_captioning_for_test("always", "host", false, 20, 1, 0, 8);
                });
                crate::config::install(installed.clone()).expect("install");
                reset_for_test();
                crate::media_context::caption_memo().clear_for_test();
                let calls = Arc::new(AtomicUsize::new(0));
                let hook_calls = Arc::clone(&calls);
                install_analyze_hook_for_test(Arc::new(move |_| {
                    hook_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("配图成功".into())
                }));
                let conversation = ConversationId::new();
                schedule_observed(conversation, &[image("image:one"), image("image:two")]);
                drain_for_test().await;
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "daily cap 1 allows one look"
                );
                assert_eq!(daily_count_for_test(), 1);

                crate::media_context::caption_memo().clear_for_test();
                reset_for_test();
                installed.set_vision_for_test(|section| {
                    section.set_captioning_for_test("always", "host", false, 20, 0, 0, 8);
                });
                crate::config::install(installed).expect("install");
                install_analyze_hook_for_test(Arc::new(|_| Err(anyhow::anyhow!("timeout"))));
                schedule_observed(conversation, &[image("image:slow")]);
                drain_for_test().await;
                assert!(
                    crate::media_context::caption_memo()
                        .peek("image:slow")
                        .is_none()
                );
                crate::config::install(previous).expect("restore");
            });
    }

    #[test]
    fn schedule_returns_without_blocking_on_a_hanging_hook() {
        with_captioning("always", false, 200, 0, 8, || {
            install_analyze_hook_for_test(Arc::new(|_| {
                std::thread::sleep(Duration::from_millis(200));
                Ok("不应等到".into())
            }));
            let started = Instant::now();
            schedule_observed(ConversationId::new(), &[image("image:hang")]);
            assert!(
                started.elapsed() < Duration::from_millis(50),
                "observe path must not wait for caption HTTP"
            );
        });
    }

    #[test]
    fn caption_prompt_stays_short_and_chinese() {
        let prompt = caption_prompt(80);
        assert!(prompt.contains("中文"));
        assert!(prompt.contains("80"));
        assert!(prompt.len() < 400);
        let _ = json!({"prompt": prompt});
    }
}

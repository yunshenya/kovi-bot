//! Background image captioning for group/direct context.
//!
//! Captions reuse the existing chat gateway (DeepSeek by default) with the
//! same API key. The main reply profile stays `supports_vision=false`: pictures
//! never ride the speak path as native vision, only as `[图片：…]` text once a
//! background job finishes.
//!
//! Observe schedules work. A turn that still needs one of those captions waits
//! a bounded interval and reads the cache; it does not call the model early.

use crate::config;
use crate::media_context::CaptionLook;
use crate::vision::{
    CaptionGateway, CaptionHttpOutcome, CaptionHttpResult, ImageAttachment, VisionImage,
    caption_image_via_gateway, caption_prompt,
};
use anyhow::Result;
use kovi::RuntimeBot;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;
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
static STARTUP_LOGGED: AtomicBool = AtomicBool::new(false);
static COUNTERS: Mutex<Option<CaptionCounters>> = Mutex::new(None);

type AnalyzeHook = Arc<dyn Fn(String) -> Result<String> + Send + Sync>;

/// 一次配图尝试的结局。HTTP 四态来自 [`CaptionHttpOutcome`]，其余是本地跳过。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptionAttemptOutcome {
    Ok,
    HttpError(u16),
    Timeout,
    ParseError,
    SkippedBudget,
    SkippedRate,
    DroppedQueue,
    CacheHit,
}

impl CaptionAttemptOutcome {
    pub(crate) fn as_log_label(self) -> String {
        match self {
            Self::Ok => "ok".to_owned(),
            Self::HttpError(status) => format!("http_error({status})"),
            Self::Timeout => "timeout".to_owned(),
            Self::ParseError => "parse_error".to_owned(),
            Self::SkippedBudget => "skipped_budget".to_owned(),
            Self::SkippedRate => "skipped_rate".to_owned(),
            Self::DroppedQueue => "dropped_queue".to_owned(),
            Self::CacheHit => "cache_hit".to_owned(),
        }
    }

    pub(crate) fn is_failure(self) -> bool {
        matches!(self, Self::HttpError(_) | Self::Timeout | Self::ParseError)
    }

    fn from_http(outcome: CaptionHttpOutcome) -> Self {
        match outcome {
            CaptionHttpOutcome::Ok => Self::Ok,
            CaptionHttpOutcome::HttpError(status) => Self::HttpError(status),
            CaptionHttpOutcome::Timeout => Self::Timeout,
            CaptionHttpOutcome::ParseError => Self::ParseError,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptionAttemptTrace {
    pub(crate) outcome: CaptionAttemptOutcome,
    pub(crate) latency_ms: u128,
    pub(crate) image_bytes: Option<u64>,
    pub(crate) image_pixels: Option<u64>,
    pub(crate) caption_chars: Option<usize>,
    pub(crate) prompt_tokens: Option<u64>,
    pub(crate) completion_tokens: Option<u64>,
    pub(crate) error_excerpt: Option<String>,
}

impl CaptionAttemptTrace {
    fn skip(outcome: CaptionAttemptOutcome) -> Self {
        Self {
            outcome,
            latency_ms: 0,
            image_bytes: None,
            image_pixels: None,
            caption_chars: None,
            prompt_tokens: None,
            completion_tokens: None,
            error_excerpt: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptionCounters {
    day: chrono::NaiveDate,
    ok: u64,
    fail: u64,
    skipped: u64,
    cache_hit: u64,
}

impl CaptionCounters {
    fn today() -> Self {
        Self {
            day: chrono::Utc::now().date_naive(),
            ok: 0,
            fail: 0,
            skipped: 0,
            cache_hit: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptionProviderSnapshot {
    pub(crate) kind: String,
    pub(crate) host: String,
    pub(crate) model: String,
    pub(crate) enabled: bool,
    pub(crate) reason: String,
}

enum BudgetDecision {
    Allowed,
    SkippedBudget,
    SkippedRate,
}

#[derive(Clone, Debug)]
struct CaptionJob {
    conversation_id: ConversationId,
    attachment: ImageAttachment,
}

/// Install the OneBot runtime used to resolve `file` segments. Missing bot is
/// fail-soft: attachments that already carry a URL still caption.
pub(crate) fn install_bot(bot: Arc<RuntimeBot>) {
    let _ = BOT.set(bot);
    log_caption_provider();
}

/// 启动时打一条配图供应商快照：kind / host / model / enabled+原因。不含密钥。
pub(crate) fn log_caption_provider() {
    if STARTUP_LOGGED.swap(true, Ordering::SeqCst) {
        return;
    }
    let snapshot = caption_provider_snapshot();
    tracing::info!("{}", format_provider_log(&snapshot));
}

pub(crate) fn format_provider_log(snapshot: &CaptionProviderSnapshot) -> String {
    format!(
        "Image caption provider: kind={} host={} model={} enabled={} reason={}",
        snapshot.kind, snapshot.host, snapshot.model, snapshot.enabled, snapshot.reason
    )
}

pub(crate) fn caption_provider_snapshot() -> CaptionProviderSnapshot {
    let config = config::get();
    let vision = config.vision();
    let captioning = vision.captioning().trim();
    let profile = vision.captioning_profile().trim();
    if matches!(captioning, "never" | "off" | "false" | "disabled") {
        return CaptionProviderSnapshot {
            kind: profile_kind_label(profile),
            host: "-".to_owned(),
            model: "-".to_owned(),
            enabled: false,
            reason: format!("captioning={captioning}"),
        };
    }
    match describe_resolved_source(profile, config.server_config()) {
        Some((kind, host, model)) => CaptionProviderSnapshot {
            kind,
            host,
            model,
            enabled: true,
            reason: format!("captioning={captioning} profile={profile}"),
        },
        None => CaptionProviderSnapshot {
            kind: profile_kind_label(profile),
            host: "-".to_owned(),
            model: "-".to_owned(),
            enabled: false,
            reason: format!("captioning={captioning} profile={profile} no_caption_endpoint"),
        },
    }
}

fn profile_kind_label(profile: &str) -> String {
    match profile {
        "host" => "host".to_owned(),
        "builtin" => "builtin".to_owned(),
        "intrinsic" => "intrinsic".to_owned(),
        "auto" | "" => "auto".to_owned(),
        _ => "id".to_owned(),
    }
}

fn describe_resolved_source(
    profile: &str,
    server: &crate::config::ServerConfig,
) -> Option<(String, String, String)> {
    match profile {
        "builtin" => builtin_gateway().map(|gateway| {
            (
                "builtin".to_owned(),
                url_host_only(&gateway.url),
                gateway.model,
            )
        }),
        "intrinsic" => intrinsic_source().map(|_| {
            (
                "intrinsic".to_owned(),
                "intrinsic".to_owned(),
                "intrinsic".to_owned(),
            )
        }),
        "host" => host_gateway(server).map(|gateway| {
            (
                "host".to_owned(),
                url_host_only(&gateway.url),
                gateway.model,
            )
        }),
        id if !id.is_empty() && id != "auto" => named_profile(id)
            .map(|gateway| ("id".to_owned(), url_host_only(&gateway.url), gateway.model))
            .or_else(|| {
                host_gateway(server).map(|gateway| {
                    (
                        "host".to_owned(),
                        url_host_only(&gateway.url),
                        gateway.model,
                    )
                })
            })
            .or_else(|| {
                intrinsic_source().map(|_| {
                    (
                        "intrinsic".to_owned(),
                        "intrinsic".to_owned(),
                        "intrinsic".to_owned(),
                    )
                })
            }),
        _ => host_gateway(server)
            .map(|gateway| {
                (
                    "host".to_owned(),
                    url_host_only(&gateway.url),
                    gateway.model,
                )
            })
            .or_else(|| {
                builtin_gateway().map(|gateway| {
                    (
                        "builtin".to_owned(),
                        url_host_only(&gateway.url),
                        gateway.model,
                    )
                })
            })
            .or_else(|| {
                intrinsic_source().map(|_| {
                    (
                        "intrinsic".to_owned(),
                        "intrinsic".to_owned(),
                        "intrinsic".to_owned(),
                    )
                })
            }),
    }
}

fn url_host_only(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "-".to_owned())
}

pub(crate) fn format_caption_attempt_log(trace: &CaptionAttemptTrace) -> String {
    format!(
        "Image caption attempt: purpose=image_caption outcome={} latency_ms={} image_bytes={} image_pixels={} caption_chars={} prompt_tokens={} completion_tokens={}{}",
        trace.outcome.as_log_label(),
        trace.latency_ms,
        optional_u64(trace.image_bytes),
        optional_u64(trace.image_pixels),
        optional_usize(trace.caption_chars),
        optional_u64(trace.prompt_tokens),
        optional_u64(trace.completion_tokens),
        trace
            .error_excerpt
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(|text| format!(" error={text}"))
            .unwrap_or_default(),
    )
}

fn optional_u64(value: Option<u64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

fn optional_usize(value: Option<usize>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

fn emit_caption_attempt(trace: CaptionAttemptTrace) {
    let line = format_caption_attempt_log(&trace);
    if trace.outcome.is_failure() {
        tracing::warn!("{line}");
    } else {
        tracing::info!("{line}");
    }
    record_caption_counters(trace.outcome);
}

fn record_caption_counters(outcome: CaptionAttemptOutcome) {
    let today = chrono::Utc::now().date_naive();
    let Ok(mut slot) = COUNTERS.lock() else {
        return;
    };
    let counters = slot.get_or_insert_with(CaptionCounters::today);
    if counters.day != today {
        let previous = counters.clone();
        *counters = CaptionCounters::today();
        drop(slot);
        log_caption_daily_summary(&previous);
        let Ok(mut slot) = COUNTERS.lock() else {
            return;
        };
        let counters = slot.get_or_insert_with(CaptionCounters::today);
        bump_counter(counters, outcome);
        return;
    }
    bump_counter(counters, outcome);
}

fn bump_counter(counters: &mut CaptionCounters, outcome: CaptionAttemptOutcome) {
    match outcome {
        CaptionAttemptOutcome::Ok => {
            counters.ok = counters.ok.saturating_add(1);
            crate::metrics::record_named("image_caption_ok", 1);
        }
        CaptionAttemptOutcome::CacheHit => {
            counters.cache_hit = counters.cache_hit.saturating_add(1);
            crate::metrics::record_named("image_caption_cache_hit", 1);
        }
        CaptionAttemptOutcome::SkippedBudget
        | CaptionAttemptOutcome::SkippedRate
        | CaptionAttemptOutcome::DroppedQueue => {
            counters.skipped = counters.skipped.saturating_add(1);
            crate::metrics::record_named("image_caption_skipped", 1);
        }
        CaptionAttemptOutcome::HttpError(_)
        | CaptionAttemptOutcome::Timeout
        | CaptionAttemptOutcome::ParseError => {
            counters.fail = counters.fail.saturating_add(1);
            crate::metrics::record_named("image_caption_fail", 1);
        }
    }
}

fn log_caption_daily_summary(counters: &CaptionCounters) {
    tracing::info!(
        "Image caption daily: day={} ok={} fail={} skipped={} cache_hit={}",
        counters.day,
        counters.ok,
        counters.fail,
        counters.skipped,
        counters.cache_hit
    );
}

/// 周期性打出当天配图计数。插件启动时拉起。
pub(crate) async fn run_summary_loop() {
    loop {
        kovi::tokio::time::sleep(Duration::from_secs(60 * 60)).await;
        log_current_caption_daily_summary();
    }
}

fn log_current_caption_daily_summary() {
    let Ok(slot) = COUNTERS.lock() else {
        return;
    };
    let Some(counters) = slot.as_ref() else {
        tracing::info!(
            "Image caption daily: day={} ok=0 fail=0 skipped=0 cache_hit=0",
            chrono::Utc::now().date_naive()
        );
        return;
    };
    log_caption_daily_summary(counters);
}

async fn record_caption_model_call(model: &str, prompt: &str, result: &CaptionHttpResult) {
    let request_body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
    });
    let elapsed = Duration::from_millis(result.latency_ms.min(u128::from(u64::MAX)) as u64);
    crate::model::llm_trace::with_purpose("image_caption", async {
        match result.outcome {
            CaptionHttpOutcome::Ok => {
                let usage = match (result.prompt_tokens, result.completion_tokens) {
                    (None, None) => None,
                    (prompt_tokens, completion_tokens) => Some(crate::model::utils::ModelUsage {
                        prompt_tokens: prompt_tokens.unwrap_or(0),
                        completion_tokens: completion_tokens.unwrap_or(0),
                        cached_tokens: None,
                    }),
                };
                let payload = crate::model::utils::ModelPayload {
                    content: result.text.clone().unwrap_or_default(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage,
                };
                crate::model::llm_trace::record_success(&request_body, &payload, elapsed, 1, 1);
            }
            _ => {
                crate::model::llm_trace::record_failure(
                    &request_body,
                    elapsed,
                    1,
                    1,
                    result
                        .error_excerpt
                        .as_deref()
                        .unwrap_or("caption_http_failed"),
                );
            }
        }
    })
    .await;
}

fn inspect_scaled_image(data_url: &str) -> (Option<u64>, Option<u64>) {
    let Ok((_, bytes)) =
        crate::image_security::decode_validated_image_data_url(data_url, MAX_DATA_URL_BYTES)
    else {
        return (None, None);
    };
    let image_bytes = Some(bytes.len() as u64);
    let image_pixels = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .map(|(width, height)| u64::from(width) * u64::from(height));
    (image_bytes, image_pixels)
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
    if images.is_empty() {
        return;
    }
    if !captioning_enabled() {
        for image in images {
            crate::media_context::mark_caption_look(
                conversation_id,
                &image.key,
                CaptionLook::Skipped,
            );
        }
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
            emit_caption_attempt(CaptionAttemptTrace::skip(CaptionAttemptOutcome::CacheHit));
            continue;
        }
        if !queued.insert(image.key.clone()) {
            continue;
        }
        crate::media_context::mark_caption_look(conversation_id, &image.key, CaptionLook::Pending);
        queue.push_back(CaptionJob {
            conversation_id,
            attachment: image.clone(),
        });
        while queue.len() > queue_size {
            if let Some(dropped) = queue.pop_front() {
                queued.remove(&dropped.attachment.key);
                crate::media_context::mark_caption_look(
                    dropped.conversation_id,
                    &dropped.attachment.key,
                    CaptionLook::Skipped,
                );
                emit_caption_attempt(CaptionAttemptTrace::skip(
                    CaptionAttemptOutcome::DroppedQueue,
                ));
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
        emit_caption_attempt(CaptionAttemptTrace::skip(CaptionAttemptOutcome::CacheHit));
        return;
    }
    let config = config::get();
    let vision = config.vision();
    match reserve_budget(
        vision.captioning_daily_cap(),
        vision.captioning_rate_per_minute(),
        vision.captioning_timeout_ms(),
    )
    .await
    {
        BudgetDecision::Allowed => {}
        BudgetDecision::SkippedBudget => {
            crate::media_context::mark_caption_look(
                job.conversation_id,
                &job.attachment.key,
                CaptionLook::Skipped,
            );
            emit_caption_attempt(CaptionAttemptTrace::skip(
                CaptionAttemptOutcome::SkippedBudget,
            ));
            return;
        }
        BudgetDecision::SkippedRate => {
            crate::media_context::mark_caption_look(
                job.conversation_id,
                &job.attachment.key,
                CaptionLook::Skipped,
            );
            emit_caption_attempt(CaptionAttemptTrace::skip(
                CaptionAttemptOutcome::SkippedRate,
            ));
            return;
        }
    }
    let timeout_ms = vision.captioning_timeout_ms();
    let max_chars = vision.captioning_max_chars() as usize;
    let max_pixels = u64::from(vision.captioning_max_pixels());
    let started = Instant::now();
    let (trace, text) = match take_analyze_hook() {
        Some(hook) => {
            let key = job.attachment.key.clone();
            let result = kovi::tokio::task::spawn_blocking(move || hook(key))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("caption hook join failed")));
            match result {
                Ok(text) => (
                    CaptionAttemptTrace {
                        outcome: CaptionAttemptOutcome::Ok,
                        latency_ms: started.elapsed().as_millis(),
                        image_bytes: None,
                        image_pixels: None,
                        caption_chars: Some(text.chars().count()),
                        prompt_tokens: None,
                        completion_tokens: None,
                        error_excerpt: None,
                    },
                    Some(text),
                ),
                Err(error) => (
                    CaptionAttemptTrace {
                        outcome: CaptionAttemptOutcome::ParseError,
                        latency_ms: started.elapsed().as_millis(),
                        image_bytes: None,
                        image_pixels: None,
                        caption_chars: None,
                        prompt_tokens: None,
                        completion_tokens: None,
                        error_excerpt: Some(crate::vision::redact_caption_error_excerpt(
                            &error.to_string(),
                        )),
                    },
                    None,
                ),
            }
        }
        None => caption_attachment(&job.attachment, timeout_ms, max_pixels).await,
    };
    emit_caption_attempt(trace);
    let Some(text) = text else {
        crate::media_context::mark_caption_look(
            job.conversation_id,
            &job.attachment.key,
            CaptionLook::Failed,
        );
        return;
    };
    let text = crate::media_context::truncate_caption(&text, max_chars);
    if text.is_empty() {
        crate::media_context::mark_caption_look(
            job.conversation_id,
            &job.attachment.key,
            CaptionLook::Failed,
        );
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

async fn reserve_budget(daily_cap: u32, rate_per_minute: u32, timeout_ms: u64) -> BudgetDecision {
    if daily_cap > 0 {
        let today = chrono::Utc::now().date_naive();
        let Ok(mut daily) = DAILY.lock() else {
            return BudgetDecision::SkippedBudget;
        };
        let entry = daily.get_or_insert((today, 0));
        if entry.0 != today {
            *entry = (today, 0);
        }
        if entry.1 >= daily_cap {
            return BudgetDecision::SkippedBudget;
        }
        entry.1 = entry.1.saturating_add(1);
    }
    if rate_per_minute == 0 {
        return BudgetDecision::Allowed;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        let wait = {
            let Ok(mut rate) = RATE.lock() else {
                return BudgetDecision::SkippedRate;
            };
            let stamps = rate.get_or_insert_with(VecDeque::new);
            let window = Instant::now() - Duration::from_secs(60);
            while stamps.front().is_some_and(|at| *at < window) {
                stamps.pop_front();
            }
            if stamps.len() < rate_per_minute as usize {
                stamps.push_back(Instant::now());
                return BudgetDecision::Allowed;
            }
            stamps
                .front()
                .map(|oldest| {
                    (*oldest + Duration::from_secs(60)).saturating_duration_since(Instant::now())
                })
                .unwrap_or(Duration::from_millis(50))
        };
        if Instant::now() >= deadline {
            return BudgetDecision::SkippedRate;
        }
        kovi::tokio::time::sleep(wait.min(Duration::from_millis(50))).await;
    }
}

async fn caption_attachment(
    attachment: &ImageAttachment,
    timeout_ms: u64,
    max_pixels: u64,
) -> (CaptionAttemptTrace, Option<String>) {
    let Some(source) = resolve_caption_source() else {
        return (
            CaptionAttemptTrace {
                outcome: CaptionAttemptOutcome::ParseError,
                latency_ms: 0,
                image_bytes: None,
                image_pixels: None,
                caption_chars: None,
                prompt_tokens: None,
                completion_tokens: None,
                error_excerpt: Some("no caption endpoint".to_owned()),
            },
            None,
        );
    };
    let image = match resolve_one_image(attachment).await {
        Ok(image) => image,
        Err(error) => {
            return (
                CaptionAttemptTrace {
                    outcome: CaptionAttemptOutcome::ParseError,
                    latency_ms: 0,
                    image_bytes: None,
                    image_pixels: None,
                    caption_chars: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                    error_excerpt: Some(crate::vision::redact_caption_error_excerpt(
                        &error.to_string(),
                    )),
                },
                None,
            );
        }
    };
    let scaled = match kovi::tokio::task::spawn_blocking(move || {
        crate::image_security::downscale_image_data_url_to_pixel_limit(
            &image.url,
            MAX_DATA_URL_BYTES,
            max_pixels,
        )
    })
    .await
    {
        Ok(Ok(scaled)) => scaled,
        Ok(Err(error)) => {
            return (
                CaptionAttemptTrace {
                    outcome: CaptionAttemptOutcome::ParseError,
                    latency_ms: 0,
                    image_bytes: None,
                    image_pixels: None,
                    caption_chars: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                    error_excerpt: Some(crate::vision::redact_caption_error_excerpt(
                        &error.to_string(),
                    )),
                },
                None,
            );
        }
        Err(error) => {
            return (
                CaptionAttemptTrace {
                    outcome: CaptionAttemptOutcome::ParseError,
                    latency_ms: 0,
                    image_bytes: None,
                    image_pixels: None,
                    caption_chars: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                    error_excerpt: Some(crate::vision::redact_caption_error_excerpt(&format!(
                        "配图缩放任务失败: {error}"
                    ))),
                },
                None,
            );
        }
    };
    let (image_bytes, image_pixels) = inspect_scaled_image(&scaled);
    let config = config::get();
    let prompt = caption_prompt(config.vision().captioning_max_chars());
    match source {
        CaptionSource::Gateway(gateway) => {
            let model = gateway.model.clone();
            let result = caption_image_via_gateway(
                &gateway,
                &scaled,
                &prompt,
                timeout_ms,
                MAX_OUTPUT_TOKENS,
            )
            .await;
            record_caption_model_call(&model, &prompt, &result).await;
            let text = result
                .text
                .clone()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let outcome = if text.is_some() {
                CaptionAttemptOutcome::from_http(result.outcome)
            } else if result.outcome == CaptionHttpOutcome::Ok {
                CaptionAttemptOutcome::ParseError
            } else {
                CaptionAttemptOutcome::from_http(result.outcome)
            };
            (
                CaptionAttemptTrace {
                    outcome,
                    latency_ms: result.latency_ms,
                    image_bytes,
                    image_pixels,
                    caption_chars: text.as_ref().map(|value| value.chars().count()),
                    prompt_tokens: result.prompt_tokens,
                    completion_tokens: result.completion_tokens,
                    error_excerpt: result
                        .error_excerpt
                        .or_else(|| text.is_none().then(|| "empty caption".to_owned())),
                },
                text,
            )
        }
        CaptionSource::Intrinsic => {
            let started = Instant::now();
            match crate::vision_router::analyze_images(
                std::slice::from_ref(&VisionImage { url: scaled }),
                &prompt,
                None,
            )
            .await
            {
                Ok(text) => {
                    let latency_ms = started.elapsed().as_millis();
                    let result = CaptionHttpResult {
                        outcome: CaptionHttpOutcome::Ok,
                        text: Some(text.clone()),
                        prompt_tokens: None,
                        completion_tokens: None,
                        error_excerpt: None,
                        latency_ms,
                    };
                    record_caption_model_call("intrinsic", &prompt, &result).await;
                    (
                        CaptionAttemptTrace {
                            outcome: CaptionAttemptOutcome::Ok,
                            latency_ms,
                            image_bytes,
                            image_pixels,
                            caption_chars: Some(text.chars().count()),
                            prompt_tokens: None,
                            completion_tokens: None,
                            error_excerpt: None,
                        },
                        Some(text),
                    )
                }
                Err(error) => {
                    let latency_ms = started.elapsed().as_millis();
                    let error_excerpt =
                        crate::vision::redact_caption_error_excerpt(&error.to_string());
                    let result = CaptionHttpResult {
                        outcome: CaptionHttpOutcome::ParseError,
                        text: None,
                        prompt_tokens: None,
                        completion_tokens: None,
                        error_excerpt: Some(error_excerpt.clone()),
                        latency_ms,
                    };
                    record_caption_model_call("intrinsic", &prompt, &result).await;
                    (
                        CaptionAttemptTrace {
                            outcome: CaptionAttemptOutcome::ParseError,
                            latency_ms,
                            image_bytes,
                            image_pixels,
                            caption_chars: None,
                            prompt_tokens: None,
                            completion_tokens: None,
                            error_excerpt: Some(error_excerpt),
                        },
                        None,
                    )
                }
            }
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
    if let Ok(mut counters) = COUNTERS.lock() {
        *counters = None;
    }
    crate::media_context::clear_caption_status_for_test();
    STARTUP_LOGGED.store(false, Ordering::SeqCst);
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
pub(crate) fn counters_for_test() -> (u64, u64, u64, u64) {
    COUNTERS
        .lock()
        .ok()
        .and_then(|guard| {
            guard.as_ref().map(|counters| {
                (
                    counters.ok,
                    counters.fail,
                    counters.skipped,
                    counters.cache_hit,
                )
            })
        })
        .unwrap_or((0, 0, 0, 0))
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

    #[test]
    fn provider_log_names_kind_host_and_model_without_keys() {
        let snapshot = CaptionProviderSnapshot {
            kind: "host".into(),
            host: "api.deepseek.com".into(),
            model: "deepseek-v4-flash".into(),
            enabled: true,
            reason: "captioning=auto profile=host".into(),
        };
        let line = format_provider_log(&snapshot);
        assert!(line.contains("kind=host"), "{line}");
        assert!(line.contains("host=api.deepseek.com"), "{line}");
        assert!(line.contains("model=deepseek-v4-flash"), "{line}");
        assert!(line.contains("enabled=true"), "{line}");
        assert!(!line.contains("sk-"), "{line}");
        assert!(!line.contains("api_key"), "{line}");
        assert!(!line.contains("Bearer"), "{line}");

        let disabled = CaptionProviderSnapshot {
            kind: "host".into(),
            host: "-".into(),
            model: "-".into(),
            enabled: false,
            reason: "captioning=never".into(),
        };
        let disabled_line = format_provider_log(&disabled);
        assert!(disabled_line.contains("enabled=false"), "{disabled_line}");
        assert!(
            disabled_line.contains("reason=captioning=never"),
            "{disabled_line}"
        );
    }

    #[test]
    fn attempt_log_classifies_outcomes_and_redacts_error_bodies() {
        let ok = format_caption_attempt_log(&CaptionAttemptTrace {
            outcome: CaptionAttemptOutcome::Ok,
            latency_ms: 1100,
            image_bytes: Some(12_345),
            image_pixels: Some(800_000),
            caption_chars: Some(24),
            prompt_tokens: Some(80),
            completion_tokens: Some(16),
            error_excerpt: None,
        });
        assert!(ok.contains("outcome=ok"), "{ok}");
        assert!(ok.contains("latency_ms=1100"), "{ok}");
        assert!(ok.contains("image_bytes=12345"), "{ok}");
        assert!(ok.contains("image_pixels=800000"), "{ok}");
        assert!(ok.contains("caption_chars=24"), "{ok}");
        assert!(ok.contains("prompt_tokens=80"), "{ok}");
        assert!(ok.contains("completion_tokens=16"), "{ok}");
        assert!(ok.contains("purpose=image_caption"), "{ok}");

        let http = format_caption_attempt_log(&CaptionAttemptTrace {
            outcome: CaptionAttemptOutcome::HttpError(400),
            latency_ms: 40,
            image_bytes: Some(100),
            image_pixels: Some(64),
            caption_chars: None,
            prompt_tokens: None,
            completion_tokens: None,
            error_excerpt: Some(crate::vision::redact_caption_error_excerpt(
                "bad key sk-leaked-secret-999",
            )),
        });
        assert!(http.contains("outcome=http_error(400)"), "{http}");
        assert!(!http.contains("sk-leaked-secret-999"), "{http}");
        assert!(http.contains("[redacted]"), "{http}");
        assert!(http.contains("prompt_tokens=-"), "{http}");

        for (outcome, label) in [
            (CaptionAttemptOutcome::Timeout, "timeout"),
            (CaptionAttemptOutcome::ParseError, "parse_error"),
            (CaptionAttemptOutcome::SkippedBudget, "skipped_budget"),
            (CaptionAttemptOutcome::SkippedRate, "skipped_rate"),
            (CaptionAttemptOutcome::DroppedQueue, "dropped_queue"),
            (CaptionAttemptOutcome::CacheHit, "cache_hit"),
        ] {
            let line = format_caption_attempt_log(&CaptionAttemptTrace::skip(outcome));
            assert!(
                line.contains(&format!("outcome={label}")),
                "{line} missing {label}"
            );
        }
        assert!(CaptionAttemptOutcome::HttpError(500).is_failure());
        assert!(!CaptionAttemptOutcome::Ok.is_failure());
        assert!(!CaptionAttemptOutcome::CacheHit.is_failure());
        assert!(!CaptionAttemptOutcome::SkippedBudget.is_failure());
    }

    #[test]
    fn cache_hit_and_budget_skip_increment_counters() {
        with_captioning("always", false, 1, 0, 8, || {
            kovi::tokio::runtime::Runtime::new()
                .expect("test runtime")
                .block_on(async {
                    let conversation = ConversationId::new();
                    crate::media_context::caption_memo().insert("image:cached", "已有".into());
                    schedule_observed(conversation, &[image("image:cached")]);
                    let (ok, fail, skipped, cache_hit) = counters_for_test();
                    assert_eq!(cache_hit, 1, "cache hit should count");
                    assert_eq!((ok, fail, skipped), (0, 0, 0));

                    install_analyze_hook_for_test(Arc::new(|_| Ok("配图成功".into())));
                    schedule_observed(conversation, &[image("image:one"), image("image:two")]);
                    drain_for_test().await;
                    let (ok, fail, skipped, cache_hit) = counters_for_test();
                    assert_eq!(ok, 1, "daily cap 1 allows one look: {ok}");
                    assert_eq!(skipped, 1, "second image skipped_budget: {skipped}");
                    assert_eq!(fail, 0);
                    assert_eq!(cache_hit, 1);
                });
        });
    }
}

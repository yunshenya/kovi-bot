//! 有界、会话隔离的短期视觉分析缓存；只持有摘要文本和不可逆请求指纹。
//! 原生多模态对话不缓存答案，MCP 也不缓存（每次仍须验证工具权限）。

use crate::image_security::decode_validated_image_data_url;
use crate::model::ReplyScope;
use crate::vision::VisionImage;
use anyhow::Result;
use kovi::tokio::sync::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(60 * 60);
const MAX_ENTRIES: usize = 256;
const MAX_TEXT_BYTES: usize = 16 * 1024;
pub(super) static CACHE: LazyLock<AnalysisCache> = LazyLock::new(AnalysisCache::default);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct CacheKey {
    scope: ReplyScope,
    epoch: u64,
    fingerprint: [u8; 32],
}

pub(super) fn key(
    scope: ReplyScope,
    epoch: u64,
    images: &[VisionImage],
    question: &str,
    provider_identity: &[u8],
) -> Option<CacheKey> {
    if images.is_empty() {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(b"vision-analysis:v1");
    hash_part(&mut digest, provider_identity);
    hash_part(&mut digest, question.as_bytes());
    digest.update((images.len() as u64).to_be_bytes());
    let mut total = 0usize;
    for image in images {
        let (mime, bytes) =
            decode_validated_image_data_url(&image.url, super::MAX_VISION_IMAGE_BYTES).ok()?;
        total = total.checked_add(bytes.len())?;
        if total > super::MAX_TOTAL_VISION_IMAGE_BYTES {
            return None;
        }
        hash_part(&mut digest, mime.as_bytes());
        hash_part(&mut digest, &bytes);
    }
    Some(CacheKey {
        scope,
        epoch,
        fingerprint: digest.finalize().into(),
    })
}

fn hash_part(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

#[derive(Default)]
pub(super) struct AnalysisCache {
    slots: Mutex<HashMap<CacheKey, Arc<Mutex<Option<CachedText>>>>>,
}

struct CachedText {
    text: String,
    expires_at: Instant,
}

impl AnalysisCache {
    async fn slot(&self, key: CacheKey) -> Option<Arc<Mutex<Option<CachedText>>>> {
        let mut slots = self.slots.lock().await;
        let now = Instant::now();
        // Active owners/waiters keep their slot. Never evict it and create a second
        // concurrent request for the same key. Expired idle text is released here.
        slots.retain(|_, slot| {
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            slot.try_lock()
                .is_ok_and(|text| text.as_ref().is_some_and(|text| text.expires_at > now))
        });
        if let Some(slot) = slots.get(&key) {
            return Some(Arc::clone(slot));
        }
        if slots.len() >= MAX_ENTRIES {
            let oldest = slots
                .iter()
                .filter(|(_, slot)| Arc::strong_count(slot) == 1)
                .filter_map(|(key, slot)| {
                    let text = slot.try_lock().ok()?;
                    Some((*key, text.as_ref()?.expires_at))
                })
                .min_by_key(|(_, expires_at)| *expires_at)
                .map(|(key, _)| key);
            let oldest = oldest?;
            slots.remove(&oldest);
        }
        let slot = Arc::new(Mutex::new(None));
        slots.insert(key, Arc::clone(&slot));
        Some(slot)
    }

    pub(super) async fn get_or_analyze<F, Fut>(&self, key: CacheKey, analyze: F) -> Result<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        let Some(slot) = self.slot(key).await else {
            return analyze().await;
        };
        // Per-key single flight, not a global lock across network requests. Dropping
        // a timed-out/cancelled request releases this guard; another caller can retry.
        let mut cached = slot.lock().await;
        if let Some(text) = cached.as_ref()
            && text.expires_at > Instant::now()
        {
            return Ok(text.text.clone());
        }
        *cached = None;
        let result = analyze().await;
        if let Ok(text) = &result
            && !text.trim().is_empty()
            && text.len() <= MAX_TEXT_BYTES
        {
            *cached = Some(CachedText {
                text: text.clone(),
                expires_at: Instant::now() + TTL,
            });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn image(byte: u8) -> VisionImage {
        use base64::Engine;
        use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
        use std::io::Cursor;
        let pixels = ImageBuffer::from_pixel(1, 1, Rgba([byte, byte, byte, 255]));
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(pixels)
            .write_to(&mut bytes, ImageFormat::Png)
            .expect("测试 PNG 应可编码");
        VisionImage {
            url: format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
            ),
        }
    }

    fn test_key() -> CacheKey {
        key(
            ReplyScope::Private(1),
            1,
            &[image(1)],
            "看看",
            b"provider-1",
        )
        .unwrap()
    }

    #[test]
    fn keys_isolate_bytes_order_question_scope_epoch_and_provider() {
        let base = key(
            ReplyScope::Private(1),
            1,
            &[image(1), image(2)],
            "看看",
            b"p1",
        )
        .unwrap();
        let cases = [
            key(
                ReplyScope::Private(1),
                1,
                &[image(2), image(1)],
                "看看",
                b"p1",
            ),
            key(
                ReplyScope::Private(1),
                1,
                &[image(1), image(3)],
                "看看",
                b"p1",
            ),
            key(
                ReplyScope::Private(1),
                1,
                &[image(1), image(2)],
                "读字",
                b"p1",
            ),
            key(
                ReplyScope::Group(1),
                1,
                &[image(1), image(2)],
                "看看",
                b"p1",
            ),
            key(
                ReplyScope::Private(2),
                1,
                &[image(1), image(2)],
                "看看",
                b"p1",
            ),
            key(
                ReplyScope::Private(1),
                2,
                &[image(1), image(2)],
                "看看",
                b"p1",
            ),
            key(
                ReplyScope::Private(1),
                1,
                &[image(1), image(2)],
                "看看",
                b"p2",
            ),
        ];
        for different in cases {
            assert_ne!(Some(base), different);
        }
        assert_eq!(
            Some(base),
            key(
                ReplyScope::Private(1),
                1,
                &[image(1), image(2)],
                "看看",
                b"p1"
            )
        );
        let five_a = [image(1), image(2), image(3), image(4), image(5)];
        let five_b = [image(1), image(2), image(3), image(4), image(6)];
        assert_ne!(
            key(ReplyScope::Private(1), 1, &five_a, "看看", b"p1"),
            key(ReplyScope::Private(1), 1, &five_b, "看看", b"p1")
        );
        assert!(key(ReplyScope::Private(1), 1, &[], "看看", b"p1").is_none());
        assert!(
            key(
                ReplyScope::Private(1),
                1,
                &[VisionImage {
                    url: "https://example.com/image.png".into()
                }],
                "看看",
                b"p1"
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn repeated_and_concurrent_requests_call_provider_once() {
        let cache = AnalysisCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = Arc::clone(&calls);
        let second_calls = Arc::clone(&calls);
        let (a, b) = tokio::join!(
            cache.get_or_analyze(test_key(), move || async move {
                first_calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok("一只猫".to_string())
            }),
            cache.get_or_analyze(test_key(), move || async move {
                second_calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok("一只猫".to_string())
            })
        );
        assert_eq!(a.unwrap(), "一只猫");
        assert_eq!(b.unwrap(), "一只猫");
        let third_calls = Arc::clone(&calls);
        assert_eq!(
            cache
                .get_or_analyze(test_key(), move || async move {
                    third_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("不应调用".to_string())
                })
                .await
                .unwrap(),
            "一只猫"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expired_failed_empty_and_large_results_are_retried() {
        let cache = AnalysisCache::default();
        let key = test_key();
        assert!(
            cache
                .get_or_analyze(key, || async { Err(anyhow!("timeout")) })
                .await
                .is_err()
        );
        assert_eq!(
            cache
                .get_or_analyze(key, || async { Ok(String::new()) })
                .await
                .unwrap(),
            ""
        );
        let large = "x".repeat(MAX_TEXT_BYTES + 1);
        assert_eq!(
            cache
                .get_or_analyze(key, || async { Ok(large.clone()) })
                .await
                .unwrap(),
            large
        );
        assert_eq!(
            cache
                .get_or_analyze(key, || async { Ok("old".into()) })
                .await
                .unwrap(),
            "old"
        );
        let slot = cache.slot(key).await.unwrap();
        slot.lock().await.as_mut().unwrap().expires_at = Instant::now() - Duration::from_secs(1);
        assert_eq!(
            cache
                .get_or_analyze(key, || async { Ok("new".into()) })
                .await
                .unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn cancelled_owner_releases_single_flight_for_retry() {
        let cache = Arc::new(AnalysisCache::default());
        let started = Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn({
            let cache = Arc::clone(&cache);
            let started = Arc::clone(&started);
            async move {
                cache
                    .get_or_analyze(test_key(), || async {
                        started.notify_one();
                        std::future::pending::<Result<String>>().await
                    })
                    .await
            }
        });
        started.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            cache
                .get_or_analyze(test_key(), || async { Ok("retried".into()) })
                .await
                .unwrap(),
            "retried"
        );
    }

    #[tokio::test]
    async fn cache_capacity_and_active_slots_stay_bounded() {
        let cache = AnalysisCache::default();
        for epoch in 0..(MAX_ENTRIES as u64 + 10) {
            let key = CacheKey {
                epoch,
                ..test_key()
            };
            cache
                .get_or_analyze(key, || async { Ok("text".into()) })
                .await
                .unwrap();
        }
        assert_eq!(cache.slots.lock().await.len(), MAX_ENTRIES);
        let mut active = Vec::new();
        for epoch in 1000..1000 + MAX_ENTRIES as u64 {
            active.push(
                cache
                    .slot(CacheKey {
                        epoch,
                        ..test_key()
                    })
                    .await
                    .unwrap(),
            );
        }
        assert!(
            cache
                .slot(CacheKey {
                    epoch: 2000,
                    ..test_key()
                })
                .await
                .is_none()
        );
        assert_eq!(cache.slots.lock().await.len(), MAX_ENTRIES);
    }
}

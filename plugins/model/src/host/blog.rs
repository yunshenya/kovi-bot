// SPDX-License-Identifier: GPL-3.0-only
//! 宿主侧的博客创作后端（surf `BlogProvider` 的执行端）。
//!
//! 分工和 `search` / `threat_intel` 一样：surf 只定义契约与参数校验，HTTP、
//! 凭据、压缩、配额都留在这边。博客是另一台机器上的站点，按 `[blog].base_url`
//! 走公网 HTTPS。
//!
//! 三条硬约束：
//! 1. 令牌只从环境变量读（`[blog].token_env` 指的那个），不落配置文件、不落日志；
//! 2. 图片先压到博客的 5 MB 上传上限以内再发，超尺寸的按长边 2048 缩小重编码；
//! 3. 每类内容有每日额度，额度与天数在进程内记账——博客侧还有自己的限流兜底。

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use serde_json::{Value, json};
use surf::blog::{ArticleDraft, BlogFuture, BlogProvider, MomentDraft, QuoteDraft, Receipt};
use surf::qq_port::ImageBytes;

/// 博客 `/api/upload` 的单张上限（与 `routes::upload::MAX_SIZE` 一致）。
const UPLOAD_LIMIT_BYTES: usize = 5 * 1024 * 1024;
/// 小于这个体积且格式浏览器都认的图原样上传，避免二次压缩损画质。
const PASSTHROUGH_LIMIT_BYTES: usize = 4 * 1024 * 1024;
/// 重编码时最长边压到多少像素。
const MAX_IMAGE_EDGE: u32 = 2048;

/// 安装博客后端。没开、没令牌、地址不合法时都**不装**（工具会明确报“没开启”），
/// 并且把原因写进启动日志——静默不装会让人以为功能坏了。
pub(crate) fn install() {
    let config = crate::config::get();
    let blog = config.blog();
    if !blog.enabled() {
        return;
    }
    let Some(base_url) = normalize_base_url(blog.base_url()) else {
        kovi::log::warn!(
            "[blog] base_url 不合法（{}）：要 https://（只有本机回环可以用 http://，令牌在 Bearer 头里），创作工具保持关闭",
            blog.base_url()
        );
        return;
    };
    let token = match std::env::var(blog.token_env()) {
        Ok(token) if !token.trim().is_empty() => token.trim().to_string(),
        _ => {
            kovi::log::warn!(
                "[blog] 环境变量 {} 没有值，创作工具保持关闭",
                blog.token_env()
            );
            return;
        }
    };
    let client = match reqwest::Client::builder()
        .timeout(blog.request_timeout())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            kovi::log::warn!("[blog] HTTP 客户端建不起来（{error}），创作工具保持关闭");
            return;
        }
    };
    let host = HostBlog {
        client,
        base_url,
        token,
        max_images: blog.max_images(),
        limits: DailyLimits {
            moments: blog.max_moments_per_day(),
            articles: blog.max_articles_per_day(),
            quotes: blog.max_quotes_per_day(),
            uploads: upload_limit(blog.max_moments_per_day(), blog.max_images()),
        },
        quota: Mutex::new(Quota::default()),
    };
    if surf::blog::install(std::sync::Arc::new(host)) {
        kovi::log::info!("[blog] 创作后端已安装");
    } else {
        kovi::log::warn!("[blog] 创作后端已安装过，本次忽略");
    }
}

/// 每日额度配置（从 `[blog]` 读进来后就不再变化）。
#[derive(Clone, Copy)]
struct DailyLimits {
    moments: u32,
    articles: u32,
    quotes: u32,
    /// 上传图片：没有单独的配置项，按"每天最多几条说说 × 每条最多几张图"算，
    /// 正常发说说永远用不完，但一次跑偏的回合也传不上去成百张。
    uploads: u32,
}

fn upload_limit(moments: u32, max_images: usize) -> u32 {
    moments.saturating_mul(u32::try_from(max_images).unwrap_or(u32::MAX))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentKind {
    Moment,
    Article,
    Quote,
    Upload,
}

impl ContentKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Moment => "说说",
            Self::Article => "文章草稿",
            Self::Quote => "摘抄",
            Self::Upload => "图片上传",
        }
    }
}

#[derive(Default)]
struct Quota {
    day: String,
    moments: u32,
    articles: u32,
    quotes: u32,
    uploads: u32,
}

impl Quota {
    fn ensure(&mut self, kind: ContentKind, max: u32) -> Result<(), String> {
        let today = beijing_day_key();
        if self.day != today {
            *self = Self {
                day: today,
                ..Self::default()
            };
        }
        let used = match kind {
            ContentKind::Moment => self.moments,
            ContentKind::Article => self.articles,
            ContentKind::Quote => self.quotes,
            ContentKind::Upload => self.uploads,
        };
        if used >= max {
            return Err(format!(
                "今天的{}额度用完了（每天最多 {max} 条），明天再发",
                kind.label()
            ));
        }
        Ok(())
    }

    fn record(&mut self, kind: ContentKind) {
        match kind {
            ContentKind::Moment => self.moments = self.moments.saturating_add(1),
            ContentKind::Article => self.articles = self.articles.saturating_add(1),
            ContentKind::Quote => self.quotes = self.quotes.saturating_add(1),
            ContentKind::Upload => self.uploads = self.uploads.saturating_add(1),
        }
    }
}

/// 北京时间的日期键。内容时间戳是 UTC，直接用 UTC 切日会让凌晨 0–8 点的
/// 额度落在前一天（与博客统计同一套口径）。
pub(crate) fn beijing_day_key() -> String {
    (chrono::Utc::now() + chrono::Duration::hours(8))
        .format("%Y-%m-%d")
        .to_string()
}

struct HostBlog {
    client: reqwest::Client,
    base_url: String,
    token: String,
    max_images: usize,
    limits: DailyLimits,
    quota: Mutex<Quota>,
}

impl HostBlog {
    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn daily_max(&self, kind: ContentKind) -> u32 {
        match kind {
            ContentKind::Moment => self.limits.moments,
            ContentKind::Article => self.limits.articles,
            ContentKind::Quote => self.limits.quotes,
            ContentKind::Upload => self.limits.uploads,
        }
    }

    fn ensure_quota(&self, kind: ContentKind) -> Result<(), String> {
        let mut quota = self
            .quota
            .lock()
            .map_err(|_| "每日额度记账锁被毒化".to_string())?;
        quota.ensure(kind, self.daily_max(kind))
    }

    fn record_success(&self, kind: ContentKind) {
        if let Ok(mut quota) = self.quota.lock() {
            quota.record(kind);
        }
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, String> {
        self.send(self.client.post(self.url(path)).json(body)).await
    }

    /// 后端只安装一次。每次写入都在请求发出前复核开关，图片压缩期间的关闭也能生效。
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, String> {
        if !crate::config::get().blog().enabled() {
            return Err("博客创作已关闭，本次未发送".into());
        }
        let response = request
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| format!("连不上博客（{}）：{error}", self.base_url))?;
        read_json(response).await
    }
}

impl BlogProvider for HostBlog {
    fn post_moment<'a>(&'a self, draft: &'a MomentDraft) -> BlogFuture<'a, Receipt> {
        Box::pin(async move {
            if draft.images.len() > self.max_images {
                return Err(format!("一条说说最多 {} 张图", self.max_images));
            }
            self.ensure_quota(ContentKind::Moment)?;
            let body = json!({
                "content": draft.content,
                "images": draft.images,
                "mood": draft.mood,
                "place": draft.place,
                "client_id": draft.client_id,
            });
            let value = self.post_json("/api/moments", &body).await?;
            let id = id_string(value.get("item").and_then(|item| item.get("id")));
            if id.is_empty() {
                return Err("博客返回里没有说说 id".to_string());
            }
            self.record_success(ContentKind::Moment);
            Ok(Receipt {
                id,
                url: format!("{}/moments", self.base_url),
            })
        })
    }

    fn upload_image<'a>(&'a self, image: &'a ImageBytes) -> BlogFuture<'a, String> {
        Box::pin(async move {
            self.ensure_quota(ContentKind::Upload)?;
            let (mime, bytes) = prepare_image(&image.mime, &image.base64)?;
            let boundary = format!(
                "yunxi-{}-{}",
                std::process::id(),
                BOUNDARY_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let filename = format!("image.{}", ext_for_mime(&mime));
            let body = multipart_body(&boundary, "file", &filename, &mime, &bytes);
            let request = self
                .client
                .post(self.url("/api/upload"))
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body);
            let value = self.send(request).await?;
            let url = value
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if !url.starts_with("/uploads/") {
                return Err(format!("博客返回的图片地址不合法：{url}"));
            }
            self.record_success(ContentKind::Upload);
            Ok(url)
        })
    }

    fn create_article<'a>(&'a self, draft: &'a ArticleDraft) -> BlogFuture<'a, Receipt> {
        Box::pin(async move {
            self.ensure_quota(ContentKind::Article)?;
            // `draft: true` 是双保险：writer 令牌在服务端也会被强制成草稿，
            // 万一以后有人把完整令牌填进来，这里也不该直接把文章发出去。
            let body = json!({
                "title": draft.title,
                "content": draft.content,
                "summary": draft.summary,
                "category": draft.category,
                "tags": draft.tags,
                "draft": true,
                "encrypted": false,
                "pinned": false,
            });
            let value = self.post_json("/api/articles", &body).await?;
            let id = id_string(value.get("id"));
            if id.is_empty() {
                return Err("博客返回里没有文章 id".to_string());
            }
            self.record_success(ContentKind::Article);
            Ok(Receipt {
                url: format!("{}/#/editor/{id}", self.base_url),
                id,
            })
        })
    }

    fn submit_quote<'a>(&'a self, draft: &'a QuoteDraft) -> BlogFuture<'a, Receipt> {
        Box::pin(async move {
            self.ensure_quota(ContentKind::Quote)?;
            let body = json!({
                "content": draft.content,
                "kind": draft.kind,
                "source": draft.source,
                "source_url": draft.source_url,
                "author": draft.author,
                "note": draft.note,
            });
            let value = self.post_json("/api/quotes/submit", &body).await?;
            let id = id_string(
                value
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .or_else(|| value.get("id")),
            );
            if id.is_empty() {
                return Err("博客返回里没有摘抄 id".to_string());
            }
            self.record_success(ContentKind::Quote);
            Ok(Receipt {
                id,
                url: format!("{}/quotes", self.base_url),
            })
        })
    }
}

static BOUNDARY_SEQ: AtomicU64 = AtomicU64::new(0);

/// 规整站点根地址：去掉末尾斜杠。只接受 https；明文 http 只给本机回环
/// （本地联调），因为创作令牌放在 `Authorization: Bearer` 头里。
fn normalize_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return None;
    }
    // 必须有主机名；`http://` 后面什么都没有不是合法站点。
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    if trimmed.starts_with("http://") && !is_loopback_authority(rest) {
        return None;
    }
    Some(trimmed.to_string())
}

/// `rest` 是去掉 scheme 之后的部分（`host[:port][/path]`）。
fn is_loopback_authority(rest: &str) -> bool {
    let authority = rest.split('/').next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

async fn read_json(response: reqwest::Response) -> Result<Value, String> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("读取博客响应失败：{error}"))?;
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!(
            "博客返回 HTTP {status}：{}",
            error_message(&parsed, &text)
        ));
    }
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(format!(
            "博客拒绝了这次发布：{}",
            error_message(&parsed, &text)
        ));
    }
    Ok(parsed)
}

fn error_message(parsed: &Value, raw: &str) -> String {
    let message = parsed
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("error").and_then(Value::as_str))
        .unwrap_or("")
        .trim();
    if !message.is_empty() {
        return message.to_string();
    }
    let clipped: String = raw.chars().take(200).collect();
    if clipped.trim().is_empty() {
        "（没有返回内容）".to_string()
    } else {
        clipped
    }
}

/// JSON 里的 id 可能是数字也可能是字符串，统一成字符串给模型看。
fn id_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(text)) => text.trim().to_string(),
        _ => String::new(),
    }
}

/// 把 QQ 图片按博客的上传上限处理成 `(mime, bytes)`。
///
/// 小图原样传；大图解码后按长边 2048 缩小、重编码成 JPEG。解不开的图直接
/// 报错——「传一张坏图上去」比「说图片太大」更难排查。
fn prepare_image(mime: &str, base64: &str) -> Result<(String, Vec<u8>), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64.trim())
        .map_err(|error| format!("图片数据不是合法 base64：{error}"))?;
    if bytes.is_empty() {
        return Err("图片数据是空的".to_string());
    }
    let mime = normalize_mime(mime, &bytes);
    if bytes.len() <= PASSTHROUGH_LIMIT_BYTES
        && matches!(
            mime.as_str(),
            "image/jpeg" | "image/png" | "image/webp" | "image/gif"
        )
    {
        // 原样上传也要确认它真的是图片：博客虽然会再校验一次，但本地先拦下能
        // 给出一句「这不是图片」，而不是让主人等一个 HTTP 400。
        if image::guess_format(&bytes).is_ok() {
            return Ok((mime, bytes));
        }
        return Err("图片数据不是能识别的图片格式".to_string());
    }
    compress_image(&bytes)
}

/// 解码 → 长边压到 2048 → 重编码 JPEG。解不开就明确报错。
fn compress_image(bytes: &[u8]) -> Result<(String, Vec<u8>), String> {
    let decoded = image::load_from_memory(bytes)
        .map_err(|error| format!("图片解不开，传不上去（{error}）"))?;
    let resized = if decoded.width() > MAX_IMAGE_EDGE || decoded.height() > MAX_IMAGE_EDGE {
        decoded.resize(
            MAX_IMAGE_EDGE,
            MAX_IMAGE_EDGE,
            image::imageops::FilterType::Triangle,
        )
    } else {
        decoded
    };
    let mut encoded = Vec::new();
    resized
        .write_to(
            &mut std::io::Cursor::new(&mut encoded),
            image::ImageFormat::Jpeg,
        )
        .map_err(|error| format!("图片重编码失败：{error}"))?;
    if encoded.len() > UPLOAD_LIMIT_BYTES {
        return Err(format!(
            "图片压缩后还是超过博客的 {} MB 上限",
            UPLOAD_LIMIT_BYTES / 1024 / 1024
        ));
    }
    Ok(("image/jpeg".to_string(), encoded))
}

fn normalize_mime(mime: &str, bytes: &[u8]) -> String {
    let trimmed = mime.trim().to_ascii_lowercase();
    if trimmed.starts_with("image/") {
        return trimmed;
    }
    sniff_mime(bytes).unwrap_or("image/jpeg").to_string()
}

fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes).ok()? {
        image::ImageFormat::Png => Some("image/png"),
        image::ImageFormat::Jpeg => Some("image/jpeg"),
        image::ImageFormat::WebP => Some("image/webp"),
        image::ImageFormat::Gif => Some("image/gif"),
        _ => None,
    }
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "jpg",
    }
}

/// 手写 multipart/form-data body。
///
/// 字段固定只有一个 `file`，用 reqwest 的 multipart feature 要新拉一串传递依赖；
/// 这个格式小到可以自证，单测直接对拍 body 字节。
fn multipart_body(
    boundary: &str,
    field: &str,
    filename: &str,
    mime: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
        let image =
            image::DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(width, height, |_, _| {
                image::Rgb([200, 120, 90])
            }));
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("测试图应能编码");
        bytes
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image =
            image::DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(width, height, |x, y| {
                image::Rgb([(x % 256) as u8, (y % 256) as u8, 64])
            }));
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("测试图应能编码");
        bytes
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn base_url_requires_scheme_and_host() {
        assert_eq!(
            normalize_base_url(" https://yunshen.life/ ").as_deref(),
            Some("https://yunshen.life")
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080/"),
            Some("http://127.0.0.1:8080".into())
        );
        assert!(normalize_base_url("").is_none());
        assert!(normalize_base_url("yunshen.life").is_none());
        assert!(normalize_base_url("ftp://yunshen.life").is_none());
        assert!(normalize_base_url("https:///path").is_none());
    }

    /// 变异：把 `PASSTHROUGH_LIMIT_BYTES` 判断删掉 ⇒ 小图被重编码，字节不相等，红。
    #[test]
    fn small_images_pass_through_unchanged() {
        let bytes = jpeg_bytes(16, 16);
        let (mime, out) = prepare_image("image/jpeg", &b64(&bytes)).expect("小图应直接通过");
        assert_eq!(mime, "image/jpeg");
        assert_eq!(out, bytes);
    }

    /// 变异：把 resize 的边界去掉 ⇒ 输出尺寸仍 > 2048，红。
    #[test]
    fn oversized_images_are_downscaled_and_reencoded() {
        let bytes = png_bytes(3000, 64);
        let (mime, out) = compress_image(&bytes).expect("大图应能压缩");
        assert_eq!(mime, "image/jpeg");
        let decoded = image::load_from_memory(&out).expect("输出应是可解码的 JPEG");
        assert!(
            decoded.width() <= MAX_IMAGE_EDGE && decoded.height() <= MAX_IMAGE_EDGE,
            "长边应压到 {MAX_IMAGE_EDGE} 以内，实际 {}x{}",
            decoded.width(),
            decoded.height()
        );
    }

    /// 变异：把 `guess_format` 校验删掉 ⇒ 非图片被当图片上传，红。
    #[test]
    fn broken_image_data_is_reported_not_swallowed() {
        let error = prepare_image("image/jpeg", "这不是base64").unwrap_err();
        assert!(error.contains("base64"), "{error}");
        let error = prepare_image("image/png", &b64(b"not an image")).unwrap_err();
        assert!(error.contains("不是能识别的图片"), "{error}");
    }

    #[test]
    fn mime_is_sniffed_when_missing() {
        let bytes = png_bytes(8, 8);
        let (mime, _) = prepare_image("", &b64(&bytes)).expect("应能识别 PNG");
        assert_eq!(mime, "image/png");
    }

    #[test]
    fn multipart_body_has_one_file_field() {
        let body = multipart_body("XyZ", "file", "image.jpg", "image/jpeg", b"abc");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("--XyZ\r\n"), "{text}");
        assert!(text.contains("name=\"file\""), "{text}");
        assert!(text.contains("filename=\"image.jpg\""), "{text}");
        assert!(
            text.contains("Content-Type: image/jpeg\r\n\r\nabc"),
            "{text}"
        );
        assert!(text.ends_with("\r\n--XyZ--\r\n"), "{text}");
    }

    #[test]
    fn ids_accept_numbers_and_strings() {
        assert_eq!(id_string(Some(&json!(12))), "12");
        assert_eq!(id_string(Some(&json!("34"))), "34");
        assert_eq!(id_string(None), "");
    }

    #[test]
    fn disabling_blog_stops_existing_client_writes() {
        use crate::config;
        use std::sync::Arc;

        struct Restore(config::ModelConfig);
        impl Drop for Restore {
            fn drop(&mut self) {
                config::install(self.0.clone()).expect("还原配置");
            }
        }
        let _guard = config::config_test_lock();
        let _restore = Restore(config::get());
        config::install(kovi::toml::from_str("[blog]\nenabled = true").unwrap()).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let calls = Arc::new(AtomicU64::new(0));
            let count = Arc::clone(&calls);
            let app = axum::Router::new().fallback(move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"item": {"id": 7}, "url": "/uploads/test.png"}))
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let host = HostBlog {
                client: reqwest::Client::new(),
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                token: "test".into(),
                max_images: 1,
                limits: DailyLimits {
                    moments: 2,
                    articles: 1,
                    quotes: 1,
                    uploads: 1,
                },
                quota: Mutex::default(),
            };
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let draft = MomentDraft {
                content: "测试".into(),
                images: Vec::new(),
                mood: String::new(),
                place: String::new(),
                client_id: "test".into(),
            };
            assert_eq!(host.post_moment(&draft).await.unwrap().id, "7");
            config::install(config::ModelConfig::default()).unwrap();
            let image = ImageBytes {
                mime: "image/png".into(),
                base64: b64(&png_bytes(8, 8)),
            };
            let moment = host.post_moment(&draft).await;
            let upload = host.upload_image(&image).await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(moment.unwrap_err().contains("已关闭"));
            assert!(upload.unwrap_err().contains("已关闭"));
            server.abort();
        });
    }

    /// 令牌放在 Bearer 头里：公网地址只收 https，明文 http 只给本机回环。
    ///
    /// 变异：去掉 `normalize_base_url` 里的 `is_loopback_authority` 那道判断 ⇒
    /// `http://yunshen.life` 被接受 ⇒ 本条红。
    #[test]
    fn plain_http_is_only_accepted_for_loopback() {
        assert!(normalize_base_url("http://yunshen.life").is_none());
        assert!(normalize_base_url("http://127.0.0.1.example.com").is_none());
        assert!(normalize_base_url("http://user@127.0.0.1@evil.example").is_none());
        assert_eq!(
            normalize_base_url("http://localhost:8080/").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(
            normalize_base_url("http://[::1]:8080").as_deref(),
            Some("http://[::1]:8080")
        );
    }

    /// 上传图片也有每日额度，而且在压缩、连博客之前就拦下。
    ///
    /// 变异：去掉 `upload_image` 开头的 `ensure_quota(ContentKind::Upload)` ⇒
    /// 走到解码/联网那一步，报的不是额度 ⇒ 本条红。
    #[tokio::test]
    async fn image_upload_stops_at_its_daily_quota() {
        assert_eq!(upload_limit(10, 9), 90);
        let host = HostBlog {
            client: reqwest::Client::new(),
            base_url: "http://127.0.0.1:9".into(),
            token: "t".into(),
            max_images: 9,
            limits: DailyLimits {
                moments: 0,
                articles: 0,
                quotes: 0,
                uploads: upload_limit(0, 9),
            },
            quota: Mutex::new(Quota::default()),
        };
        let image = ImageBytes {
            mime: "image/png".into(),
            base64: b64(b"not really a png"),
        };
        let error = host.upload_image(&image).await.unwrap_err();
        assert!(error.contains("额度用完了"), "{error}");
    }

    /// 变异：把额度判断改成 `>` 或去掉 ⇒ 这条红。
    #[test]
    fn quota_stops_at_the_daily_cap_and_resets_next_day() {
        let mut quota = Quota::default();
        assert!(quota.ensure(ContentKind::Moment, 2).is_ok());
        quota.record(ContentKind::Moment);
        assert!(quota.ensure(ContentKind::Moment, 2).is_ok());
        quota.record(ContentKind::Moment);
        let error = quota.ensure(ContentKind::Moment, 2).unwrap_err();
        assert!(error.contains("额度用完了"), "{error}");
        // 另一类内容不受影响
        assert!(quota.ensure(ContentKind::Quote, 1).is_ok());
        // 换一天自动清零
        quota.day = "2000-01-01".to_string();
        assert!(quota.ensure(ContentKind::Moment, 2).is_ok());
    }

    #[test]
    fn error_message_prefers_structured_field() {
        let parsed = json!({"ok": false, "code": "forbidden", "message": "创作令牌只能发布内容"});
        assert_eq!(error_message(&parsed, "raw body"), "创作令牌只能发布内容");
        assert_eq!(error_message(&Value::Null, "raw body"), "raw body");
        assert_eq!(error_message(&Value::Null, ""), "（没有返回内容）");
    }

    #[test]
    fn beijing_day_key_is_a_plain_date() {
        let key = beijing_day_key();
        assert_eq!(key.len(), 10, "{key}");
        assert_eq!(key.matches('-').count(), 2, "{key}");
    }
}

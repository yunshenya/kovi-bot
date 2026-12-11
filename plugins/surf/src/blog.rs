// SPDX-License-Identifier: GPL-3.0-only
//! 创作工具（`blog_*` / `qzone_*`）的契约层：参数校验与工具边界。
//!
//! 和 `search` / `threat_intel` 同一形状：surf 只做**纯逻辑**（长度、格式、
//! 枚举、来源校验），HTTP、凭据、配额都在宿主（`plugins/model/src/host/blog.rs`）。
//! 没装后端时工具返回可读错误，而不是假装发过。
//!
//! 为什么校验必须在这层做：宿主拿到的 [`MomentDraft`] / [`ArticleDraft`] /
//! [`QuoteDraft`] 只能由这里的构造函数产生，模型给的任意字符串进不来。QQ 空间
//! 那条路也一样——`QqPort::post_qzone` 入口的正文与图片张数已经过这里。
//!
//! 创作与发送的区别：这些工具**不改会话状态、不占用发送闸门**，但全部只在
//! 主人私聊里可用（由 `tools::authoring_key` 把关）。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use crate::js::Val;
use crate::qq_port::ImageBytes;

/// 发一条说说（博客）。
pub const POST_MOMENT_TOOL: &str = "blog_post_moment";
/// 把当前会话里的一张图片传到博客，返回站内地址。
pub const UPLOAD_IMAGE_TOOL: &str = "blog_upload_image";
/// 建一篇博客文章草稿（主人在编辑器里改完再提交）。
pub const CREATE_ARTICLE_TOOL: &str = "blog_create_article";
/// 投一条摘抄，等主人在后台通过。
pub const SUBMIT_QUOTE_TOOL: &str = "blog_submit_quote";
/// 发一条 QQ 空间说说（NapCat `send_qzone_msg`）。
pub const QZONE_POST_TOOL: &str = "qzone_post_moment";
/// 删一条 QQ 空间说说（NapCat `delete_qzone_msg`）。
pub const QZONE_DELETE_TOOL: &str = "qzone_delete_moment";

/// 博客创作工具（需要 `[blog] enabled`）。
pub const BLOG_TOOLS: [&str; 4] = [
    POST_MOMENT_TOOL,
    UPLOAD_IMAGE_TOOL,
    CREATE_ARTICLE_TOOL,
    SUBMIT_QUOTE_TOOL,
];

/// QQ 空间工具（需要 `[qzone] enabled`）。
pub const QZONE_TOOLS: [&str; 2] = [QZONE_POST_TOOL, QZONE_DELETE_TOOL];

/// 这个工具名是不是创作工具（博客或 QQ 空间）。allowlist 用它一处接住两组名字，
/// 避免「schema 里有、执行时被 fail-closed 拒掉」那种隐蔽漏配。
pub fn is_authoring_tool(name: &str) -> bool {
    BLOG_TOOLS.contains(&name) || QZONE_TOOLS.contains(&name)
}

/// 说说正文上限。与博客 `routes::moments::CONTENT_MAX` 对齐；这里先挡一次，
/// 免得把一整段聊天记录发上去再等 400。
pub const MAX_MOMENT_CHARS: usize = 1000;
/// 文章正文上限（字符）。博客侧是 500 KB 字节，这里按 UTF-8 中文最坏情况
/// 留足余量，但仍然把「一次塞进来几十万字」挡在模型回合里。
pub const MAX_ARTICLE_CHARS: usize = 200_000;
/// 摘抄正文上限，与博客 `routes::quotes::CONTENT_MAX` 对齐。
pub const MAX_QUOTE_CHARS: usize = 2000;
/// 文章标题上限，与博客 `articles.title` 列宽一致。
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_SUMMARY_CHARS: usize = 500;
pub const MAX_CATEGORY_CHARS: usize = 64;
pub const MAX_TAG_CHARS: usize = 32;
pub const MAX_TAGS: usize = 10;
pub const MAX_SOURCE_CHARS: usize = 300;
pub const MAX_SOURCE_URL_CHARS: usize = 500;
pub const MAX_AUTHOR_CHARS: usize = 128;
pub const MAX_NOTE_CHARS: usize = 500;
pub const MAX_KIND_CHARS: usize = 32;
/// 单条内容最多配几张图。与博客说说的九宫格一致。
pub const MAX_IMAGES: usize = 9;
/// 说说地点的长度上限，与博客 `moments.place` 列宽一致。
pub const MAX_PLACE_CHARS: usize = 64;

/// 心情键名。与博客 `routes::moments::MOODS` 完全一致（存键名不存 emoji）。
pub const MOODS: [&str; 8] = [
    "happy",
    "calm",
    "excited",
    "tired",
    "sad",
    "love",
    "thinking",
    "speechless",
];

/// 一条待发布的说说。字段已经归一化：正文 trim 过、图片去重、心情在白名单里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MomentDraft {
    pub content: String,
    pub images: Vec<String>,
    pub mood: String,
    pub place: String,
    /// 幂等键：模型没给就按内容与当天日期派生（同一天同一份说说得到同一个键）。
    /// 博客按 `(user_id, client_id)` 去重，超时后原样重试不会发两条。
    pub client_id: String,
}

/// 一篇待创建的文章草稿。**博客侧会强制 `status=draft`**：她只是起草，
/// 发布权在主人手里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArticleDraft {
    pub title: String,
    pub content: String,
    pub summary: String,
    pub category: String,
    pub tags: Vec<String>,
}

/// 一条待审的摘抄。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteDraft {
    pub content: String,
    pub kind: String,
    pub source: String,
    pub source_url: Option<String>,
    pub author: String,
    pub note: String,
}

/// 一次成功发布的回执。`url` 是给主人点开看的地址；拿不到就空串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub id: String,
    pub url: String,
}

pub type BlogFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// 宿主实现的博客后端（HTTP、凭据、配额都在那边）。
pub trait BlogProvider: Send + Sync {
    fn post_moment<'a>(&'a self, draft: &'a MomentDraft) -> BlogFuture<'a, Receipt>;

    /// 上传一张图片，返回站内地址（`/uploads/...`）。
    fn upload_image<'a>(&'a self, image: &'a ImageBytes) -> BlogFuture<'a, String>;

    fn create_article<'a>(&'a self, draft: &'a ArticleDraft) -> BlogFuture<'a, Receipt>;

    fn submit_quote<'a>(&'a self, draft: &'a QuoteDraft) -> BlogFuture<'a, Receipt>;
}

static PROVIDER: OnceLock<Arc<dyn BlogProvider>> = OnceLock::new();

/// 安装宿主后端。进程内只装一次；第二次返回 `false`，避免两个宿主抢同一进程。
pub fn install(provider: Arc<dyn BlogProvider>) -> bool {
    PROVIDER.set(provider).is_ok()
}

pub fn provider() -> Option<&'static Arc<dyn BlogProvider>> {
    PROVIDER.get()
}

/// 没装后端时的统一说法。和 `search` 一样：说清「没开」，不说「失败」。
pub const DISABLED_ERROR: &str = "创作功能没开启：宿主没有装博客后端（[blog] enabled = false）。这轮不要重试，如实告诉主人没发出去。";

fn required_text(args: &Val, key: &str) -> String {
    args.get(key).to_string_or_empty().trim().to_string()
}

fn optional_text(args: &Val, key: &str) -> String {
    required_text(args, key)
}

/// 读一个字符串数组：去空白、丢空串、去重（保序）。
fn text_list(args: &Val, key: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(items) = args.get(key).as_array() else {
        return out;
    };
    for item in items {
        let value = item.to_string_or_empty().trim().to_string();
        if value.is_empty() || out.iter().any(|existing| existing == &value) {
            continue;
        }
        out.push(value);
    }
    out
}

fn too_long(value: &str, max: usize, what: &str) -> Option<String> {
    let chars = value.chars().count();
    (chars > max).then(|| format!("{what}最多 {max} 字，现在是 {chars} 字"))
}

/// 校验并归一化一条说说。
///
/// 纯图说说（正文为空、有图）合法；正文和图片都空时报错。`now` 只用来给
/// 缺省的幂等键定日期。
pub fn normalize_moment(args: &Val, now: f64) -> Result<MomentDraft, String> {
    let content = required_text(args, "content");
    if let Some(error) = too_long(&content, MAX_MOMENT_CHARS, "说说正文") {
        return Err(error);
    }
    let images = text_list(args, "images");
    if images.len() > MAX_IMAGES {
        return Err(format!("一条说说最多 {MAX_IMAGES} 张图"));
    }
    for url in &images {
        // 与博客 `routes::moments::normalize` 同一套白名单：只收站内上传目录。
        if !url.starts_with("/uploads/")
            || url.contains("..")
            || url.contains("/.tmp/")
            || url.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(
                "图片地址不合法：只接受先调 blog_upload_image 得到的 /uploads/ 地址".into(),
            );
        }
    }
    let mood = required_text(args, "mood");
    if !mood.is_empty() && !MOODS.contains(&mood.as_str()) {
        return Err(format!("心情不在可选范围内：{}", MOODS.join(" / ")));
    }
    let place = optional_text(args, "place");
    if let Some(error) = too_long(&place, MAX_PLACE_CHARS, "地点") {
        return Err(error);
    }
    if content.is_empty() && images.is_empty() {
        return Err("说点什么，或者配一张图吧".into());
    }
    let client_id = match required_text(args, "clientId") {
        raw if raw.is_empty() => derived_client_id(&content, &images, &mood, &place, now),
        raw => normalize_client_id(&raw)?,
    };
    Ok(MomentDraft {
        content,
        images,
        mood,
        place,
        client_id,
    })
}

/// 幂等键：只收 ASCII 字母数字与 `-` `_`，最长 64（博客侧同一口径）。
fn normalize_client_id(raw: &str) -> Result<String, String> {
    if raw.len() > 64
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("clientId 格式不合法（只收字母数字与 - _，最长 64）".into());
    }
    Ok(raw.to_string())
}

/// 模型没给 clientId 时的幂等键：内容 + 北京时间当天日期的 UUID v5。
///
/// 以前每次都生成随机 UUID：请求在博客落库之后、响应回来之前超时，工具报
/// "没发出去"，模型原样重试就拿到另一个键，博客上多出一条重复说说。
/// 带上日期是为了隔天再发同样的话不会被当成重放吞掉。
fn derived_client_id(
    content: &str,
    images: &[String],
    mood: &str,
    place: &str,
    now: f64,
) -> String {
    let day = crate::export::today_key(now);
    let material = format!(
        "moment\n{day}\n{content}\n{}\n{mood}\n{place}",
        images.join("\n")
    );
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, material.as_bytes())
        .simple()
        .to_string()
}

/// 校验并归一化一篇待创建的文章草稿。
pub fn normalize_article(args: &Val) -> Result<ArticleDraft, String> {
    let title = required_text(args, "title");
    if title.is_empty() {
        return Err("文章要有标题".into());
    }
    if let Some(error) = too_long(&title, MAX_TITLE_CHARS, "标题") {
        return Err(error);
    }
    let content = args.get("content").to_string_or_empty();
    let content = content.trim().to_string();
    if content.is_empty() {
        return Err("文章正文不能为空".into());
    }
    if let Some(error) = too_long(&content, MAX_ARTICLE_CHARS, "正文") {
        return Err(error);
    }
    let summary = optional_text(args, "summary");
    if let Some(error) = too_long(&summary, MAX_SUMMARY_CHARS, "摘要") {
        return Err(error);
    }
    let category = optional_text(args, "category");
    if let Some(error) = too_long(&category, MAX_CATEGORY_CHARS, "分类") {
        return Err(error);
    }
    let mut tags = text_list(args, "tags");
    tags.truncate(MAX_TAGS);
    for tag in &tags {
        if let Some(error) = too_long(tag, MAX_TAG_CHARS, "标签") {
            return Err(error);
        }
    }
    Ok(ArticleDraft {
        title,
        content,
        summary,
        category,
        tags,
    })
}

/// 校验并归一化一条摘抄投稿。
pub fn normalize_quote(args: &Val) -> Result<QuoteDraft, String> {
    let content = required_text(args, "content");
    if content.is_empty() {
        return Err("摘抄内容不能为空".into());
    }
    if let Some(error) = too_long(&content, MAX_QUOTE_CHARS, "摘抄") {
        return Err(error);
    }
    let kind = {
        let value = optional_text(args, "kind");
        if value.is_empty() {
            "摘抄".to_string()
        } else if let Some(error) = too_long(&value, MAX_KIND_CHARS, "来源类型") {
            return Err(error);
        } else {
            value
        }
    };
    let source = optional_text(args, "source");
    if let Some(error) = too_long(&source, MAX_SOURCE_CHARS, "出处") {
        return Err(error);
    }
    let source_url = optional_text(args, "sourceUrl");
    if let Some(error) = too_long(&source_url, MAX_SOURCE_URL_CHARS, "出处链接") {
        return Err(error);
    }
    if !source_url.is_empty()
        && !(source_url.starts_with("http://") || source_url.starts_with("https://"))
    {
        return Err("sourceUrl 必须是 http(s) 链接；不确定出处就别填".into());
    }
    let author = optional_text(args, "author");
    if let Some(error) = too_long(&author, MAX_AUTHOR_CHARS, "原作者") {
        return Err(error);
    }
    let note = optional_text(args, "note");
    if let Some(error) = too_long(&note, MAX_NOTE_CHARS, "备注") {
        return Err(error);
    }
    Ok(QuoteDraft {
        content,
        kind,
        source,
        source_url: (!source_url.is_empty()).then_some(source_url),
        author,
        note,
    })
}

/// 校验 QQ 空间说说的正文。图片张数由调用方先按 [`MAX_IMAGES`] 截断。
pub fn normalize_qzone_content(args: &Val) -> Result<String, String> {
    let content = required_text(args, "content");
    if content.is_empty() {
        return Err("说说正文不能为空".into());
    }
    if let Some(error) = too_long(&content, MAX_MOMENT_CHARS, "说说正文") {
        return Err(error);
    }
    Ok(content)
}

/// 校验 QQ 空间说说的图片张数（消息 id 列表）。
pub fn normalize_qzone_image_ids(args: &Val) -> Result<Vec<String>, String> {
    let ids = text_list(args, "imageMessageIds");
    if ids.len() > MAX_IMAGES {
        return Err(format!("一条说说最多 {MAX_IMAGES} 张图"));
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn val(value: serde_json::Value) -> Val {
        Val::from_json(&value)
    }

    const NOW: f64 = 1_793_000_000_000.0;

    /// 测试里大多不关心日期：固定一个 `now`。
    fn normalize_moment(args: &Val) -> Result<MomentDraft, String> {
        super::normalize_moment(args, NOW)
    }

    #[test]
    fn moment_accepts_text_only_and_fills_client_id() {
        let draft = normalize_moment(&val(json!({"content": "  今天成都下雨了  "}))).unwrap();
        assert_eq!(draft.content, "今天成都下雨了");
        assert!(draft.images.is_empty());
        assert!(!draft.client_id.is_empty());
        assert!(draft.mood.is_empty());
    }

    #[test]
    fn moment_accepts_image_only_and_rejects_empty() {
        let draft = normalize_moment(&val(
            json!({"content": "", "images": ["/uploads/202612/a.webp"]}),
        ))
        .unwrap();
        assert_eq!(draft.images, vec!["/uploads/202612/a.webp".to_string()]);
        let error = normalize_moment(&val(json!({"content": "  "}))).unwrap_err();
        assert!(error.contains("说点什么"), "{error}");
    }

    /// 变异：把 `!url.starts_with("/uploads/")` 改成放行任意地址 ⇒ 这条红。
    /// 图片地址会直接进说说页的 `<img src>`，外链与 `javascript:` 都不能收。
    #[test]
    fn moment_rejects_external_and_traversal_image_urls() {
        for url in [
            "https://evil.example/a.png",
            "javascript:alert(1)",
            "/uploads/../etc/passwd",
            "/uploads/.tmp/a.png",
        ] {
            let error =
                normalize_moment(&val(json!({"content": "x", "images": [url]}))).unwrap_err();
            assert!(error.contains("图片地址不合法"), "{url} => {error}");
        }
    }

    /// 变异：去掉 `MAX_IMAGES` 判断 ⇒ 这条红。九宫格是博客侧的硬上限。
    #[test]
    fn moment_rejects_more_than_nine_images() {
        let images: Vec<String> = (0..10).map(|i| format!("/uploads/a{i}.webp")).collect();
        let error = normalize_moment(&val(json!({"content": "x", "images": images}))).unwrap_err();
        assert!(error.contains("最多 9 张"), "{error}");
    }

    /// 变异：把 `MOODS.contains` 取反或删掉白名单 ⇒ 这条红。博客会 400，
    /// 但工具层先挡住能少一次往返，也避免她把 mood 当自由文本写。
    #[test]
    fn moment_rejects_unknown_mood() {
        let error = normalize_moment(&val(json!({"content": "x", "mood": "开心"}))).unwrap_err();
        assert!(error.contains("心情不在可选范围"), "{error}");
        assert!(normalize_moment(&val(json!({"content": "x", "mood": "calm"}))).is_ok());
    }

    /// 没给 clientId 时，同一天同一份说说得到同一个幂等键（超时重试不会发两条），
    /// 隔天或内容不同就换一个。
    ///
    /// 变异：把 `derived_client_id` 换回随机 `Uuid::new_v4()` ⇒ 第一条断言红。
    #[test]
    fn default_client_id_is_stable_for_a_retry() {
        let args = val(json!({"content": "今天成都下雨了", "mood": "calm"}));
        let first = super::normalize_moment(&args, NOW).unwrap().client_id;
        let retry = super::normalize_moment(&args, NOW + 60_000.0)
            .unwrap()
            .client_id;
        assert_eq!(first, retry, "同一天原样重试必须拿到同一个幂等键");
        let next_day = super::normalize_moment(&args, NOW + 24.0 * 60.0 * 60_000.0)
            .unwrap()
            .client_id;
        assert_ne!(first, next_day, "隔天再发同样的话不该被当成重放");
        let other = normalize_moment(&val(json!({"content": "今天成都放晴了", "mood": "calm"})))
            .unwrap()
            .client_id;
        assert_ne!(first, other);
        assert!(
            normalize_client_id(&first).is_ok(),
            "派生的键也要过博客的格式口径"
        );
    }

    /// 变异：把幂等键的 ASCII 校验删掉 ⇒ 这条红。
    #[test]
    fn client_id_only_accepts_safe_alphabet() {
        assert!(normalize_moment(&val(json!({"content": "x", "clientId": "a-1_b"}))).is_ok());
        let error =
            normalize_moment(&val(json!({"content": "x", "clientId": "有中文"}))).unwrap_err();
        assert!(error.contains("clientId 格式不合法"), "{error}");
    }

    #[test]
    fn article_requires_title_and_body() {
        assert!(normalize_article(&val(json!({"title": "  ", "content": "x"}))).is_err());
        assert!(normalize_article(&val(json!({"title": "t", "content": " "}))).is_err());
        let draft = normalize_article(&val(json!({
            "title": " 下雨天 ",
            "content": "# 正文\n\n今天……",
            "tags": ["成都", "  ", "成都", "下雨"],
            "category": "生活"
        })))
        .unwrap();
        assert_eq!(draft.title, "下雨天");
        assert_eq!(draft.tags, vec!["成都".to_string(), "下雨".to_string()]);
        assert_eq!(draft.category, "生活");
    }

    #[test]
    fn quote_requires_http_source_url() {
        assert!(normalize_quote(&val(json!({"content": "x", "sourceUrl": "ftp://a"}))).is_err());
        let draft = normalize_quote(&val(json!({
            "content": " 山有木兮木有枝 ",
            "kind": "书籍",
            "source": "越人歌",
            "sourceUrl": "https://example.com/poem",
            "author": "佚名",
            "note": "今天读到"
        })))
        .unwrap();
        assert_eq!(draft.content, "山有木兮木有枝");
        assert_eq!(draft.kind, "书籍");
        assert_eq!(
            draft.source_url.as_deref(),
            Some("https://example.com/poem")
        );
        // 不给出处链接是合法的；但给了就必须是 http(s)
        assert!(
            normalize_quote(&val(json!({"content": "x"})))
                .unwrap()
                .source_url
                .is_none()
        );
    }

    #[test]
    fn qzone_content_and_image_ids_are_bounded() {
        assert!(normalize_qzone_content(&val(json!({"content": " "}))).is_err());
        let ids: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        assert!(normalize_qzone_image_ids(&val(json!({"imageMessageIds": ids}))).is_err());
        assert_eq!(
            normalize_qzone_image_ids(&val(json!({"imageMessageIds": ["1", "2", "2"]}))).unwrap(),
            vec!["1".to_string(), "2".to_string()]
        );
    }

    #[test]
    fn provider_installs_once() {
        struct Noop;
        impl BlogProvider for Noop {
            fn post_moment<'a>(&'a self, _draft: &'a MomentDraft) -> BlogFuture<'a, Receipt> {
                Box::pin(async {
                    Ok(Receipt {
                        id: "1".into(),
                        url: String::new(),
                    })
                })
            }
            fn upload_image<'a>(&'a self, _image: &'a ImageBytes) -> BlogFuture<'a, String> {
                Box::pin(async { Ok("/uploads/x.png".into()) })
            }
            fn create_article<'a>(&'a self, _draft: &'a ArticleDraft) -> BlogFuture<'a, Receipt> {
                Box::pin(async {
                    Ok(Receipt {
                        id: "2".into(),
                        url: String::new(),
                    })
                })
            }
            fn submit_quote<'a>(&'a self, _draft: &'a QuoteDraft) -> BlogFuture<'a, Receipt> {
                Box::pin(async {
                    Ok(Receipt {
                        id: "3".into(),
                        url: String::new(),
                    })
                })
            }
        }
        // OnceLock 是进程级单例：这里只断言第一次装成功、第二次被拒。
        assert!(install(Arc::new(Noop)));
        assert!(!install(Arc::new(Noop)));
        assert!(provider().is_some());
    }
}

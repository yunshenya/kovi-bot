// SPDX-License-Identifier: GPL-3.0-only
//! 宿主侧的联网工具实现（surf `web_search` / `web_fetch` 的执行端）。
//!
//! surf 只定义契约（`surf::search::WebProvider`），凭据、代理与超时都留在宿主：
//! 有 `BRAVE_SEARCH_API_KEY` 时走 Brave JSON，否则依次退回 Bing / DuckDuckGo 的
//! HTML。全部来源都失败时返回可读错误，绝不在"没搜到"与"搜不了"之间含糊。

use anyhow::{Result, anyhow};
use scraper::{ElementRef, Html, Node, Selector};
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;
use surf::search::{SearchFuture, WebProvider};

/// 一次抓取最多下载多少字节。微信公众号文章动辄 3~4 MB，2 MB 会把整页判成"太大"。
const MAX_DOWNLOAD_BYTES: usize = 5 * 1024 * 1024;
const SOURCE_TIMEOUT: Duration = Duration::from_secs(6);
const USER_AGENT: &str = "Mozilla/5.0 (compatible; kovi-bot/1.0)";

/// 这些标签里的文本不是正文。`<script>` 要单独算一笔：GitHub 一类站点把几十 KB
/// 的 JSON 塞在 body 的内嵌脚本里，混进正文会把真正的内容整段挤出 `max_chars`。
const NON_CONTENT_TAGS: [&str; 6] = ["script", "style", "noscript", "template", "svg", "iframe"];

/// 正文根候选，按优先级取页面上第一个存在的。`main` 在前：列表页里 `article`
/// 只是其中一张卡片，取 `main` 才拿得到整页内容。
const CONTENT_ROOT_TAGS: [&str; 2] = ["main", "article"];

/// 正文根至少要有这么多"会进正文"的字才算正文根；不足就退回整个 body。
const MIN_CONTENT_ROOT_CHARS: usize = 200;

/// HTML 里抽出的正文少于这么多字，就再让浏览器渲染一遍（见 [`prefer_rendered`]）。
///
/// 2026-12-04 实测：`yunshen.life` 首页的 HTML 清理空白后只剩两百来字站名/导航，
/// 真正的文章列表与正文全靠脚本渲染；只按"空串"判断就永远用不到浏览器。
const MIN_RICH_TEXT_CHARS: usize = 2_000;

/// 一次抓取最多跟随几跳重定向。
const MAX_REDIRECT_HOPS: usize = 3;

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(SOURCE_TIMEOUT)
        .build()
        .expect("搜索 HTTP 客户端应可创建")
});

/// 安装给 surf 的联网后端。进程内只装一次。
pub(crate) fn install() {
    let _ = surf::search::install(std::sync::Arc::new(HostWeb));
}

struct HostWeb;

impl WebProvider for HostWeb {
    fn search<'a>(&'a self, query: &'a str, limit: usize, max_chars: usize) -> SearchFuture<'a> {
        Box::pin(async move {
            search_web(query, limit, max_chars)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn fetch<'a>(&'a self, url: &'a str, max_chars: usize) -> SearchFuture<'a> {
        Box::pin(async move { fetch_page(url, max_chars).await.map_err(|e| e.to_string()) })
    }
}

async fn search_web(query: &str, limit: usize, max_chars: usize) -> Result<String> {
    let limit = limit.clamp(1, 10);
    let token = std::env::var("BRAVE_SEARCH_API_KEY")
        .ok()
        .filter(|token| !token.trim().is_empty());
    let mut errors = Vec::new();
    if let Some(token) = token {
        match search_brave(query, limit, max_chars, token.trim()).await {
            Ok(result) => return Ok(result),
            Err(error) => errors.push(format!("Brave: {error}")),
        }
    }
    match search_bing(query, limit, max_chars).await {
        Ok(result) => return Ok(result),
        Err(error) => errors.push(format!("Bing: {error}")),
    }
    match search_duckduckgo(query, limit, max_chars).await {
        Ok(result) => Ok(result),
        Err(error) => {
            errors.push(format!("DuckDuckGo: {error}"));
            Err(anyhow!("搜索源均不可用（{}）", errors.join("; ")))
        }
    }
}

async fn search_brave(query: &str, limit: usize, max_chars: usize, token: &str) -> Result<String> {
    let count = limit.to_string();
    let response = CLIENT
        .get("https://api.search.brave.com/res/v1/web/search")
        .header("Accept", "application/json")
        .header("X-Subscription-Token", token)
        .query(&[("q", query), ("count", count.as_str())])
        .timeout(SOURCE_TIMEOUT)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(anyhow!("Brave Search 返回 HTTP {}", response.status()));
    }
    let body = read_bounded(response).await?;
    let body: Value = serde_json::from_slice(&body)?;
    format_brave_results(&body, limit, max_chars)
}

async fn search_bing(query: &str, limit: usize, max_chars: usize) -> Result<String> {
    let response = CLIENT
        .get("https://cn.bing.com/search")
        .query(&[("q", query)])
        .header("User-Agent", USER_AGENT)
        .timeout(SOURCE_TIMEOUT)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(anyhow!("Bing 搜索返回 HTTP {}", response.status()));
    }
    let html = String::from_utf8_lossy(&read_bounded(response).await?).into_owned();
    format_bing_results(&html, limit, max_chars)
}

async fn search_duckduckgo(query: &str, limit: usize, max_chars: usize) -> Result<String> {
    let response = CLIENT
        .get("https://html.duckduckgo.com/html/")
        .query(&[("q", query)])
        .header("User-Agent", USER_AGENT)
        .timeout(SOURCE_TIMEOUT)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(anyhow!("DuckDuckGo 搜索返回 HTTP {}", response.status()));
    }
    let html = String::from_utf8_lossy(&read_bounded(response).await?).into_owned();
    format_duckduckgo_results(&html, limit, max_chars)
}

fn format_brave_results(body: &Value, limit: usize, max_chars: usize) -> Result<String> {
    let results = body
        .pointer("/web/results")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("搜索结果格式异常"))?;
    let mut output = String::from("公开网页搜索结果：");
    for (index, result) in results.iter().take(limit).enumerate() {
        let title = result
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("无标题");
        let url = result.get("url").and_then(Value::as_str).unwrap_or("");
        let description = result
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        output.push_str(&format!(
            "\n{}. {}\n链接：{}\n摘要：{}",
            index + 1,
            clean_text(title),
            url,
            clean_text(description)
        ));
    }
    if results.is_empty() {
        output.push_str("\n没有找到结果。");
    }
    Ok(truncate_chars(&output, max_chars))
}

fn format_duckduckgo_results(html: &str, limit: usize, max_chars: usize) -> Result<String> {
    let document = Html::parse_document(html);
    let result_selector = Selector::parse(".result").map_err(|_| anyhow!("搜索结果解析失败"))?;
    let title_selector = Selector::parse(".result__a").map_err(|_| anyhow!("搜索标题解析失败"))?;
    let snippet_selector =
        Selector::parse(".result__snippet").map_err(|_| anyhow!("搜索摘要解析失败"))?;
    let mut output = String::from("公开网页搜索结果：");
    let mut count = 0;
    for result in document.select(&result_selector) {
        let Some(title_element) = result.select(&title_selector).next() else {
            continue;
        };
        let title = clean_text(&title_element.text().collect::<Vec<_>>().join(" "));
        let href = title_element.value().attr("href").unwrap_or("");
        let url = normalize_duckduckgo_url(href).unwrap_or_else(|| href.to_string());
        let snippet = result
            .select(&snippet_selector)
            .next()
            .map(|element| clean_text(&element.text().collect::<Vec<_>>().join(" ")))
            .unwrap_or_default();
        count += 1;
        output.push_str(&format!(
            "\n{}. {}\n链接：{}\n摘要：{}",
            count, title, url, snippet
        ));
        if count >= limit {
            break;
        }
    }
    if count == 0 {
        return Err(anyhow!("DuckDuckGo 页面中未解析到搜索结果"));
    }
    Ok(truncate_chars(&output, max_chars))
}

fn format_bing_results(html: &str, limit: usize, max_chars: usize) -> Result<String> {
    let document = Html::parse_document(html);
    let result_selector = Selector::parse("li.b_algo").map_err(|_| anyhow!("搜索结果解析失败"))?;
    let title_selector = Selector::parse("h2 a").map_err(|_| anyhow!("搜索标题解析失败"))?;
    let snippet_selector =
        Selector::parse(".b_caption p").map_err(|_| anyhow!("搜索摘要解析失败"))?;
    let mut output = String::from("公开网页搜索结果：");
    let mut count = 0;
    for result in document.select(&result_selector) {
        let Some(title_element) = result.select(&title_selector).next() else {
            continue;
        };
        let Some(url) = title_element.value().attr("href") else {
            continue;
        };
        let title = clean_text(&title_element.text().collect::<Vec<_>>().join(" "));
        let snippet = result
            .select(&snippet_selector)
            .next()
            .map(|element| clean_text(&element.text().collect::<Vec<_>>().join(" ")))
            .unwrap_or_default();
        count += 1;
        output.push_str(&format!(
            "\n{}. {}\n链接：{}\n摘要：{}",
            count, title, url, snippet
        ));
        if count >= limit {
            break;
        }
    }
    if count == 0 {
        return Err(anyhow!("Bing 页面中未解析到搜索结果"));
    }
    Ok(truncate_chars(&output, max_chars))
}

fn normalize_duckduckgo_url(raw_url: &str) -> Option<String> {
    let candidate = raw_url
        .strip_prefix("//")
        .map_or_else(|| raw_url.to_string(), |url| format!("https://{url}"));
    let url = reqwest::Url::parse(&candidate).ok()?;
    if url.path() != "/l/" {
        return Some(raw_url.to_string());
    }
    url.query_pairs()
        .find(|(key, _)| key == "uddg")
        .map(|(_, value)| value.into_owned())
}

/// 网页正文抓取：先做 SSRF 校验，再把连接钉在校验过的地址上（关闭 DNS rebinding 窗口）。
async fn fetch_page(raw_url: &str, max_chars: usize) -> Result<String> {
    let url = validate_public_url(raw_url)?;
    fetch_page_with_url(url, max_chars).await
}

/// 已经过 `validate_public_url` 的 URL 走这里。
///
/// 拆出来是为了让测试能直接驱动"重定向策略"这一层：测试用的本地服务器在
/// 127.0.0.1 上，必然过不了公网校验，所以校验函数由调用方注入；生产路径只传
/// [`validate_public_url`]，**每一跳都重新校验**，跳到内网照样拒绝。
async fn fetch_page_with_url(url: url::Url, max_chars: usize) -> Result<String> {
    fetch_following_redirects(url, max_chars, validate_public_url).await
}

/// 跟随重定向抓取，最多 [`MAX_REDIRECT_HOPS`] 跳。
///
/// 短链（`b23.tv` 之类）与 `http://`→`https://` 的规范化跳转都很常见，不跟随就等于
/// 读不到；但每跳都必须重新过 SSRF 校验，否则一个公网 URL 回 302 到
/// `169.254.169.254` 就把内网读出来了。
async fn fetch_following_redirects(
    mut url: url::Url,
    max_chars: usize,
    validate: fn(&str) -> Result<url::Url>,
) -> Result<String> {
    let mut hops = 0;
    loop {
        let client = pinned_client(&url).await?;
        let response = send_get(&client, &url).await?;
        if !response.status().is_redirection() {
            return read_page(response, &url, max_chars).await;
        }
        if hops >= MAX_REDIRECT_HOPS {
            return Err(anyhow!("网页跳转超过 {MAX_REDIRECT_HOPS} 次"));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| anyhow!("网页跳转缺少有效的 Location"))?;
        let next = url
            .join(location)
            .map_err(|_| anyhow!("网页跳转地址无效"))?;
        url = validate(next.as_str())?;
        hops += 1;
    }
}

/// 发一次 GET；跨境线路偶发握手失败，GET 幂等，连接层失败重试一次。
async fn send_get(client: &reqwest::Client, url: &url::Url) -> Result<reqwest::Response> {
    let request = || {
        client
            .get(url.as_str())
            .header("User-Agent", USER_AGENT)
            .timeout(Duration::from_secs(15))
            .send()
    };
    match request().await {
        Ok(response) => Ok(response),
        Err(error) if error.is_connect() => request().await.map_err(Into::into),
        Err(error) => Err(error.into()),
    }
}

async fn read_page(
    response: reqwest::Response,
    url: &url::Url,
    max_chars: usize,
) -> Result<String> {
    let status = response.status();
    if !status.is_success() {
        // 403/429/451 常常只是反爬拦了脚本 UA；真实浏览器有时能过，给它一次机会。
        // 404/5xx 就不折腾浏览器了，那多半不是"渲染一下就能看"的问题。
        if matches!(status.as_u16(), 403 | 429 | 451)
            && let Ok(rendered) = render_with_browser(url, max_chars).await
            && !rendered.text.trim().is_empty()
        {
            return Ok(rendered.text);
        }
        return Err(anyhow!("网页读取返回 HTTP {status}"));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.is_empty()
        && !content_type.starts_with("text/")
        && !content_type.contains("html")
    {
        return Err(anyhow!("只支持读取 HTML 或纯文本网页"));
    }
    let body = read_bounded(response).await?;
    let body = String::from_utf8_lossy(&body);
    if content_type.contains("html") || body.contains("<html") {
        Ok(page_text(&body, url, max_chars).await)
    } else {
        Ok(truncate_chars(&clean_text(&body), max_chars))
    }
}

/// HTML 正文过短时先用浏览器渲染一次；仍然读不到就给模型一句可读的结论。
async fn page_text(html: &str, url: &url::Url, max_chars: usize) -> String {
    page_text_with(html, url, max_chars, render_with_browser).await
}

type RenderFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Extracted>> + Send + 'a>>;

/// 一次正文抽取的结果：文本，以及是否命中了 `<main>` / `<article>` 正文根。
struct Extracted {
    text: String,
    content_root: bool,
}

/// 浏览器兜底：渲染出 DOM 后仍用同一把尺子抽正文。
fn render_with_browser<'a>(url: &'a url::Url, max_chars: usize) -> RenderFuture<'a> {
    Box::pin(async move {
        let dom = crate::host::browser::render_dom(url).await?;
        let extracted = extract_page(&dom, max_chars);
        let host = url.host_str().unwrap_or("未知主机");
        tracing::info!(
            "[surf] {host} 浏览器渲染完成：DOM {} 字节，抽出 {} 字，正文根={}",
            dom.len(),
            extracted.text.chars().count(),
            extracted.content_root
        );
        Ok(extracted)
    })
}

/// 抽正文与"兜底"拆开，测试才能把渲染端换成假实现。
async fn page_text_with<F>(html: &str, url: &url::Url, max_chars: usize, render: F) -> String
where
    F: for<'a> FnOnce(&'a url::Url, usize) -> RenderFuture<'a>,
{
    let shell = extract_page(html, max_chars);
    if shell.text.chars().count() >= MIN_RICH_TEXT_CHARS {
        return shell.text;
    }
    match render(url, max_chars).await {
        Ok(rendered) if prefer_rendered(&shell, &rendered) => rendered.text,
        Ok(_) => text_or_note(html, shell.text, max_chars),
        Err(error) => {
            // 只记主机名：URL 的查询串里可能带令牌。
            let host = url.host_str().unwrap_or("未知主机");
            tracing::info!("[surf] {host} 走浏览器兜底没成功: {error}");
            text_or_note(html, shell.text, max_chars)
        }
    }
}

/// 渲染结果不一定更好（比如浏览器被反爬拦了、只拿到一张错误页）：
///
/// - 文本更长，通常说明脚本把正文补出来了；
/// - 或者源码里根本没有正文根、而渲染后有了，且渲染内容够长——有些站点的
///   导航/页脚比正文还长，只比长度会把真正的正文丢掉。
fn prefer_rendered(shell: &Extracted, rendered: &Extracted) -> bool {
    let rendered_chars = rendered.text.chars().count();
    if rendered_chars == 0 {
        return false;
    }
    rendered_chars > shell.text.chars().count()
        || (rendered.content_root
            && !shell.content_root
            && rendered_chars >= MIN_CONTENT_ROOT_CHARS)
}

fn text_or_note(html: &str, text: String, max_chars: usize) -> String {
    if !text.trim().is_empty() {
        return text;
    }
    truncate_chars(&empty_page_note(html), max_chars)
}

/// 一页抽不出正文时，至少把标题与描述交回去，并说清楚"空"不是页面真的没东西。
fn empty_page_note(html: &str) -> String {
    let document = Html::parse_document(html);
    let mut note = String::from(
        "（这个页面没有可读正文：内容可能由脚本渲染、需要登录，或站点在拦截自动抓取。",
    );
    if let Some(title) = first_text(&document, "title") {
        note.push_str(&format!("页面标题：{title}。"));
    }
    if let Some(description) = first_attr(&document, "meta[name=description]", "content") {
        note.push_str(&format!("页面描述：{description}。"));
    }
    note.push('）');
    note
}

fn first_text(document: &Html, selector: &str) -> Option<String> {
    let selector = Selector::parse(selector).ok()?;
    let element = document.select(&selector).next()?;
    let text = clean_text(&element.text().collect::<Vec<_>>().join(" "));
    (!text.is_empty()).then_some(text)
}

fn first_attr(document: &Html, selector: &str, attribute: &str) -> Option<String> {
    let selector = Selector::parse(selector).ok()?;
    let element = document.select(&selector).next()?;
    let value = clean_text(element.value().attr(attribute)?);
    (!value.is_empty()).then_some(value)
}

/// 把 HTML 抽成可读正文。
///
/// 三条规则缺一不可，都是为了别让"页面框架"占满 `max_chars` 窗口：
/// 1. `<script>` / `<style>` / `<noscript>` 等标签里的文本不算正文；
/// 2. 有 `<article>` / `<main>` 时只取它们的子树，导航栏和页脚不进正文；
/// 3. 正文根里抽不出字时退回整页——宁可多带一点导航，也不要返回空串。
///
/// 2026-11-19 的线上症状：抓 GitHub 仓库页只返回导航与内嵌 JSON，README 落在
/// 4000 字窗口之外，模型据此判断"页面是空的"。
/// 2026-12-03 的线上症状：`yunshen.life` 首页的 `<main>` 里只有一个 `<noscript>`
/// 兜底（文章列表），选根时按 `element.text()` 数出 407 字、过了 200 字门限，
/// 抽正文时又把 `noscript` 整段剔除，于是返回空串；`main` 外的站名与导航也
/// 因为"有正文根"被一起丢掉。选根与抽取必须用同一把尺子。
#[cfg(test)]
fn html_to_text(html: &str, max_chars: usize) -> String {
    extract_page(html, max_chars).text
}

fn extract_page(html: &str, max_chars: usize) -> Extracted {
    let document = Html::parse_document(html);
    if let Some(root) = content_root(&document) {
        let text = extract_text(&document, Some(root));
        if !text.trim().is_empty() {
            return Extracted {
                text: truncate_chars(&text, max_chars),
                content_root: true,
            };
        }
    }
    Extracted {
        text: truncate_chars(&extract_text(&document, None), max_chars),
        content_root: false,
    }
}

/// 找正文根：只数"会进正文"的文字。
fn content_root(document: &Html) -> Option<ElementRef<'_>> {
    for tag in CONTENT_ROOT_TAGS {
        let Ok(selector) = Selector::parse(tag) else {
            continue;
        };
        if let Some(element) = document
            .select(&selector)
            .find(|element| visible_text_len(*element) >= MIN_CONTENT_ROOT_CHARS)
        {
            return Some(element);
        }
    }
    None
}

fn visible_text_len(element: ElementRef<'_>) -> usize {
    let stop = element.id();
    element
        .descendants()
        .filter(|node| {
            let mut cursor = Some(*node);
            while let Some(current) = cursor {
                if let Node::Element(element) = current.value()
                    && NON_CONTENT_TAGS.contains(&element.name())
                {
                    return false;
                }
                if current.id() == stop {
                    return true;
                }
                cursor = current.parent();
            }
            true
        })
        .filter_map(|node| node.value().as_text())
        .map(|text| text.chars().count())
        .sum()
}

fn extract_text(document: &Html, root: Option<ElementRef<'_>>) -> String {
    let root_id = root.map(|element| element.id());
    let mut text = String::new();
    for node in document.tree.nodes() {
        let Node::Text(value) = node.value() else {
            continue;
        };
        let mut in_body = false;
        let mut in_content = false;
        let mut hidden = false;
        let mut cursor = Some(node);
        while let Some(current) = cursor {
            if let Node::Element(element) = current.value() {
                let name = element.name();
                if NON_CONTENT_TAGS.contains(&name) {
                    hidden = true;
                    break;
                }
                in_body |= name == "body";
                in_content |= root_id.is_some_and(|id| current.id() == id);
            }
            cursor = current.parent();
        }
        if hidden || !in_body || (root_id.is_some() && !in_content) {
            continue;
        }
        text.push_str(value);
        text.push(' ');
    }
    clean_text(&text)
}

fn validate_public_url(raw_url: &str) -> Result<url::Url> {
    let url = url::Url::parse(raw_url).map_err(|_| anyhow!("URL 格式无效"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(anyhow!("只允许 HTTP 或 HTTPS URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(anyhow!("URL 不允许携带用户名或密码"));
    }
    let expected_port = if url.scheme() == "https" { 443 } else { 80 };
    if url.port().is_some_and(|port| port != expected_port) {
        return Err(anyhow!("网页工具只允许标准 HTTP/HTTPS 端口"));
    }
    match url.host().ok_or_else(|| anyhow!("URL 缺少主机名"))? {
        url::Host::Domain(host) => {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if host == "localhost"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host == "metadata.google.internal"
            {
                return Err(anyhow!("禁止访问本机或内部域名"));
            }
        }
        url::Host::Ipv4(address) => {
            if !crate::public_ip::is_public_ip(std::net::IpAddr::V4(address)) {
                return Err(anyhow!("禁止访问内网 IP"));
            }
        }
        url::Host::Ipv6(address) => {
            if !crate::public_ip::is_public_ip(std::net::IpAddr::V6(address)) {
                return Err(anyhow!("禁止访问内网 IP"));
            }
        }
    }
    Ok(url)
}

/// 构造**不跟随重定向**、不使用系统代理的抓取客户端。
///
/// 两条分支必须用同一条重定向策略：IP 字面量曾经直接返回共享的 `CLIENT`
/// （默认跟随最多 10 跳），于是 `http://<攻击者公网 IP>/x` 只要回一个
/// `302 Location: http://169.254.169.254/...`，抓取就会跟到内网去。
/// 域名分支一直是对的，IP 分支是漏的那一半。
async fn pinned_client(url: &url::Url) -> Result<reqwest::Client> {
    use url::Host;
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15));

    let builder = match url.host().ok_or_else(|| anyhow!("URL 缺少主机名"))? {
        // 字面量地址不需要解析，也不能跟随重定向；公网性已由调用方校验。
        Host::Ipv4(_) | Host::Ipv6(_) => builder,
        Host::Domain(host) => {
            let port = url
                .port_or_known_default()
                .ok_or_else(|| anyhow!("URL 缺少端口"))?;
            let addresses = kovi::tokio::time::timeout(
                Duration::from_secs(5),
                kovi::tokio::net::lookup_host((host, port)),
            )
            .await
            .map_err(|_| anyhow!("解析网页主机超时"))?
            .map_err(|_| anyhow!("无法解析网页主机"))?;
            let mut first = None;
            for address in addresses {
                if !crate::public_ip::is_public_ip(address.ip()) {
                    return Err(anyhow!("网页主机解析到了内网 IP"));
                }
                if first.is_none() {
                    first = Some(address);
                }
            }
            let Some(address) = first else {
                return Err(anyhow!("网页主机没有可用的公网地址"));
            };
            // URL 保留原域名用于 Host/SNI，只固定底层连接地址。
            builder.resolve_to_addrs(host, &[address])
        }
    };
    builder
        .build()
        .map_err(|error| anyhow!("无法创建固定解析的网页客户端: {error}"))
}

async fn read_bounded(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_DOWNLOAD_BYTES as u64)
    {
        return Err(anyhow!("响应超过大小上限"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
            return Err(anyhow!("响应超过大小上限"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn clean_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated = value
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::{
        Extracted, RenderFuture, empty_page_note, format_brave_results, format_duckduckgo_results,
        html_to_text, normalize_duckduckgo_url,
    };
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn fetch_rejects_local_and_internal_targets() {
        for url in [
            "http://127.0.0.1/",
            "http://localhost/",
            "http://[::1]/",
            "http://10.0.0.8/",
            "http://169.254.169.254/latest/meta-data/",
            "https://example.com:8443/",
            "https://user:pass@example.com/",
            "file:///etc/passwd",
        ] {
            assert!(super::validate_public_url(url).is_err(), "{url}");
        }
        assert!(super::validate_public_url("https://example.com/page").is_ok());
    }

    #[test]
    fn brave_results_are_rendered_with_links_and_summaries() {
        let body = json!({
            "web": {"results": [
                {"title": " 猫眼星云 ", "url": "https://example.com/a", "description": "一个  行星状星云"},
            ]}
        });
        let text = format_brave_results(&body, 5, 4_000).expect("解析");
        assert!(text.contains("1. 猫眼星云"), "{text}");
        assert!(text.contains("https://example.com/a"), "{text}");
        assert!(text.contains("摘要：一个 行星状星云"), "{text}");
    }

    #[test]
    fn brave_without_results_says_so() {
        let text = format_brave_results(&json!({"web": {"results": []}}), 5, 4_000).expect("解析");
        assert!(text.contains("没有找到结果"), "{text}");
    }

    #[test]
    fn duckduckgo_redirect_urls_are_unwrapped() {
        assert_eq!(
            normalize_duckduckgo_url(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fx&rut=1"
            )
            .as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(
            normalize_duckduckgo_url("https://example.com/y").as_deref(),
            Some("https://example.com/y")
        );
    }

    /// 302 到内网地址必须在跟随之前被拦下。
    ///
    /// 变异：把 `fetch_following_redirects` 里 `url = validate(next.as_str())?`
    /// 改成直接用 `next`，目标服务器会收到请求，本用例变红。
    #[tokio::test]
    async fn redirect_to_private_address_is_refused() {
        let target = TcpListener::bind("127.0.0.1:0").expect("target listener");
        let target_port = target.local_addr().expect("target addr").port();
        let redirect = TcpListener::bind("127.0.0.1:0").expect("redirect listener");
        let redirect_port = redirect.local_addr().expect("redirect addr").port();

        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/secret\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let redirect_thread = std::thread::spawn(move || {
            let (mut stream, _) = redirect.accept().expect("redirect accept");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            stream
                .write_all(response.as_bytes())
                .expect("redirect write");
        });

        let url = url::Url::parse(&format!("http://127.0.0.1:{redirect_port}/start")).expect("url");
        let result = super::fetch_page_with_url(url, 1_000).await;
        redirect_thread.join().expect("redirect thread");

        target.set_nonblocking(true).expect("nonblocking");
        let followed = target.accept().is_ok();
        assert!(!followed, "web_fetch 不应跟随重定向到内网地址（SSRF）");
        let error = result.expect_err("跳到内网应在校验阶段被拒绝");
        // 本地目标用的是随机端口，`validate_public_url` 会先撞上端口规则再撞内网规则，
        // 两条都算"没被放行"。
        let message = error.to_string();
        assert!(
            message.contains("内网") || message.contains("端口"),
            "{message}"
        );
    }

    /// 公网之间的跳转要跟，且返回的是最终页面的正文。
    ///
    /// 变异：把 `fetch_following_redirects` 里的 `continue` 改成直接
    /// `read_page` 收尾，拿到的会是 302 空响应，本用例变红。
    #[tokio::test]
    async fn redirects_are_followed_to_the_final_page() {
        let (target_url, target_thread) = serve_once(
            "200 OK",
            "<html><body><main><p>跳转后的正文</p></main></body></html>",
        );
        let (redirect_url, redirect_thread) = serve_once_redirect(&target_url);

        let url = url::Url::parse(&redirect_url).expect("url");
        let text = super::fetch_following_redirects(url, 1_000, permissive_url)
            .await
            .expect("应跟随跳转");
        target_thread.join().expect("target thread");
        redirect_thread.join().expect("redirect thread");
        assert!(text.contains("跳转后的正文"), "{text}");
    }

    /// 自己指向自己的跳转不能无限跟。
    ///
    /// 变异：把 `if hops >= MAX_REDIRECT_HOPS` 判断删掉，循环永远不退出，
    /// 本条用例会挂到 accept 超时后变红。
    #[tokio::test]
    async fn redirect_loops_stop_after_the_hop_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let self_url = format!("http://127.0.0.1:{port}/loop");
        let expected = super::MAX_REDIRECT_HOPS + 1;
        let redirect_target = self_url.clone();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let remaining_timeout = || {
                deadline
                    .checked_duration_since(std::time::Instant::now())
                    .expect("redirect fixture deadline")
            };
            let mut served = 0;
            while served < expected && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Darwin 上 accept 出来的连接会继承监听器的非阻塞状态。
                        stream.set_nonblocking(false).expect("blocking stream");
                        let mut request = [0_u8; 2048];
                        let mut request_len = 0;
                        loop {
                            assert!(request_len < request.len(), "request headers exceed limit");
                            stream
                                .set_read_timeout(Some(remaining_timeout()))
                                .expect("read timeout");
                            let read = stream
                                .read(&mut request[request_len..])
                                .expect("read request headers");
                            assert_ne!(
                                read, 0,
                                "connection closed before complete request headers"
                            );
                            request_len += read;
                            if request[..request_len]
                                .windows(4)
                                .any(|window| window == b"\r\n\r\n")
                            {
                                break;
                            }
                        }
                        let response = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {redirect_target}\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        stream
                            .set_write_timeout(Some(remaining_timeout()))
                            .expect("write timeout");
                        stream
                            .write_all(response.as_bytes())
                            .expect("write redirect response");
                        served += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept redirect request: {error}"),
                }
            }
            served
        });

        let url = url::Url::parse(&self_url).expect("url");
        let result = super::fetch_following_redirects(url, 1_000, permissive_url).await;
        let served = server.join().expect("server thread");
        let error = result.expect_err("超过跳数上限应返回错误");
        assert!(error.to_string().contains("跳转超过"), "{error:?}");
        assert!(
            served >= expected,
            "跳转循环没有被截断：只发了 {served} 次请求"
        );
    }

    /// 测试用的放行校验：只解析，不做公网检查（本地服务器过不了真校验）。
    fn permissive_url(raw: &str) -> anyhow::Result<url::Url> {
        url::Url::parse(raw).map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// 起一个只回一次 200 的本地服务器，返回 URL 与线程句柄。
    fn serve_once(status: &str, body: &str) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            stream.write_all(response.as_bytes()).expect("write");
        });
        (format!("http://127.0.0.1:{port}/page"), handle)
    }

    /// 起一个只回一次 302 的本地服务器。
    fn serve_once_redirect(location: &str) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            stream.write_all(response.as_bytes()).expect("write");
        });
        (format!("http://127.0.0.1:{port}/start"), handle)
    }

    #[test]
    fn duckduckgo_html_is_parsed() {
        let html = r#"
            <div class="result"><a class="result__a" href="https://example.com/z">示例标题</a>
            <a class="result__snippet">示例摘要</a></div>
        "#;
        let text = format_duckduckgo_results(html, 5, 4_000).expect("解析");
        assert!(text.contains("1. 示例标题"), "{text}");
        assert!(text.contains("链接：https://example.com/z"), "{text}");
        assert!(text.contains("摘要：示例摘要"), "{text}");
    }

    /// 内嵌脚本里的 JSON 不能算正文。
    ///
    /// 变异：把 `NON_CONTENT_TAGS` 的判断删掉，5 KB 的 JSON 会占满 4000 字窗口，
    /// `真正的正文` 被挤掉，本条变红。
    #[test]
    fn script_payload_is_not_page_text() {
        let payload = "x".repeat(5_000);
        let html = format!(
            r#"<html><body><article><script type="application/json">{{"props":"{payload}"}}</script>
            <p>真正的正文</p></article></body></html>"#
        );
        let text = html_to_text(&html, 4_000);
        assert!(text.contains("真正的正文"), "{text}");
        assert!(!text.contains("props"), "{text}");
    }

    /// 有 `<main>` / `<article>` 时导航栏不该进正文窗口。
    ///
    /// 变异：把正文根偏好去掉（一律取整个 body），4 KB 导航会把 `正文在这里` 挤到
    /// 窗口外，本条变红。
    #[test]
    fn content_root_wins_over_page_chrome() {
        let nav = "导航".repeat(2_000);
        let body = "正文在这里".repeat(50);
        // `main` 优先；只有 `article` 时也走正文根。
        for root in ["main", "article"] {
            let html = format!(
                r#"<html><body><header><nav>{nav}</nav></header><{root}><p>{body}</p></{root}></body></html>"#
            );
            let text = html_to_text(&html, 4_000);
            assert!(text.contains("正文在这里"), "{root}: {text}");
            assert!(!text.contains("导航"), "{root}: {text}");
        }
    }

    /// `<main>` 里只有 `<noscript>` 时，不能把整页判成空。
    ///
    /// 现场：2026-12-03 主人发 `https://yunshen.life`，首页的 `main#app` 正常
    /// 渲染时没有文字，只有一个 noscript 文章列表（407 字）。选正文根时按
    /// `element.text()` 数出 407 字、过了 200 字门限，抽正文时又把 noscript
    /// 整段剔除，于是她收到空串，回了一句"打开是空的"。
    ///
    /// 变异：把 `html_to_text` 里"正文根抽空就退回整页"那段删掉，本用例变红。
    /// 只把 `visible_text_len` 换回 `element.text()` 不会红——退回整页兜住了；
    /// 两层都保留，是为了别让 `main` 外的站名/导航也被丢掉。
    #[test]
    fn main_with_only_noscript_falls_back_to_body() {
        let articles = "文章".repeat(150);
        let html = format!(
            r#"<html><head><title>云深不知处</title></head><body>
            <header><nav>云深不知处 首页 归档 关于</nav></header>
            <main id="app"><noscript><section><h2>最近文章</h2><ul><li>{articles}</li></ul></section></noscript></main>
            </body></html>"#
        );
        let text = html_to_text(&html, 4_000);
        assert!(text.contains("云深不知处"), "{text}");
        assert!(!text.contains("最近文章"), "noscript 不是正文: {text}");
    }

    /// 空壳页至少把标题与描述交回去，并说明"空"的原因。
    #[test]
    fn empty_page_note_carries_title_and_description() {
        let html = r#"<html><head><title>示例标题</title>
            <meta name="description" content="页面描述文字"></head>
            <body><div id="app"></div><script>var x = 1;</script></body></html>"#;
        let note = empty_page_note(html);
        assert!(note.contains("没有可读正文"), "{note}");
        assert!(note.contains("示例标题"), "{note}");
        assert!(note.contains("页面描述文字"), "{note}");
    }

    fn render_stub<'a>(_url: &'a url::Url, _max_chars: usize) -> RenderFuture<'a> {
        Box::pin(std::future::ready(Ok(Extracted {
            text: "浏览器渲染出来的正文".repeat(20),
            content_root: true,
        })))
    }

    fn render_failure<'a>(_url: &'a url::Url, _max_chars: usize) -> RenderFuture<'a> {
        Box::pin(std::future::ready(Err(anyhow::anyhow!("没有浏览器"))))
    }

    /// 源码里抽不出正文时交给浏览器；渲染结果要顶替空串。
    #[tokio::test]
    async fn short_html_is_rendered_by_browser() {
        let url = url::Url::parse("https://example.com/").expect("url");
        let html = r#"<html><body><div id="app"></div></body></html>"#;
        let text = super::page_text_with(html, &url, 4_000, render_stub).await;
        assert!(text.contains("浏览器渲染出来的正文"), "{text}");
    }

    /// 正文够长时不该启动浏览器（那是白花 1~3 秒和一份内存）。
    #[tokio::test]
    async fn long_html_does_not_launch_the_browser() {
        let url = url::Url::parse("https://example.com/").expect("url");
        let body = "正文".repeat(1_200);
        let html = format!("<html><body><main><p>{body}</p></main></body></html>");
        let text = super::page_text_with(html.as_str(), &url, 4_000, render_panic).await;
        assert!(text.contains("正文正文"), "{text}");
    }

    fn render_panic<'a>(_url: &'a url::Url, _max_chars: usize) -> RenderFuture<'a> {
        Box::pin(async { panic!("正文够长时不该启动浏览器") })
    }

    fn render_short<'a>(_url: &'a url::Url, _max_chars: usize) -> RenderFuture<'a> {
        Box::pin(std::future::ready(Ok(Extracted {
            text: "短".to_string(),
            content_root: false,
        })))
    }

    /// 渲染结果比源码正文还短时（比如只拿到错误页），保留源码正文。
    #[tokio::test]
    async fn shorter_rendered_text_does_not_replace_html() {
        let url = url::Url::parse("https://example.com/").expect("url");
        let body = "源码正文".repeat(80);
        let html = format!("<html><body><main><p>{body}</p></main></body></html>");
        let text = super::page_text_with(html.as_str(), &url, 4_000, render_short).await;
        assert!(text.contains("源码正文"), "{text}");
        assert!(!text.trim().eq("短"), "{text}");
    }

    fn render_root<'a>(_url: &'a url::Url, _max_chars: usize) -> RenderFuture<'a> {
        Box::pin(std::future::ready(Ok(Extracted {
            text: "渲染后的正文".repeat(40),
            content_root: true,
        })))
    }

    /// 源码只剩导航、渲染后有了正文根时，即使渲染文本更短也要用渲染结果。
    ///
    /// 构造用例：源码正文只有 320 字导航，渲染后有 240 字正文根内容——长度更短，
    /// 但那是正文。真实页面里导航比正文长的站点不少，`yunshen.life` 只是另一种
    /// （渲染结果更长）的形态。
    ///
    /// 变异：把 `prefer_rendered` 里 `rendered.content_root && !shell.content_root`
    /// 那一段删掉，本用例变红（渲染文本更短，只靠"更长才采用"会留下导航）。
    #[tokio::test]
    async fn rendered_content_root_beats_longer_navigation_shell() {
        let url = url::Url::parse("https://example.com/").expect("url");
        let nav = "导航".repeat(160);
        let html = format!("<html><body><div>{nav}</div></body></html>");
        let text = super::page_text_with(html.as_str(), &url, 2_000, render_root).await;
        assert!(text.contains("渲染后的正文"), "{text}");
    }

    /// 浏览器也救不回来时，返回标题/描述说明，而不是空串。
    #[tokio::test]
    async fn empty_page_without_browser_returns_note() {
        let url = url::Url::parse("https://example.com/").expect("url");
        let html = r#"<html><head><title>打不开的页面</title></head><body></body></html>"#;
        let text = super::page_text_with(html, &url, 4_000, render_failure).await;
        assert!(text.contains("没有可读正文"), "{text}");
        assert!(text.contains("打不开的页面"), "{text}");
    }

    /// 没有正文根时退回整个 body，且不把 `<head>` 里的标题当成正文。
    #[test]
    fn body_text_is_used_without_content_root() {
        let html = r#"<html><head><title>页面标题</title></head>
            <body><p>只有 body 的页面</p></body></html>"#;
        let text = html_to_text(html, 4_000);
        assert!(text.contains("只有 body 的页面"), "{text}");
        assert!(!text.contains("页面标题"), "{text}");
    }
}

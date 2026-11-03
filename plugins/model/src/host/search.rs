// SPDX-License-Identifier: GPL-3.0-only
//! 宿主侧的联网工具实现（surf `web_search` / `web_fetch` 的执行端）。
//!
//! surf 只定义契约（`surf::search::WebProvider`），凭据、代理与超时都留在宿主：
//! 有 `BRAVE_SEARCH_API_KEY` 时走 Brave JSON，否则依次退回 Bing / DuckDuckGo 的
//! HTML。全部来源都失败时返回可读错误，绝不在"没搜到"与"搜不了"之间含糊。

use anyhow::{Result, anyhow};
use scraper::{Html, Selector};
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;
use surf::search::{SearchFuture, WebProvider};

const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const SOURCE_TIMEOUT: Duration = Duration::from_secs(6);
const USER_AGENT: &str = "Mozilla/5.0 (compatible; kovi-bot/1.0)";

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
    let client = pinned_client(&url).await?;
    let response = client
        .get(url.as_str())
        .header("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(anyhow!("网页读取返回 HTTP {}", response.status()));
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
    let text = if content_type.contains("html") || body.contains("<html") {
        let document = Html::parse_document(&body);
        let body_selector = Selector::parse("body").map_err(|_| anyhow!("网页解析失败"))?;
        document
            .select(&body_selector)
            .next()
            .map(|element| element.text().collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|| body.to_string())
    } else {
        body.to_string()
    };
    Ok(truncate_chars(&clean_text(&text), max_chars))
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

async fn pinned_client(url: &url::Url) -> Result<reqwest::Client> {
    use url::Host;
    let host = match url.host().ok_or_else(|| anyhow!("URL 缺少主机名"))? {
        Host::Domain(host) => host,
        Host::Ipv4(_) | Host::Ipv6(_) => return Ok(CLIENT.clone()),
    };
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
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        // URL 保留原域名用于 Host/SNI，只固定底层连接地址。
        .resolve_to_addrs(host, &[address])
        .build()
        .map_err(|error| anyhow!("无法创建固定解析的网页客户端: {error}"))
}

async fn read_bounded(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_DOWNLOAD_BYTES as u64)
    {
        return Err(anyhow!("搜索响应超过大小上限"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
            return Err(anyhow!("搜索响应超过大小上限"));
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
    use super::{format_brave_results, format_duckduckgo_results, normalize_duckduckgo_url};
    use serde_json::json;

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
}

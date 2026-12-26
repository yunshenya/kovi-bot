// SPDX-License-Identifier: GPL-3.0-only

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use reqwest::{Client, Url};
use serde_json::Value;
use tokio::sync::Semaphore;

use super::multimodal::{MAX_IMAGE_BYTES, NormalizedImage, analyze_and_normalize_image};

static IMAGE_DOWNLOADS: Semaphore = Semaphore::const_new(4);

fn qq_cdn_url(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("multimedia.nt.qq.com.cn" | "gchat.qpic.cn" | "c2cpicdw.qpic.cn")
        )
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

fn public_ipv4(addr: Ipv4Addr) -> bool {
    let [a, b, c, _] = addr.octets();
    !(addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || a == 0
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && matches!(c, 0 | 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && matches!(b, 18 | 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

pub(super) fn first_image_segment(payload: &Value) -> Option<&Value> {
    payload
        .get("message")?
        .as_array()?
        .iter()
        .find(|segment| segment.get("type").and_then(Value::as_str) == Some("image"))
}

pub(super) async fn download(image: &Value) -> Result<NormalizedImage, &'static str> {
    let permit = IMAGE_DOWNLOADS.try_acquire().map_err(|_| "busy")?;
    let url = image
        .pointer("/data/url")
        .and_then(Value::as_str)
        .and_then(qq_cdn_url)
        .ok_or("invalid QQ CDN URL")?;
    let host = url.host_str().ok_or("missing host")?;
    let bytes = tokio::time::timeout(Duration::from_secs(5), async {
        let addresses: Vec<_> = tokio::net::lookup_host((host, 443))
            .await
            .map_err(|_| "DNS failed")?
            .filter(|addr| matches!(addr.ip(), IpAddr::V4(ip) if public_ipv4(ip)))
            .collect();
        if addresses.is_empty() {
            return Err("no public IPv4 address");
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|_| "HTTP client initialization failed")?;
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| "download failed")?;
        if !response.status().is_success() {
            return Err("CDN rejected download");
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_IMAGE_BYTES as u64)
        {
            return Err("image too large");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "download interrupted")? {
            if chunk.len() > MAX_IMAGE_BYTES - bytes.len() {
                return Err("image too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| "download timed out")??;
    let image =
        tokio::task::spawn_blocking(move || analyze_and_normalize_image(&bytes, None, 1024))
            .await
            .map_err(|_| "decode worker failed")?
            .map_err(|_| "image validation failed")?;
    drop(permit);
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_qq_cdn_without_credentials_or_custom_ports() {
        for url in [
            "https://qq.example.test/photo.png",
            "http://multimedia.nt.qq.com.cn/a",
            "https://multimedia.nt.qq.com.cn.evil.test/a",
            "https://multimedia.nt.qq.com.cn@127.0.0.1/a",
            "https://user@multimedia.nt.qq.com.cn/a",
            "https://multimedia.nt.qq.com.cn:444/a",
            "file:///etc/passwd",
        ] {
            assert!(qq_cdn_url(url).is_none(), "{url}");
        }
        assert!(qq_cdn_url("https://multimedia.nt.qq.com.cn/download?appid=1407").is_some());
        assert!(!public_ipv4(Ipv4Addr::new(169, 254, 169, 254)));
        assert!(!public_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(!public_ipv4(Ipv4Addr::LOCALHOST));
        assert!(public_ipv4(Ipv4Addr::new(8, 8, 8, 8)));
    }
}

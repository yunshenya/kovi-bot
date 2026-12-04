// SPDX-License-Identifier: GPL-3.0-only
//! 网页抓取的浏览器兜底：无头 Chromium 渲染 + 只放行公网目标的本地代理。
//!
//! 为什么需要：`web_fetch` 只读 HTML 源码，SPA 与反爬站点拿到的往往是空壳。
//! 2026-12-03 线上把 `yunshen.life` 判成"空的"就是这一类。
//!
//! 为什么不让浏览器直接上网：浏览器会自己跟随重定向、加载脚本与 XHR，把
//! [`crate::host::search`] 里的 SSRF 校验整条绕开。这里让浏览器走一个
//! **只放行公网 80/443** 的本地正向代理：CONNECT 与明文 HTTP 都在代理里
//! 解析目标、检查地址，再连到检查过的 IP（同时关掉 DNS rebinding 的窗口）。

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// 一次渲染最多这么久；`--virtual-time-budget` 会先让页面把脚本跑完。
const RENDER_TIMEOUT: Duration = Duration::from_secs(25);
/// 渲染后的 DOM 上限（序列化 HTML 通常比源码大）。
const MAX_DOM_BYTES: usize = 6 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;
/// 代理请求头上限。
const HEAD_LIMIT_BYTES: usize = 16 * 1024;
/// 单条代理连接的存活上限，避免浏览器泄漏连接时一直挂着。
const PROXY_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// VPS 只有 3.7 GB 内存，一次 Chrome 就可能吃掉 300~400 MB；宁可排队也别把机器压到 swap。
const MAX_CONCURRENT_RENDERS: usize = 1;
const WAIT_SLOT_TIMEOUT: Duration = Duration::from_secs(10);

static RENDER_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_RENDERS));

/// 代理放行范围。生产只有 `PublicOnly`；`Loopback` 只给本机测试的夹具服务器用。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    PublicOnly,
    #[cfg(test)]
    Loopback,
}

/// 用无头浏览器打开 `url`，返回渲染后的 DOM（序列化 HTML）。
pub(crate) async fn render_dom(url: &url::Url) -> Result<String> {
    render_dom_with(url, Reach::PublicOnly).await
}

async fn render_dom_with(url: &url::Url, reach: Reach) -> Result<String> {
    let binary = browser_binary()
        .ok_or_else(|| anyhow!("没有可用的无头浏览器（装 Chromium 或设置 KOVI_BROWSER_BIN）"))?;
    let _permit = tokio::time::timeout(WAIT_SLOT_TIMEOUT, RENDER_SLOTS.acquire())
        .await
        .map_err(|_| anyhow!("等待浏览器空闲超时"))?
        .map_err(|_| anyhow!("浏览器渲染槽位已关闭"))?;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let proxy_port = listener.local_addr()?.port();
    let proxy = tokio::spawn(serve_proxy(listener, reach));

    let profile = temp_profile_dir();
    if let Err(error) = std::fs::create_dir_all(&profile) {
        proxy.abort();
        return Err(anyhow!("创建浏览器临时目录失败: {error}"));
    }
    let result = run_browser(&binary, url, proxy_port, &profile).await;
    proxy.abort();
    let _ = std::fs::remove_dir_all(&profile);
    result
}

/// 浏览器可执行文件：先用 `KOVI_BROWSER_BIN` 覆盖，再按常见安装位置与 PATH 找。
fn browser_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("KOVI_BROWSER_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    const CANDIDATES: [&str; 8] = [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/snap/bin/chromium",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    if let Some(path) = CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
    {
        return Some(path);
    }
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "chrome",
        ] {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn temp_profile_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!("kovi-web-render-{}-{nanos}", std::process::id()))
}

async fn run_browser(
    binary: &Path,
    url: &url::Url,
    proxy_port: u16,
    profile: &Path,
) -> Result<String> {
    // HOME 必须是真实的家目录：macOS 上 Chrome 的 network service 要读系统
    // 代理/钥匙串配置，指向一个空临时目录时连 127.0.0.1 的导航都会一直挂着
    // （2026-12-04 本机实测）。其余环境变量仍然清掉，别把宿主的密钥递给浏览器。
    let home = std::env::var_os("HOME").map_or_else(|| profile.to_path_buf(), PathBuf::from);
    let mut command = tokio::process::Command::new(binary);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", profile)
        .env("XDG_CONFIG_HOME", profile)
        .env("XDG_CACHE_HOME", profile)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--disable-dev-shm-usage")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-background-timer-throttling")
        .arg("--disable-breakpad")
        .arg("--disable-sync")
        .arg("--disable-extensions")
        .arg("--disable-component-update")
        .arg("--disable-domain-reliability")
        .arg("--disable-client-side-phishing-detection")
        .arg("--disable-default-apps")
        .arg("--no-pings")
        .arg("--metrics-recording-only")
        .arg("--mute-audio")
        .arg("--hide-scrollbars")
        .arg("--disable-features=NetworkTimeServiceQuerying,OptimizationHints,OptimizationHintsFetching,Translate,MediaRouter,AutofillServerCommunication,InterestFeedContentSuggestions")
        // QUIC 走 UDP，会绕过 HTTP 代理；WebRTC 也不该把内网地址带出去。
        .arg("--disable-quic")
        .arg("--webrtc-ip-handling-policy=disable_non_proxied_udp")
        .arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")
        .arg("--virtual-time-budget=8000")
        .arg("--dump-dom")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--proxy-server=http://127.0.0.1:{proxy_port}"))
        // `<-loopback>` 取消 Chrome 默认的"本机地址不走代理"，
        // 于是页面里的 127.0.0.1 / localhost 请求也会落到代理上被拒。
        .arg("--proxy-bypass-list=<-loopback>")
        .arg(url.as_str());
    if let Ok(user_agent) = std::env::var("KOVI_BROWSER_UA")
        && !user_agent.trim().is_empty()
    {
        command.arg(format!("--user-agent={user_agent}"));
    }
    if std::env::var("KOVI_BROWSER_NO_SANDBOX").is_ok_and(|value| value == "1") {
        command.arg("--no-sandbox");
    }

    let mut child = command
        .spawn()
        .map_err(|error| anyhow!("启动浏览器失败: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("浏览器没有 stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("浏览器没有 stderr"))?;
    let stdout_task = tokio::spawn(async move { read_capped(&mut stdout, MAX_DOM_BYTES).await });
    let stderr_task = tokio::spawn(async move { read_capped(&mut stderr, MAX_STDERR_BYTES).await });

    let status = match tokio::time::timeout(RENDER_TIMEOUT, child.wait()).await {
        Ok(result) => result?,
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = stdout_task.await;
            if let Ok(Ok((errors, _))) = stderr_task.await {
                tracing::info!(
                    "[surf] 浏览器渲染超时: {}",
                    short_message(&String::from_utf8_lossy(&errors))
                );
            }
            return Err(anyhow!("浏览器渲染超时（{} 秒）", RENDER_TIMEOUT.as_secs()));
        }
    };
    let (dom, dom_truncated) = stdout_task
        .await
        .map_err(|_| anyhow!("浏览器输出读取失败"))??;
    let (stderr, _) = stderr_task
        .await
        .map_err(|_| anyhow!("浏览器错误输出读取失败"))??;
    if dom_truncated {
        return Err(anyhow!("渲染结果超过大小上限"));
    }
    let dom_text = String::from_utf8_lossy(&dom);
    if !status.success() && dom_text.trim().is_empty() {
        return Err(anyhow!(
            "浏览器退出码 {status}: {}",
            short_message(&String::from_utf8_lossy(&stderr))
        ));
    }
    if dom_text.trim().is_empty() {
        return Err(anyhow!("浏览器没有输出 DOM"));
    }
    Ok(dom_text.into_owned())
}

fn short_message(raw: &str) -> String {
    let message = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut message: String = message.chars().take(300).collect();
    if message.is_empty() {
        message.push_str("无错误输出");
    }
    message
}

/// 读到 EOF，最多留 `cap` 字节；超出部分丢弃并标记。
async fn read_capped<R: AsyncRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if buffer.len() < cap {
            let keep = (cap - buffer.len()).min(read);
            buffer.extend_from_slice(&chunk[..keep]);
            if keep < read {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((buffer, truncated))
}

async fn serve_proxy(listener: TcpListener, reach: Reach) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        PROXY_CONNECTION_TIMEOUT,
                        handle_proxy_connection(stream, reach),
                    )
                    .await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn handle_proxy_connection(mut client: TcpStream, reach: Reach) -> Result<()> {
    let (head, leftover) = read_head(&mut client).await?;
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or("HTTP/1.1");
    if method.is_empty() || target.is_empty() {
        return reply_error(&mut client, 400, "Bad Request").await;
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let Ok((host, port)) = parse_authority(target) else {
            return reply_error(&mut client, 400, "Bad Request").await;
        };
        let mut upstream = match connect_public(&host, port, reach).await {
            Ok(stream) => stream,
            Err(error) => {
                tracing::info!("[surf] 浏览器代理拒绝 {host}:{port}: {error}");
                return reply_error(&mut client, 403, "Forbidden").await;
            }
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return Ok(());
    }

    let Ok(url) = url::Url::parse(target) else {
        return reply_error(&mut client, 400, "Bad Request").await;
    };
    if url.scheme() != "http" {
        return reply_error(&mut client, 403, "Forbidden").await;
    }
    let Some(host) = url.host_str().map(str::to_string) else {
        return reply_error(&mut client, 400, "Bad Request").await;
    };
    let Some(port) = url.port_or_known_default() else {
        return reply_error(&mut client, 400, "Bad Request").await;
    };
    let mut upstream = match connect_public(&host, port, reach).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::info!("[surf] 浏览器代理拒绝 http://{host}:{port}: {error}");
            return reply_error(&mut client, 403, "Forbidden").await;
        }
    };
    let origin = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let mut forwarded = format!("{method} {origin} {version}\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("proxy-connection:")
            || lower.starts_with("proxy-authorization:")
            || lower.starts_with("connection:")
        {
            continue;
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    // 明文 HTTP 一条连接只代理一个请求：让源站回完就关，免得 keep-alive
    // 把连接一直挂着。
    forwarded.push_str("Connection: close\r\n\r\n");
    upstream.write_all(forwarded.as_bytes()).await?;
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn reply_error(stream: &mut TcpStream, status: u16, reason: &str) -> Result<()> {
    let response =
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(response.as_bytes()).await;
    Ok(())
}

async fn read_head(stream: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(anyhow!("代理连接在请求头结束前关闭"));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let leftover = buffer[index + 4..].to_vec();
            buffer.truncate(index + 4);
            return Ok((buffer, leftover));
        }
        if buffer.len() > HEAD_LIMIT_BYTES {
            return Err(anyhow!("代理请求头超过上限"));
        }
    }
}

fn parse_authority(authority: &str) -> Result<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest
            .split_once(']')
            .ok_or_else(|| anyhow!("目标地址无效"))?;
        let port = rest
            .strip_prefix(':')
            .ok_or_else(|| anyhow!("目标缺少端口"))?;
        (host.to_string(), port)
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or_else(|| anyhow!("目标缺少端口"))?;
        (host.to_string(), port)
    };
    if host.is_empty() {
        return Err(anyhow!("目标缺少主机名"));
    }
    let port = port.parse::<u16>().map_err(|_| anyhow!("目标端口无效"))?;
    Ok((host, port))
}

async fn connect_public(host: &str, port: u16, reach: Reach) -> Result<TcpStream> {
    let address = resolve_public(host, port, reach).await?;
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| anyhow!("连接目标超时"))?
        .map_err(|error| anyhow!("连接目标失败: {error}"))
}

/// 目标必须是公网地址、且只允许 80/443。域名解析后**逐个**检查，避免解析出
/// 一个公网一个内网时被内网那个接走。
async fn resolve_public(host: &str, port: u16, reach: Reach) -> Result<SocketAddr> {
    if reach == Reach::PublicOnly && !matches!(port, 80 | 443) {
        return Err(anyhow!("只允许标准 HTTP/HTTPS 端口"));
    }
    if let Ok(address) = host.parse::<IpAddr>() {
        if !destination_allowed(address, reach) {
            return Err(anyhow!("禁止访问内网地址"));
        }
        return Ok(SocketAddr::new(address, port));
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || (reach == Reach::PublicOnly
            && (host == "localhost"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host == "metadata.google.internal"))
    {
        return Err(anyhow!("禁止访问本机或内部域名"));
    }
    let mut addresses = tokio::time::timeout(
        RESOLVE_TIMEOUT,
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .map_err(|_| anyhow!("解析目标域名超时"))?
    .map_err(|_| anyhow!("无法解析目标域名"))?;
    let mut chosen = None;
    for address in addresses.by_ref() {
        if !destination_allowed(address.ip(), reach) {
            return Err(anyhow!("目标域名解析到了内网地址"));
        }
        if chosen.is_none() {
            chosen = Some(address);
        }
    }
    chosen.ok_or_else(|| anyhow!("目标域名没有可用地址"))
}

fn destination_allowed(address: IpAddr, reach: Reach) -> bool {
    match reach {
        Reach::PublicOnly => crate::public_ip::is_public_ip(address),
        #[cfg(test)]
        Reach::Loopback => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{Reach, parse_authority, resolve_public};

    #[test]
    fn authority_parses_ipv4_and_ipv6_targets() {
        assert_eq!(
            parse_authority("example.com:443").expect("authority"),
            ("example.com".to_string(), 443)
        );
        assert_eq!(
            parse_authority("[::1]:443").expect("authority"),
            ("::1".to_string(), 443)
        );
        assert!(parse_authority("example.com").is_err());
        assert!(parse_authority(":443").is_err());
        assert!(parse_authority("example.com:not-a-port").is_err());
    }

    /// 代理只放行公网 80/443；内网地址、回环、奇怪端口都必须被拒。
    ///
    /// 变异：把 `destination_allowed` 的 `PublicOnly` 分支改成 `true`，
    /// `127.0.0.1` 与 `169.254.169.254` 两条会放行，本用例变红。
    #[tokio::test]
    async fn private_destinations_are_refused() {
        for host in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.1",
            "169.254.169.254",
            "::1",
            "fe80::1",
        ] {
            assert!(
                resolve_public(host, 443, Reach::PublicOnly).await.is_err(),
                "{host} 不该被放行"
            );
        }
        assert!(
            resolve_public("1.1.1.1", 8080, Reach::PublicOnly)
                .await
                .is_err()
        );
        assert!(
            resolve_public("1.1.1.1", 80, Reach::PublicOnly)
                .await
                .is_ok()
        );
        assert!(
            resolve_public("1.1.1.1", 443, Reach::PublicOnly)
                .await
                .is_ok()
        );
    }

    /// 端到端冒烟：本地夹具页面只有 `<script>`，正文由脚本写进 DOM。
    ///
    /// 这条用例把"本地代理 → 明文 HTTP 转发 → Chrome 执行脚本 → --dump-dom"
    /// 整条链路跑一遍；CI 没有浏览器，只能本机手动跑：
    /// `cargo test -p model --lib --locked renders_script_generated -- --ignored --nocapture`
    ///
    /// 变异：把 `run_browser` 里的 `--dump-dom` 删掉（或把 `--proxy-server`
    /// 删掉），本用例变红。
    #[tokio::test]
    #[ignore = "需要本机装无头 Chrome/Chromium"]
    async fn renders_script_generated_text_over_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while std::time::Instant::now() < deadline {
                let Ok(accepted) =
                    tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                        .await
                else {
                    break;
                };
                let Ok((mut socket, _)) = accepted else {
                    break;
                };
                let body = "<html><body><main><div id=app></div></main><script>\
                    document.getElementById('app').textContent='脚本渲染出来的正文';\
                    </script></body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let url = url::Url::parse(&format!("http://127.0.0.1:{port}/")).expect("url");
        let dom = super::render_dom_with(&url, Reach::Loopback)
            .await
            .expect("render");
        server.abort();
        assert!(dom.contains("脚本渲染出来的正文"), "{dom}");
    }
}

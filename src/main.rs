use kovi::build_bot;
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

/// 启动阶段等待 OneBot 端点时的单次连接超时。
const ENDPOINT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 启动阶段退避上限（秒）。NapCat 重启一般 10-30 秒，再长就没必要更密了。
const ENDPOINT_MAX_BACKOFF_SECS: u64 = 30;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let no_qq_env = std::env::var("KOVI_NO_QQ").ok();
    if should_run_headless(&args, no_qq_env.as_deref()) {
        model::run_headless();
        return;
    }
    let endpoint = validate_access_token();
    if let Some((host, port)) = endpoint {
        wait_for_onebot_endpoint(&host, port);
    }
    build_bot!(model).run();
}

/// 判断是否应脱离 QQ/OneBot 以无头服务器模式启动（`--headless` / `--no-qq` 或 `KOVI_NO_QQ=1/true`）。
fn should_run_headless(args: &[String], no_qq_env: Option<&str>) -> bool {
    let flag = args
        .iter()
        .skip(1)
        .any(|a| a == "--headless" || a == "--no-qq");
    let env_on = no_qq_env.is_some_and(|v| {
        let s = v.trim();
        s == "1" || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes")
    });
    flag || env_on
}

/// 启动前验证 OneBot 访问令牌，防止使用危险的占位值。
///
/// 顺带把 `[server]` 的 host/port 返给调用方，供启动阶段等待端点就绪。
fn validate_access_token() -> Option<(String, u16)> {
    let config_path = Path::new("kovi.conf.toml");
    if !config_path.exists() {
        eprintln!("警告：未找到 kovi.conf.toml 配置文件，跳过令牌验证");
        return None;
    }

    let config_content = match fs::read_to_string(config_path) {
        Ok(content) => content,
        Err(error) => {
            eprintln!("警告：无法读取 kovi.conf.toml: {error}");
            return None;
        }
    };

    let config: toml::Value = match toml::from_str(&config_content) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("警告：kovi.conf.toml 解析失败: {error}");
            return None;
        }
    };

    let server = config.get("server")?;

    // 检查示例占位值（致命错误）
    if let Some(token) = server.get("access_token")
        && let Some(token_str) = token.as_str()
    {
        if token_str.contains("CHANGE_ME") {
            eprintln!(
                "\n致命错误：OneBot 访问令牌（access_token）仍然是示例占位值！\n\
                 请将 kovi.conf.toml 中的令牌改为安全的强随机字符串。\n"
            );
            std::process::exit(1);
        }

        // 空令牌 + 非本地回环地址：安全警告（不阻断启动）
        if token_str.is_empty()
            && let Some(host) = server.get("host")
            && let Some(host_str) = host.as_str()
            && !is_loopback_host(host_str)
        {
            eprintln!(
                "\n警告：OneBot 访问令牌（access_token）为空，且连接的主机不是本地回环地址 ({})。\n\
                 这可能存在安全风险。建议设置安全的随机令牌。\n",
                host_str
            );
        }
    }

    server_endpoint(server)
}

/// 从 `[server]` 段取出 `(host, port)`；缺字段或端口非法时返回 `None`。
fn server_endpoint(server: &toml::Value) -> Option<(String, u16)> {
    let host = server.get("host")?.as_str()?.trim();
    if host.is_empty() {
        return None;
    }
    let port = server.get("port")?.as_integer()?;
    let port = u16::try_from(port).ok()?;
    Some((host.to_string(), port))
}

/// 判断端点是否可以建立 TCP 连接（不握手、不鉴权，只看端口通不通）。
fn endpoint_reachable(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
}

/// 等待 OneBot 端点（NapCat）就绪后再启动机器人。
///
/// 为什么必须在这里等：`kovi::bot::Bot::run` 在连接失败时会**直接返回**，
/// 进程随之退出，systemd 每 20 秒拉起一次。2026-11-23 12:29 NapCat 掉线，
/// 这个循环跑了 100 次（每次都要重建连接池、重同步访问名单），管理台跟着
/// 502 了 40 分钟。在这里原地等待，进程保持存活，NapCat 一回来立刻接上。
///
/// 只覆盖**启动阶段**的等待：已经在跑之后连接断开，仍然交给 systemd 重启
/// （那时插件任务已经在跑，进程内重建会重复接管消息）。
fn wait_for_onebot_endpoint(host: &str, port: u16) {
    let mut delay = 1_u64;
    let mut attempts = 0_u64;
    loop {
        if endpoint_reachable(host, port, ENDPOINT_CONNECT_TIMEOUT) {
            if attempts > 0 {
                eprintln!("OneBot 端点 {host}:{port} 已就绪（等待了 {attempts} 次），继续启动");
            }
            return;
        }

        attempts += 1;
        // 第一次必喊，之后每 10 次喊一次：端点长期不可用时也别把日志刷屏。
        if attempts == 1 || attempts.is_multiple_of(10) {
            eprintln!(
                "OneBot 端点 {host}:{port} 尚未就绪（第 {attempts} 次尝试），{delay} 秒后重试；进程保持存活"
            );
        }
        std::thread::sleep(Duration::from_secs(delay));
        delay = (delay * 2).min(ENDPOINT_MAX_BACKOFF_SECS);
    }
}

/// 判断主机地址是否为本地回环地址
fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1"
        || host == "localhost"
        || host == "::1"
        || host == "0:0:0:0:0:0:0:1"
        || host.eq_ignore_ascii_case("localhost")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn endpoint_reachable_reports_listening_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("测试用监听端口");
        let port = listener.local_addr().expect("本地地址").port();
        assert!(endpoint_reachable(
            "127.0.0.1",
            port,
            Duration::from_millis(500)
        ));
    }

    #[test]
    fn endpoint_reachable_reports_closed_port() {
        // 分配一个端口再立刻释放：此刻它几乎不可能被别的进程占住。
        let listener = TcpListener::bind("127.0.0.1:0").expect("测试用监听端口");
        let port = listener.local_addr().expect("本地地址").port();
        drop(listener);
        assert!(!endpoint_reachable(
            "127.0.0.1",
            port,
            Duration::from_millis(300)
        ));
    }

    #[test]
    fn server_endpoint_requires_host_and_port() {
        let value: toml::Value = toml::from_str(
            r#"
            [server]
            host = "127.0.0.1"
            port = 6099
            "#,
        )
        .expect("合法 TOML");
        let server = value.get("server").expect("server 段");
        assert_eq!(
            server_endpoint(server),
            Some(("127.0.0.1".to_string(), 6099))
        );
    }

    #[test]
    fn server_endpoint_rejects_out_of_range_port() {
        let value: toml::Value = toml::from_str(
            r#"
            [server]
            host = "127.0.0.1"
            port = 70000
            "#,
        )
        .expect("合法 TOML");
        let server = value.get("server").expect("server 段");
        assert_eq!(server_endpoint(server), None);
    }

    #[test]
    fn server_endpoint_rejects_blank_host() {
        let value: toml::Value = toml::from_str(
            r#"
            [server]
            host = "  "
            port = 6099
            "#,
        )
        .expect("合法 TOML");
        let server = value.get("server").expect("server 段");
        assert_eq!(server_endpoint(server), None);
    }

    #[test]
    fn headless_mode_triggers_on_flag_or_env_only() {
        let bin = vec!["kovi-bot".to_string()];
        assert!(!should_run_headless(&bin, None));
        assert!(!should_run_headless(&bin, Some("0")));
        assert!(!should_run_headless(&bin, Some("false")));
        assert!(should_run_headless(&bin, Some("1")));
        assert!(should_run_headless(&bin, Some("TRUE")));
        let with_flag = vec!["kovi-bot".to_string(), "--headless".to_string()];
        assert!(should_run_headless(&with_flag, None));
        let with_no_qq = vec!["kovi-bot".to_string(), "--no-qq".to_string()];
        assert!(should_run_headless(&with_no_qq, Some("0")));
    }
}

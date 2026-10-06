use kovi::build_bot;
use std::fs;
use std::path::Path;

fn main() {
    validate_access_token();
    build_bot!(model).run();
}

/// 启动前验证 OneBot 访问令牌，防止使用危险的占位值
fn validate_access_token() {
    let config_path = Path::new("kovi.conf.toml");
    if !config_path.exists() {
        eprintln!("警告：未找到 kovi.conf.toml 配置文件，跳过令牌验证");
        return;
    }

    let config_content = match fs::read_to_string(config_path) {
        Ok(content) => content,
        Err(error) => {
            eprintln!("警告：无法读取 kovi.conf.toml: {error}");
            return;
        }
    };

    let config: toml::Value = match toml::from_str(&config_content) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("警告：kovi.conf.toml 解析失败: {error}");
            return;
        }
    };

    let Some(server) = config.get("server") else {
        return;
    };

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
}

/// 判断主机地址是否为本地回环地址
fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1"
        || host == "localhost"
        || host == "::1"
        || host == "0:0:0:0:0:0:0:1"
        || host.eq_ignore_ascii_case("localhost")
}

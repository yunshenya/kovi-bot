use kovi::build_bot;
use std::fs;
use std::path::Path;

fn main() {
    validate_access_token();
    build_bot!(model).run();
}

/// 启动前验证 OneBot 访问令牌，防止使用危险的占位值或空值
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

    if let Some(server) = config.get("server")
        && let Some(token) = server.get("access_token")
        && let Some(token_str) = token.as_str()
    {
        if token_str.is_empty() {
            panic!(
                "致命错误：OneBot 访问令牌（access_token）为空！请在 kovi.conf.toml 中设置安全的随机令牌。"
            );
        }
        if token_str.contains("CHANGE_ME")
            || token_str == "CHANGE_ME_TO_A_STRONG_RANDOM_TOKEN"
        {
            panic!(
                "致命错误：OneBot 访问令牌（access_token）仍然是示例占位值！请将 kovi.conf.toml 中的令牌改为安全的强随机字符串。"
            );
        }
    }
}

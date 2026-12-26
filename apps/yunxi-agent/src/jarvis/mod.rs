// SPDX-License-Identifier: GPL-3.0-only
//! 无 QQ 独立贾维斯常驻服务器模式（`yunxi-agent jarvis`）。

pub mod adapters;
pub mod llm;
pub mod multimodal;
mod onebot_image;
pub mod persona;
pub mod sensors;
pub mod server;
pub mod tools;
pub mod ui;
pub mod usage;

use server::{JarvisConfig, serve_jarvis};
use std::path::PathBuf;

pub const JARVIS_HELP: &str = "yunxi-agent jarvis [--bind 127.0.0.1:7098] [--state-dir ./runtime/jarvis] [--poll-secs 15] [--watch-url URL]... [--watch-service UNIT]... [--token TOKEN]";

pub async fn run_cli<I>(mut args: I) -> Result<(), Box<dyn std::error::Error>>
where
    I: Iterator<Item = String>,
{
    let mut cfg = JarvisConfig::default();
    while let Some(flag) = args.next() {
        let mut next_val = || -> Result<String, Box<dyn std::error::Error>> {
            args.next()
                .ok_or_else(|| format!("missing value for {flag}\n{JARVIS_HELP}").into())
        };
        match flag.as_str() {
            "--bind" => cfg.bind_addr = next_val()?,
            "--state-dir" => cfg.state_dir = PathBuf::from(next_val()?),
            "--config-dir" => cfg.config_dir = Some(PathBuf::from(next_val()?)),
            "--poll-secs" => cfg.poll_interval_secs = next_val()?.parse()?,
            "--watch-url" => cfg.watch_urls.push(next_val()?),
            "--watch-service" => cfg.watch_services.push(next_val()?),
            "--token" => cfg.explicit_token = Some(next_val()?),
            "--help" | "-h" => {
                println!("{JARVIS_HELP}");
                return Ok(());
            }
            other => return Err(format!("unknown jarvis option {other}\n{JARVIS_HELP}").into()),
        }
    }
    serve_jarvis(cfg).await
}

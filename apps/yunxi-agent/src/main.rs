// SPDX-License-Identifier: GPL-3.0-only
//! 芸汐（Yunxi）统一大脑主入口：
//! - `yunxi-agent jarvis [...]`：常驻三层脑科学多模态与开放世界服务
//! - `yunxi-agent loop --benchmark | --shadow | --train-habit | --train-jepa | --compare-workspace`：离线基准与自监督训练

mod jarvis;

use std::env;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const HELP: &str = "\
yunxi-agent jarvis [--bind 127.0.0.1:7098] [--state-dir ./runtime/jarvis] [--config-dir ./] [--poll-secs 15] [--watch-url URL]... [--watch-service UNIT]... [--token TOKEN]
yunxi-agent loop --benchmark | --shadow | --train-habit | --train-jepa | --compare-workspace";

#[tokio::main]
async fn main() -> Result<()> {
    let first = env::args().nth(1);
    match first.as_deref() {
        None | Some("--help") | Some("-h") => {
            println!("{HELP}");
            Ok(())
        }
        Some("jarvis") => {
            jarvis::run_cli(env::args().skip(2)).await?;
            Ok(())
        }
        Some("loop") => {
            let mut args = env::args().skip(2);
            let value = match (args.next().as_deref(), args.next()) {
                (Some("--benchmark"), None) => {
                    let report = yunxi_runtime::continuous::run_human_likeness_benchmark();
                    if report.failed > 0 {
                        return Err(format!(
                            "human-likeness benchmark failed: {} scenario(s)",
                            report.failed
                        )
                        .into());
                    }
                    serde_json::to_value(report)?
                }
                (Some("--shadow"), None) => {
                    let report = yunxi_runtime::continuous::run_default_shadow_comparison();
                    serde_json::to_value(report)?
                }
                (Some("--compare-workspace"), None) => serde_json::to_value(
                    yunxi_runtime::continuous::workspace_comparison::benchmark(),
                )?,
                (Some("--train-habit"), None) => {
                    let report = yunxi_runtime::continuous::run_habit_training_pipeline();
                    serde_json::to_value(report)?
                }
                (Some("--train-jepa"), None) => {
                    let report = yunxi_runtime::continuous::run_intact_jepa_benchmark();
                    serde_json::to_value(report)?
                }
                _ => return Err(HELP.into()),
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(())
        }
        _ => Err(HELP.into()),
    }
}

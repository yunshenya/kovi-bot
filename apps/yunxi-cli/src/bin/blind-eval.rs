//! 双盲两臂盲评的命令行驱动。
//!
//! ```text
//! blind-eval blind  <材料.json>   # 输出：判据哈希 + 给评分者的盲化对照
//! blind-eval report <材料.json>   # 输出：逐轴结论；任一轴未过则退出码非零
//! ```
//!
//! 两段式的理由见 `yunxi_cli::blind_eval_driver` 的模块文档：评分者手上
//! **不能**同时有两臂身份与评分，否则不叫盲评。
//!
//! 材料格式见 `apps/yunxi-cli/src/blind_eval_driver.rs` 里的测试夹具。

use std::io::Read;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [stage, path] = args.as_slice() else {
        eprintln!("用法: blind-eval <blind|report> <材料.json>");
        return ExitCode::from(2);
    };
    let mut raw = String::new();
    let source: Box<dyn Read> = if path == "-" {
        Box::new(std::io::stdin())
    } else {
        match std::fs::File::open(path) {
            Ok(file) => Box::new(file),
            Err(error) => {
                eprintln!("读不到 {path}: {error}");
                return ExitCode::from(2);
            }
        }
    };
    if let Err(error) = source.take(64 * 1024 * 1024).read_to_string(&mut raw) {
        eprintln!("读 {path} 失败: {error}");
        return ExitCode::from(2);
    }

    match stage.as_str() {
        "blind" => match yunxi_cli::blind_stage(&raw) {
            Ok(output) => {
                println!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("盲化失败: {error}");
                ExitCode::from(2)
            }
        },
        "report" => match yunxi_cli::report_stage(&raw) {
            Ok((report, summary)) => {
                println!("{summary}");
                println!();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
                );
                // **判不了也是非零**：没有一个数能声称"整体不劣化"，
                // 所以退出码只能是"每一条轴都过了吗"。
                if report.all_axes_pass() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
            Err(error) => {
                eprintln!("出结论失败: {error}");
                ExitCode::from(2)
            }
        },
        other => {
            eprintln!("未知子命令 {other}：只认 blind / report");
            ExitCode::from(2)
        }
    }
}

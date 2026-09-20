//! 从语料里挖出**蒸馏候选**：真实群聊上下文，交给教师模型补上"她会怎么回"。
//!
//! ```text
//! persona-distill <语料.jsonl> [--min-turns N] > 候选.jsonl
//! ```
//!
//! 全部逻辑在 `model::run_persona_distill_cli` 里（bin 只是壳——与
//! `yunxi-memory-migrate` 同一个写法：逻辑留在 lib 里才带得上单元测试）。
//! 输入是 `GET /api/corpus/export` 的产出；输出还是同一种形状，
//! 只是 `messages` 里只剩真实群聊轮次，最后一条一定是用户说的。

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut stdout = std::io::stdout();
    match model::run_persona_distill_cli(std::env::args().skip(1).collect(), &mut stdout) {
        Ok(summary) => {
            let _ = stdout.flush();
            eprintln!("{summary}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
    }
}

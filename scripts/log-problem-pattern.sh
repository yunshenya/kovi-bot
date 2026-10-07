#!/usr/bin/env bash
# Shared matcher for bot problem log lines (warn / error / panic).
#
# After PR #34, tracing events go through Kovi's `log` logger (kovi 0.12.7,
# `src/logger.rs`). That formatter emits:
#   Info:  [MM-DD HH:MM:SS] message            (no level tag)
#   Warn:  [Warn] [MM-DD HH:MM:SS]: message
#   Error: [Error] [MM-DD HH:MM:SS]: message
#   Debug/Trace: [Debug]/[Trace] [MM-DD HH:MM:SS]: message
# Remaining `println!` / `eprintln!` in this repo still use [INFO]/[WARN]/[ERROR].
#
# Journal default format prefixes `kovi-bot[PID]:`, so this pattern is
# unanchored. `journalctl -o cat` strips that prefix; do not put `^` back
# unless the prefix is stripped first.
#
# Count with: grep -ciE "$LOG_PROBLEM_GREP"
# (`-i` covers [WARN]/[Warn]/[warn] and [ERROR]/[Error]/[error].)
#
# Usage:
#   . scripts/log-problem-pattern.sh
#   journalctl ... | count_log_problems
#   scripts/log-problem-pattern.sh < logfile

LOG_PROBLEM_GREP='\[(WARN|ERROR)\]|panicked'

count_log_problems() {
  grep -ciE "$LOG_PROBLEM_GREP" || true
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  count_log_problems
fi

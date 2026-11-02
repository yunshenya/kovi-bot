// SPDX-License-Identifier: GPL-3.0-only
//! P2 parity handlers. Returns `None` for function names this module does not own.
use surf::js::Val;

pub fn run(_fname: &str, _a: &Val, _case: &Val) -> Option<Result<Val, String>> {
    None
}

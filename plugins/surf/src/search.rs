// SPDX-License-Identifier: GPL-3.0-only
//! Model-facing `web_search` / `web_fetch` tools: surf owns the contract only.
//!
//! surf 不直接发 HTTP（端口层只认 OneBot），执行由宿主注入：
//! 宿主启动时调用 [`install`]，把"怎么搜、怎么抓"留给宿主（代理、凭据、SSRF
//! 校验、超时都在那边）。没注入时工具返回可读错误，而不是假装做过。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

/// Tool name offered to the model. surfcore exposes it as
/// `mcp__web-search-safe__web_search`; [`crate::allowlist::canonical_name`]
/// maps that spelling onto this one.
pub const WEB_SEARCH_TOOL: &str = "web_search";
/// ``mcp__web-search-safe__web_fetch`` in surfcore's preset maps here.
pub const WEB_FETCH_TOOL: &str = "web_fetch";

pub const MAX_QUERY_CHARS: usize = 256;
/// Keep the tool result small enough to stay cheap in the next turn.
pub const MAX_RESULT_CHARS: usize = 4_000;

pub type SearchFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

/// One web backend (search + fetch), installed by the host.
pub trait WebProvider: Send + Sync {
    /// Return a human-readable result block (titles, links, snippets).
    fn search<'a>(&'a self, query: &'a str, limit: usize, max_chars: usize) -> SearchFuture<'a>;

    /// Fetch one public URL and return its readable text.
    fn fetch<'a>(&'a self, url: &'a str, max_chars: usize) -> SearchFuture<'a>;
}

static PROVIDER: OnceLock<Arc<dyn WebProvider>> = OnceLock::new();

/// Install the host provider once. A second install is rejected (returns
/// `false`) so two hosts cannot silently fight over the same process.
pub fn install(provider: Arc<dyn WebProvider>) -> bool {
    PROVIDER.set(provider).is_ok()
}

pub fn provider() -> Option<&'static Arc<dyn WebProvider>> {
    PROVIDER.get()
}

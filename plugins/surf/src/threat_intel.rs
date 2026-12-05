// SPDX-License-Identifier: GPL-3.0-only
//! Model-facing `threat_lookup` tool: surf owns the contract only.
//!
//! 和 `search` / `mc` 同一形状：surf 只做指标分类与工具边界，真正的 HTTP、
//! 凭据、配额都在宿主（`plugins/model/src/host/threat_intel.rs`）。没装后端时
//! 工具返回可读错误，而不是假装查过。
//!
//! 分类放在这里（而不是宿主）有两个原因：它是纯函数，能不连网地测；
//! 而且**只有分类器能构造 [`Indicator`]**——宿主拿到的值一定已经过校验，
//! 不可能把 `../../etc/passwd` 这类东西拼进上游 URL 的路径里。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use serde_json::Value;

/// 模型能看到的工具名。
pub const THREAT_LOOKUP_TOOL: &str = "threat_lookup";

/// 指标长度上限。域名最长 253 字符，其余类型都远小于它。
pub const MAX_INDICATOR_CHARS: usize = 253;

pub type IntelFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// 查询一个已经校验过的指标，返回给模型的 JSON。
///
/// 实现必须在结果里写清每个来源的状态：`ok` / `skipped`（没配凭据）/
/// `error`（查询失败）。"某个来源没配"和"查了没命中"是两件事，混在一起
/// 会让模型把"查不了"说成"安全"。
pub trait ThreatIntelProvider: Send + Sync {
    fn lookup<'a>(&'a self, indicator: &'a Indicator) -> IntelFuture<'a>;
}

static PROVIDER: OnceLock<Arc<dyn ThreatIntelProvider>> = OnceLock::new();

/// 安装宿主后端。进程内只装一次；第二次返回 `false`，避免两个宿主
/// 静默抢同一个进程。
pub fn install(provider: Arc<dyn ThreatIntelProvider>) -> bool {
    PROVIDER.set(provider).is_ok()
}

pub fn provider() -> Option<&'static Arc<dyn ThreatIntelProvider>> {
    PROVIDER.get()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndicatorKind {
    Ip,
    Domain,
    Hash,
    Cve,
}

impl IndicatorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ip => "ip",
            Self::Domain => "domain",
            Self::Hash => "hash",
            Self::Cve => "cve",
        }
    }
}

/// 校验过的指标。只能由 [`classify`] 构造。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Indicator {
    kind: IndicatorKind,
    value: String,
}

impl Indicator {
    pub fn kind(&self) -> IndicatorKind {
        self.kind
    }

    /// 规范化后的值（IP 去掉冗余写法、域名与哈希转小写、CVE 转大写）。
    pub fn value(&self) -> &str {
        &self.value
    }
}

/// 判断一个自由文本是 IP / 域名 / 文件哈希 / CVE 中的哪一种，并规范化。
///
/// 判断顺序是 IP → 哈希 → CVE → 域名：32 位十六进制既像哈希也像单标签域名，
/// 但域名至少要两个标签，所以不会互相误判；IP 必须先于域名（`1.2.3.4`
/// 的每个标签都满足域名规则）。
pub fn classify(raw: &str) -> Result<Indicator, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("指标参数不能为空：传 IP、域名、文件哈希或 CVE 编号".to_string());
    }
    if trimmed.chars().count() > MAX_INDICATOR_CHARS {
        return Err(format!(
            "指标参数太长（{} 字符，最多 {MAX_INDICATOR_CHARS}）",
            trimmed.chars().count()
        ));
    }
    // 允许 `[2001:db8::1]` 这种带方括号的写法（浏览器地址栏的习惯）。
    let plain = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(address) = plain.parse::<std::net::IpAddr>() {
        return Ok(Indicator {
            kind: IndicatorKind::Ip,
            value: address.to_string(),
        });
    }
    if let Some(hash) = normalize_hash(trimmed) {
        return Ok(Indicator {
            kind: IndicatorKind::Hash,
            value: hash,
        });
    }
    if let Some(cve) = normalize_cve(trimmed) {
        return Ok(Indicator {
            kind: IndicatorKind::Cve,
            value: cve,
        });
    }
    if let Some(domain) = normalize_domain(trimmed) {
        return Ok(Indicator {
            kind: IndicatorKind::Domain,
            value: domain,
        });
    }
    Err(format!(
        "`{trimmed}` 的格式看起来不是 IP / 域名 / 文件哈希 / CVE 编号。\
         IP 传 1.2.3.4（IPv6 直接传地址）；域名传 example.com；\
         哈希传 32/40/64 位十六进制；漏洞传 CVE-2024-3400。"
    ))
}

/// MD5（32）/ SHA-1（40）/ SHA-256（64），只接受十六进制。
fn normalize_hash(raw: &str) -> Option<String> {
    let value = raw.trim();
    if !matches!(value.len(), 32 | 40 | 64) {
        return None;
    }
    if !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

/// `CVE-YYYY-NNNN`：年份四位，编号 4–7 位（历史上有 `CVE-2021-0001` 这类补零写法）。
fn normalize_cve(raw: &str) -> Option<String> {
    let upper = raw.trim().to_ascii_uppercase();
    let rest = upper.strip_prefix("CVE-")?;
    let (year, number) = rest.split_once('-')?;
    if year.len() != 4 || !year.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    if !(4..=7).contains(&number.len()) || !number.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let year: u32 = year.parse().ok()?;
    // CVE 编号从 1999 年开始；上限留一点余量，防止把 2222 这类笔误放过去。
    if !(1999..=2100).contains(&year) {
        return None;
    }
    Some(format!("CVE-{year}-{number}"))
}

/// 公网域名：至少两个标签，ASCII（IDN 要求调用方先转 punycode）。
///
/// 字符集按主机名规则收窄到 `[a-z0-9-]`，因此不可能把 `/`、`?`、`@`、`:`、
/// 空格或控制字符带进上游 URL。
fn normalize_domain(raw: &str) -> Option<String> {
    let value = raw.trim().trim_end_matches('.');
    if value.is_empty() || value.len() > MAX_INDICATOR_CHARS || !value.is_ascii() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    let labels: Vec<&str> = lower.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            return None;
        }
    }
    let tld = labels.last()?;
    if tld.len() < 2 || !tld.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    Some(lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_of(raw: &str) -> IndicatorKind {
        classify(raw)
            .unwrap_or_else(|error| panic!("{raw} 应能分类：{error}"))
            .kind()
    }

    fn value_of(raw: &str) -> String {
        classify(raw)
            .unwrap_or_else(|error| panic!("{raw} 应能分类：{error}"))
            .value()
            .to_string()
    }

    #[test]
    fn classifies_ip_and_normalizes_it() {
        assert_eq!(kind_of("1.2.3.4"), IndicatorKind::Ip);
        assert_eq!(value_of(" 1.2.3.4 "), "1.2.3.4");
        assert_eq!(kind_of("2001:db8::1"), IndicatorKind::Ip);
        assert_eq!(kind_of("[2001:db8::1]"), IndicatorKind::Ip);
        // 规范化：去掉前导零与大小写差异。
        assert_eq!(value_of("2001:0DB8:0:0:0:0:0:1"), "2001:db8::1");
        // IP 必须先于域名：1.2.3.4 的每个标签都满足域名规则。
        assert_eq!(kind_of("1.2.3.4"), IndicatorKind::Ip);
    }

    #[test]
    fn classifies_hashes_by_length_and_normalizes_case() {
        for (raw, length) in [
            ("d41d8cd98f00b204e9800998ecf8427e", 32),
            ("da39a3ee5e6b4b0d3255bfef95601890afd80709", 40),
            (
                "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855",
                64,
            ),
        ] {
            assert_eq!(kind_of(raw), IndicatorKind::Hash);
            assert_eq!(value_of(raw).len(), length);
            assert_eq!(value_of(raw), raw.to_ascii_lowercase());
        }
        // 长度不对、含非十六进制字符都不是哈希。
        assert!(classify("d41d8cd98f00b204e9800998ecf8427").is_err());
        assert!(classify("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
    }

    #[test]
    fn classifies_cve_case_insensitively() {
        assert_eq!(kind_of("CVE-2024-3400"), IndicatorKind::Cve);
        assert_eq!(value_of("cve-2024-3400"), "CVE-2024-3400");
        assert_eq!(value_of("Cve-2021-0001"), "CVE-2021-0001");
        // 年份与编号的边界：1998 太早、编号 3 位太短、7 位之后太长。
        assert!(classify("CVE-1998-1234").is_err());
        assert!(classify("CVE-2024-123").is_err());
        assert!(classify("CVE-2024-12345678").is_err());
    }

    #[test]
    fn classifies_domains_and_rejects_hostile_shapes() {
        assert_eq!(kind_of("example.com"), IndicatorKind::Domain);
        assert_eq!(value_of("Example.COM"), "example.com");
        assert_eq!(value_of("example.com."), "example.com");
        assert_eq!(kind_of("a-b.c-d.example.co.uk"), IndicatorKind::Domain);

        for hostile in [
            "example.com/../../etc/passwd",
            "example.com?x=1",
            "user@example.com",
            "example.com:443",
            "exa mple.com",
            "-example.com",
            "example-.com",
            "localhost",
            "example.c",
            "exämple.com",
            "example..com",
            "example.123",
            "example_com.com",
        ] {
            assert!(
                classify(hostile).is_err(),
                "{hostile} 不该被当成域名（会把危险字符带进上游 URL）"
            );
        }
    }

    #[test]
    fn rejects_empty_and_overlong_indicators() {
        assert!(classify("   ").is_err());
        let long = "a".repeat(MAX_INDICATOR_CHARS + 1) + ".com";
        assert!(classify(&long).is_err());
    }
}

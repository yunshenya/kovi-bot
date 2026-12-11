// SPDX-License-Identifier: GPL-3.0-only
//! JavaScript value semantics that surfcore's logic depends on.
//!
//! surfcore is plain JavaScript operating on loosely shaped JSON (QQ events,
//! persisted state, config files). To port it 1:1 the coercions have to match
//! exactly: `Number(x)`, `String(x)`, truthiness, `JSON.stringify`, UTF-16
//! string lengths, `Math.round`, `toFixed`, `Number#toString(36)` and the JS
//! regex dialect. [`Val`] is an insertion-ordered JSON value (JS objects keep
//! insertion order; `serde_json::Map` without `preserve_order` does not).

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

/// An insertion-ordered JavaScript/JSON value. `Undefined` stands for a
/// missing property; it never appears inside parsed JSON.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Val {
    #[default]
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Val>),
    Obj(Vec<(String, Val)>),
}

static UNDEFINED: Val = Val::Undefined;

impl Val {
    pub fn str(s: impl Into<String>) -> Val {
        Val::Str(s.into())
    }

    pub fn obj() -> Val {
        Val::Obj(Vec::new())
    }

    /// `value?.[key]` — `undefined` for non-objects and missing keys.
    pub fn get(&self, key: &str) -> &Val {
        match self {
            Val::Obj(entries) => entries
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v)
                .unwrap_or(&UNDEFINED),
            _ => &UNDEFINED,
        }
    }

    /// `Object.hasOwn(value, key)` for plain objects.
    pub fn has(&self, key: &str) -> bool {
        matches!(self, Val::Obj(e) if e.iter().any(|(k, _)| k == key))
    }

    /// `obj[key] = value` — keeps the slot of an existing key, appends otherwise.
    pub fn set(&mut self, key: &str, value: Val) {
        if let Val::Obj(entries) = self {
            if let Some(slot) = entries.iter_mut().find(|(k, _)| k == key) {
                slot.1 = value;
            } else {
                entries.push((key.to_string(), value));
            }
        }
    }

    /// Builder form of [`Val::set`].
    pub fn with(mut self, key: &str, value: impl Into<Val>) -> Val {
        self.set(key, value.into());
        self
    }

    /// `delete obj[key]`.
    pub fn remove(&mut self, key: &str) {
        if let Val::Obj(entries) = self {
            entries.retain(|(k, _)| k != key);
        }
    }

    /// `a ?? b`.
    pub fn or<'a>(&'a self, other: &'a Val) -> &'a Val {
        if self.is_nullish() { other } else { self }
    }

    pub fn is_nullish(&self) -> bool {
        matches!(self, Val::Undefined | Val::Null)
    }

    pub fn is_undefined(&self) -> bool {
        matches!(self, Val::Undefined)
    }

    /// Plain (non-array) object.
    pub fn is_object(&self) -> bool {
        matches!(self, Val::Obj(_))
    }

    pub fn as_array(&self) -> Option<&[Val]> {
        match self {
            Val::Arr(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Val::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn is_true(&self) -> bool {
        matches!(self, Val::Bool(true))
    }

    pub fn is_false(&self) -> bool {
        matches!(self, Val::Bool(false))
    }

    /// JS truthiness (`!!value`).
    pub fn truthy(&self) -> bool {
        match self {
            Val::Undefined | Val::Null => false,
            Val::Bool(b) => *b,
            Val::Num(n) => *n != 0.0 && !n.is_nan(),
            Val::Str(s) => !s.is_empty(),
            Val::Arr(_) | Val::Obj(_) => true,
        }
    }

    /// `Number(value)`.
    pub fn to_number(&self) -> f64 {
        match self {
            Val::Undefined => f64::NAN,
            Val::Null => 0.0,
            Val::Bool(b) => f64::from(u8::from(*b)),
            Val::Num(n) => *n,
            Val::Str(s) => string_to_number(s),
            Val::Arr(a) => match a.len() {
                0 => 0.0,
                1 => string_to_number(&a[0].to_js_string()),
                _ => f64::NAN,
            },
            Val::Obj(_) => f64::NAN,
        }
    }

    /// `String(value)`.
    pub fn to_js_string(&self) -> String {
        match self {
            Val::Undefined => "undefined".into(),
            Val::Null => "null".into(),
            Val::Bool(b) => b.to_string(),
            Val::Num(n) => num_to_string(*n),
            Val::Str(s) => s.clone(),
            Val::Arr(a) => a
                .iter()
                .map(|v| {
                    if v.is_nullish() {
                        String::new()
                    } else {
                        v.to_js_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(","),
            Val::Obj(_) => "[object Object]".into(),
        }
    }

    /// `String(value ?? '')`.
    pub fn to_string_or_empty(&self) -> String {
        if self.is_nullish() {
            String::new()
        } else {
            self.to_js_string()
        }
    }

    /// `JSON.stringify(value)` (no indentation). `undefined` at top level
    /// yields the empty string.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        write_json(self, &mut out);
        out
    }

    /// Lossless conversion to `serde_json::Value` (key order follows serde_json).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    pub fn from_json(v: &serde_json::Value) -> Val {
        match v {
            serde_json::Value::Null => Val::Null,
            serde_json::Value::Bool(b) => Val::Bool(*b),
            serde_json::Value::Number(n) => Val::Num(n.as_f64().unwrap_or(f64::NAN)),
            serde_json::Value::String(s) => Val::Str(s.clone()),
            serde_json::Value::Array(a) => Val::Arr(a.iter().map(Val::from_json).collect()),
            serde_json::Value::Object(o) => Val::Obj(
                o.iter()
                    .map(|(k, v)| (k.clone(), Val::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// Strict equality (`===`) for primitives; objects/arrays compare unequal
    /// (reference identity never holds between separately built values).
    pub fn strict_eq(&self, other: &Val) -> bool {
        match (self, other) {
            (Val::Undefined, Val::Undefined) | (Val::Null, Val::Null) => true,
            (Val::Bool(a), Val::Bool(b)) => a == b,
            (Val::Num(a), Val::Num(b)) => a == b,
            (Val::Str(a), Val::Str(b)) => a == b,
            _ => false,
        }
    }
}

impl From<bool> for Val {
    fn from(b: bool) -> Val {
        Val::Bool(b)
    }
}
impl From<f64> for Val {
    fn from(n: f64) -> Val {
        Val::Num(n)
    }
}
impl From<i64> for Val {
    fn from(n: i64) -> Val {
        Val::Num(n as f64)
    }
}
impl From<usize> for Val {
    fn from(n: usize) -> Val {
        Val::Num(n as f64)
    }
}
impl From<&str> for Val {
    fn from(s: &str) -> Val {
        Val::Str(s.to_string())
    }
}
impl From<String> for Val {
    fn from(s: String) -> Val {
        Val::Str(s)
    }
}
impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(v: Option<T>) -> Val {
        v.map_or(Val::Null, Into::into)
    }
}
impl From<Vec<Val>> for Val {
    fn from(v: Vec<Val>) -> Val {
        Val::Arr(v)
    }
}

impl Serialize for Val {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Val::Undefined | Val::Null => s.serialize_unit(),
            Val::Bool(b) => s.serialize_bool(*b),
            Val::Num(n) => {
                if n.is_finite() {
                    s.serialize_f64(*n)
                } else {
                    s.serialize_unit()
                }
            }
            Val::Str(v) => s.serialize_str(v),
            Val::Arr(a) => {
                let mut seq = s.serialize_seq(Some(a.len()))?;
                for v in a {
                    seq.serialize_element(v)?;
                }
                seq.end()
            }
            Val::Obj(entries) => {
                let mut map = s.serialize_map(None)?;
                for (k, v) in entries.iter().filter(|(_, v)| !v.is_undefined()) {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Val {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Val, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Val;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Val, E> {
                Ok(Val::Null)
            }
            fn visit_none<E: de::Error>(self) -> Result<Val, E> {
                Ok(Val::Null)
            }
            fn visit_bool<E: de::Error>(self, b: bool) -> Result<Val, E> {
                Ok(Val::Bool(b))
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Val, E> {
                Ok(Val::Num(n as f64))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Val, E> {
                Ok(Val::Num(n as f64))
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<Val, E> {
                Ok(Val::Num(n))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Val, E> {
                Ok(Val::Str(s.to_string()))
            }
            fn visit_string<E: de::Error>(self, s: String) -> Result<Val, E> {
                Ok(Val::Str(s))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Val, A::Error> {
                let mut out = Vec::new();
                while let Some(v) = seq.next_element()? {
                    out.push(v);
                }
                Ok(Val::Arr(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Val, A::Error> {
                let mut out = Val::obj();
                while let Some((k, v)) = map.next_entry::<String, Val>()? {
                    out.set(&k, v);
                }
                Ok(out)
            }
        }
        d.deserialize_any(V)
    }
}

fn write_json(v: &Val, out: &mut String) {
    match v {
        Val::Undefined => {}
        Val::Null => out.push_str("null"),
        Val::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Val::Num(n) => {
            if n.is_finite() {
                out.push_str(&num_to_string(*n));
            } else {
                out.push_str("null");
            }
        }
        Val::Str(s) => write_json_str(s, out),
        Val::Arr(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if item.is_undefined() {
                    out.push_str("null");
                } else {
                    write_json(item, out);
                }
            }
            out.push(']');
        }
        Val::Obj(entries) => {
            out.push('{');
            let mut first = true;
            for (k, item) in entries.iter().filter(|(_, v)| !v.is_undefined()) {
                if !first {
                    out.push(',');
                }
                first = false;
                write_json_str(k, out);
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ── whitespace / trim ────────────────────────────────────────────────────

/// ECMAScript WhiteSpace + LineTerminator (what `\s` and `trim()` use).
pub fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String#trim()`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_ws)
}

/// `String#trimEnd()`.
pub fn trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_ws)
}

// ── UTF-16 string helpers (`length`, `slice`) ───────────────────────────

/// `string.length` (UTF-16 code units).
pub fn len16(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `string.slice(start, end)` with non-negative indices in UTF-16 units.
/// A cut through a surrogate pair cannot be represented in a Rust `String`;
/// the dangling half becomes U+FFFD (JS would keep a lone surrogate).
pub fn slice16(s: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let end = end.min(units.len());
    let start = start.min(end);
    String::from_utf16_lossy(&units[start..end])
}

/// `[...string].length` (code points).
pub fn len_chars(s: &str) -> usize {
    s.chars().count()
}

// ── numbers ──────────────────────────────────────────────────────────────

/// `Number(string)` — StringToNumber.
pub fn string_to_number(s: &str) -> f64 {
    let t = trim(s);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| {
                acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    // StrDecimalLiteral: [+-] (digits [. digits] | . digits) [e [+-] digits]
    let bytes = t.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+') | Some(b'-')) {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let fs = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fs;
    }
    if int_digits + frac_digits == 0 {
        return f64::NAN;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if matches!(bytes.get(i), Some(b'+') | Some(b'-')) {
            i += 1;
        }
        let es = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == es {
            return f64::NAN;
        }
    }
    if i != bytes.len() {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number#toString()` (radix 10) — Number::toString from ECMA-262.
pub fn num_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if n == 0.0 {
        return "0".into();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    // Rust's `{:e}` prints the shortest round-tripping digits, like V8.
    let sci = format!("{:e}", n.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let e: i32 = exp.parse().unwrap_or(0);
    let k = digits.len() as i32;
    let nexp = e + 1;
    let body = if k <= nexp && nexp <= 21 {
        format!("{digits}{}", "0".repeat((nexp - k) as usize))
    } else if 0 < nexp && nexp <= 21 {
        format!("{}.{}", &digits[..nexp as usize], &digits[nexp as usize..])
    } else if -6 < nexp && nexp <= 0 {
        format!("0.{}{digits}", "0".repeat((-nexp) as usize))
    } else {
        let exp_sign = if nexp - 1 < 0 { "-" } else { "+" };
        let mant = if k == 1 {
            digits.clone()
        } else {
            format!("{}.{}", &digits[..1], &digits[1..])
        };
        format!("{mant}e{exp_sign}{}", (nexp - 1).abs())
    };
    format!("{sign}{body}")
}

/// `Math.round(x)` — rounds half towards +∞.
pub fn round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// `Math.max(a, b)` (NaN-propagating).
pub fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// `Math.min(a, b)` (NaN-propagating).
pub fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

/// `x || fallback` for numbers (0 and NaN are falsy).
pub fn or_num(x: f64, fallback: f64) -> f64 {
    if x == 0.0 || x.is_nan() { fallback } else { x }
}

/// `Number.isSafeInteger(value)` (no coercion).
pub fn is_safe_integer(v: &Val) -> bool {
    matches!(v, Val::Num(n) if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
}

/// `Number#toFixed(digits)` for |x| < 1e21. JS picks the larger candidate on
/// an exact tie (0.125 → "0.13"); Rust's formatter rounds ties to even, so
/// exact ties are detected and handled here.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.abs() >= 1e21 || x.is_infinite() {
        return num_to_string(x);
    }
    if x < 0.0 {
        let s = to_fixed(-x, digits);
        // JS keeps "-0.00" for small negatives: (-0.001).toFixed(2) === "-0.00"
        return format!("-{s}");
    }
    // An exact decimal tie must be exactly representable, so its full expansion
    // is short; 60 places is far beyond any f64 tie at these precisions.
    let wide = format!("{:.60}", x);
    let (int_part, frac_part) = wide.split_once('.').unwrap_or((&wide, ""));
    let tail = &frac_part[digits.min(frac_part.len())..];
    let is_tie = tail.starts_with('5') && tail[1..].chars().all(|c| c == '0');
    if !is_tie {
        return format!("{:.*}", digits, x);
    }
    // Round the truncated decimal string up by one ulp in the last place.
    let mut kept: Vec<u8> =
        format!("{int_part}{}", &frac_part[..digits.min(frac_part.len())]).into_bytes();
    let mut i = kept.len();
    loop {
        if i == 0 {
            kept.insert(0, b'1');
            break;
        }
        i -= 1;
        if kept[i] == b'9' {
            kept[i] = b'0';
        } else {
            kept[i] += 1;
            break;
        }
    }
    let s = String::from_utf8(kept).unwrap_or_default();
    if digits == 0 {
        s
    } else {
        let split = s.len() - digits;
        format!("{}.{}", &s[..split], &s[split..])
    }
}

/// `value.toString(36)` for `0 <= value < 1` as produced by `Math.random()`.
/// Port of V8's `DoubleToRadixCString` (src/numbers/conversions.cc).
pub fn to_radix36(value: f64) -> String {
    const RADIX: f64 = 36.0;
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value.is_nan() {
        return "NaN".into();
    }
    if value == 0.0 {
        return "0".into();
    }
    let negative = value < 0.0;
    let value = value.abs();
    let mut integer = value.floor();
    let mut fraction = value - integer;
    // delta = 0.5 * (Double(value).NextDouble() - value), at least the smallest denormal
    let next = f64::from_bits(value.to_bits() + 1);
    let mut delta = (0.5 * (next - value)).max(f64::from_bits(1));
    let mut frac_digits: Vec<u8> = Vec::new();
    if fraction >= delta {
        loop {
            fraction *= RADIX;
            delta *= RADIX;
            let digit = fraction.floor() as usize;
            frac_digits.push(CHARS[digit]);
            fraction -= digit as f64;
            if (fraction > 0.5 || (fraction == 0.5 && (digit & 1) == 1)) && fraction + delta > 1.0 {
                {
                    // round up and propagate the carry
                    loop {
                        let Some(last) = frac_digits.pop() else {
                            integer += 1.0;
                            break;
                        };
                        let d = CHARS.iter().position(|c| *c == last).unwrap_or(0) + 1;
                        if d < 36 {
                            frac_digits.push(CHARS[d]);
                            break;
                        }
                    }
                    break;
                }
            }
            if fraction < delta {
                break;
            }
        }
    }
    let mut int_digits: Vec<u8> = Vec::new();
    // value < 2^53 here; plain repeated division is exact enough for our inputs.
    loop {
        let rem = (integer % RADIX) as usize;
        int_digits.push(CHARS[rem]);
        integer = (integer - rem as f64) / RADIX;
        if integer < 1.0 {
            break;
        }
    }
    int_digits.reverse();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(&int_digits).unwrap_or("0"));
    if !frac_digits.is_empty() {
        out.push('.');
        out.push_str(std::str::from_utf8(&frac_digits).unwrap_or(""));
    }
    out
}

// ── regex dialect ────────────────────────────────────────────────────────

const WS_CLASS: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
const WORD: &str = "A-Za-z0-9_";

/// Translate a JavaScript regex source into the `fancy_regex` dialect so the
/// pattern text can stay verbatim from surfcore: `\s`/`\S`/`\d`/`\w`/`\b` get
/// their ASCII/ECMAScript meaning, `.` excludes all JS line terminators,
/// `\uXXXX` becomes `\x{XXXX}`, and characters that are set operators inside
/// Rust classes (`[`, `&`, `~`, `-` runs) are escaped.
pub fn translate_regex(src: &str, flags: &str) -> String {
    let mut out = String::new();
    if flags.contains('i') {
        out.push_str("(?i)");
    }
    if flags.contains('m') {
        out.push_str("(?m)");
    }
    let chars: Vec<char> = src.chars().collect();
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            i += 2;
            match n {
                's' if in_class => out.push_str(WS_CLASS),
                's' => out.push_str(&format!("[{WS_CLASS}]")),
                'S' => out.push_str(&format!("[^{WS_CLASS}]")),
                'd' if in_class => out.push_str("0-9"),
                'd' => out.push_str("[0-9]"),
                'D' => out.push_str("[^0-9]"),
                'w' if in_class => out.push_str(WORD),
                'w' => out.push_str(&format!("[{WORD}]")),
                'W' => out.push_str(&format!("[^{WORD}]")),
                'b' if !in_class => out.push_str(&format!(
                    "(?:(?<=[{WORD}])(?![{WORD}])|(?<![{WORD}])(?=[{WORD}]))"
                )),
                'B' if !in_class => out.push_str(&format!(
                    "(?:(?<=[{WORD}])(?=[{WORD}])|(?<![{WORD}])(?![{WORD}]))"
                )),
                'u' if chars.get(i) == Some(&'{') => {
                    let close = chars[i..]
                        .iter()
                        .position(|c| *c == '}')
                        .map_or(chars.len(), |p| i + p);
                    let hex: String = chars[i + 1..close].iter().collect();
                    out.push_str(&format!("\\x{{{hex}}}"));
                    i = close + 1;
                }
                'u' if i + 4 <= chars.len() => {
                    let hex: String = chars[i..i + 4].iter().collect();
                    out.push_str(&format!("\\x{{{hex}}}"));
                    i += 4;
                }
                '0' => out.push_str("\\x00"),
                '/' => out.push('/'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        if in_class {
            match c {
                ']' => {
                    in_class = false;
                    out.push(']');
                }
                '[' | '&' | '~' => {
                    out.push('\\');
                    out.push(c);
                }
                _ => out.push(c),
            }
        } else {
            match c {
                '[' => {
                    in_class = true;
                    out.push('[');
                    if chars.get(i + 1) == Some(&'^') {
                        out.push('^');
                        i += 1;
                    }
                    // A leading `]` is literal in neither dialect; JS `[]` never occurs here.
                }
                '.' => out.push_str(r"[^\n\r\x{2028}\x{2029}]"),
                _ => out.push(c),
            }
        }
        i += 1;
    }
    out
}

/// Compile a JavaScript regex literal (`/src/flags`).
///
/// # Panics
/// Panics if the translated pattern does not compile; every pattern is a
/// compile-time constant from surfcore and covered by tests.
pub fn regex(src: &str, flags: &str) -> fancy_regex::Regex {
    let translated = translate_regex(src, flags);
    fancy_regex::Regex::new(&translated)
        .unwrap_or_else(|e| panic!("bad translated regex /{src}/{flags} -> {translated}: {e}"))
}

/// `re.test(s)`.
pub fn test(re: &fancy_regex::Regex, s: &str) -> bool {
    re.is_match(s).unwrap_or(false)
}

/// `s.replace(re /*g*/, replacement)` with a literal replacement string.
pub fn replace_all(re: &fancy_regex::Regex, s: &str, replacement: &str) -> String {
    re.replace_all(s, fancy_regex::NoExpand(replacement))
        .into_owned()
}

/// `s.replace(re /*no g*/, replacement)` — first match only.
pub fn replace_first(re: &fancy_regex::Regex, s: &str, replacement: &str) -> String {
    re.replace(s, fancy_regex::NoExpand(replacement))
        .into_owned()
}

/// `s.replace(re /*g*/, fn)`.
pub fn replace_all_with(
    re: &fancy_regex::Regex,
    s: &str,
    mut f: impl FnMut(&fancy_regex::Captures<'_, str>) -> String,
) -> String {
    let mut out = String::new();
    let mut last = 0;
    for caps in re.captures_iter(s).flatten() {
        let Some(m) = caps.get(0) else { continue };
        out.push_str(&s[last..m.start()]);
        out.push_str(&f(&caps));
        last = m.end();
    }
    out.push_str(&s[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formatting_matches_js() {
        assert_eq!(num_to_string(1.0), "1");
        assert_eq!(num_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(num_to_string(1e21), "1e+21");
        assert_eq!(num_to_string(1.5e-7), "1.5e-7");
        assert_eq!(num_to_string(0.000001), "0.000001");
        assert_eq!(num_to_string(-42.5), "-42.5");
        assert_eq!(
            num_to_string(123456789012345680000.0),
            "123456789012345680000"
        );
    }

    #[test]
    fn to_fixed_rounds_ties_up() {
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(2.675, 2), "2.67");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(0.05, 1), "0.1");
        assert_eq!(to_fixed(99.995, 2), "100.00");
    }

    #[test]
    fn string_to_number_matches_js() {
        assert_eq!(string_to_number(" 12 "), 12.0);
        assert_eq!(string_to_number(""), 0.0);
        assert!(string_to_number("inf").is_nan());
        assert!(string_to_number("1e").is_nan());
        assert_eq!(string_to_number("0x1f"), 31.0);
        assert_eq!(string_to_number(".5"), 0.5);
        assert_eq!(string_to_number("5."), 5.0);
        assert_eq!(string_to_number("-Infinity"), f64::NEG_INFINITY);
    }

    #[test]
    fn math_round_half_up() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(0.49999999999999994), 0.0);
    }

    #[test]
    fn utf16_helpers() {
        assert_eq!(len16("a😀"), 3);
        assert_eq!(slice16("a😀b", 0, 3), "a😀");
        assert_eq!(len_chars("a😀"), 2);
    }

    #[test]
    fn js_word_boundary_is_ascii() {
        let re = regex(r"\bds\b", "i");
        assert!(test(&re, "ds 你好"));
        assert!(test(&re, "问ds"));
        assert!(!test(&re, "ads"));
    }

    #[test]
    fn stringify_keeps_insertion_order() {
        let v = Val::obj()
            .with("b", 1.0)
            .with("a", Val::Undefined)
            .with("c", "x\n");
        assert_eq!(v.to_json_string(), r#"{"b":1,"c":"x\n"}"#);
    }
}

//! The JavaScript semantics the plugin's prompt tools rely on.
//!
//! The plugin builds prompts and normalizes answers with plain JS: `String()`,
//! `Number()`, `Math.round`, `.trim()`, `.slice()` on UTF-16 code units,
//! `/\s+/g`, truthiness, `??`, `JSON.stringify` and `Object.entries` key order.
//! These helpers reproduce exactly those rules over [`serde_json::Value`] so
//! the port produces byte-identical prompts and the same JSON.
//!
//! A JS value is modelled as `Option<&Value>`: `None` is `undefined` (a missing
//! property), `Some(Value::Null)` is `null`.

use serde_json::{Map, Value};
use std::borrow::Cow;

/// `Infinity` as a `.slice(0, max)` bound.
pub(crate) const INF: usize = usize::MAX;

/// `\s` in a JS regular expression (and what `String.prototype.trim` removes):
/// WhiteSpace (incl. U+FEFF and every `Zs` space) plus LineTerminator. Unlike
/// Rust's `char::is_whitespace`, it excludes U+0085 and includes U+FEFF.
pub(crate) fn is_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0B}'
            | '\u{0C}'
            | '\r'
            | ' '
            | '\u{A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// The `\s` class as regex source (literal characters, so both `regex` and
/// `fancy-regex` read it the same way).
pub(crate) const WS_CLASS: &str =
    "[\t\n\u{0B}\u{0C}\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// `s.trim()`.
pub(crate) fn trim(s: &str) -> &str {
    s.trim_matches(is_ws)
}

/// `s.replace(/\s+/g, ' ')`.
pub(crate) fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if is_ws(c) {
            if !in_ws {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

/// `s.replace(/\s+/g, '')`.
pub(crate) fn remove_ws(s: &str) -> String {
    s.chars().filter(|c| !is_ws(*c)).collect()
}

/// `s.length` (UTF-16 code units).
pub(crate) fn len16(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(0, max)` on UTF-16 code units. When `max` falls inside a surrogate
/// pair, JS keeps a lone high surrogate; a Rust string cannot hold one, so the
/// half character becomes U+FFFD (one code unit too, and what a browser shows
/// for a lone surrogate anyway).
pub(crate) fn slice16(s: &str, max: usize) -> Cow<'_, str> {
    if max == INF {
        return Cow::Borrowed(s);
    }
    let mut units = 0;
    for (index, c) in s.char_indices() {
        let width = c.len_utf16();
        if units + width > max {
            if units < max {
                return Cow::Owned(format!("{}\u{FFFD}", &s[..index]));
            }
            return Cow::Borrowed(&s[..index]);
        }
        units += width;
    }
    Cow::Borrowed(s)
}

/// The plugin's `str(value, max)`: a string with whitespace runs collapsed,
/// trimmed and cut to `max` UTF-16 units; `''` for anything that is not a string.
pub(crate) fn str_of(value: Option<&Value>, max: usize) -> String {
    match value {
        Some(Value::String(s)) => slice16(trim(&collapse_ws(s)), max).into_owned(),
        _ => String::new(),
    }
}

/// `value?.[key]` for a property of a plain object (`undefined` otherwise).
pub(crate) fn get<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value.and_then(Value::as_object).and_then(|map| map.get(key))
}

/// `value == null` (undefined or null).
pub(crate) fn is_nullish(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

/// `a ?? b`.
pub(crate) fn coalesce<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if is_nullish(a) {
        b
    } else {
        a
    }
}

/// JS truthiness.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// `value && typeof value === 'object'` (arrays count, like in JS).
pub(crate) fn is_object(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Array(_) | Value::Object(_)))
}

/// `typeof value === 'string'`.
pub(crate) fn as_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// `Array.isArray(value) ? value : []`.
pub(crate) fn array(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

/// `Number(value)`.
pub(crate) fn to_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => string_to_number(s),
        Some(array @ Value::Array(_)) => string_to_number(&to_js_string(Some(array))),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number(string)`: StringNumericLiteral rules (whitespace trimmed, `''` is 0,
/// `0x`/`0o`/`0b` prefixes, `Infinity`, no trailing garbage).
pub(crate) fn string_to_number(s: &str) -> f64 {
    let t = trim(s);
    if t.is_empty() {
        return 0.0;
    }
    let bytes = t.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            let mut total = 0.0_f64;
            for c in t[2..].chars() {
                match c.to_digit(radix) {
                    Some(digit) => total = total * f64::from(radix) + f64::from(digit),
                    None => return f64::NAN,
                }
            }
            return total;
        }
    }
    let (sign, body) = match bytes[0] {
        b'+' => (1.0, &t[1..]),
        b'-' => (-1.0, &t[1..]),
        _ => (1.0, t),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    if !is_decimal_literal(body) {
        return f64::NAN;
    }
    body.parse::<f64>().map(|n| sign * n).unwrap_or(f64::NAN)
}

/// `digits [. digits] [e[+-]digits]` or `. digits [e...]` (StrUnsignedDecimalLiteral).
fn is_decimal_literal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - frac_start;
    }
    if int_digits == 0 && frac_digits == 0 {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == b.len()
}

/// `Number.prototype.toString()` (also what a template literal prints).
pub(crate) fn num_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if n < 0.0 {
        return format!("-{}", num_to_string(-n));
    }
    // Shortest round-trip digits and exponent, then ECMAScript's layout rules.
    let exp_form = format!("{n:e}");
    let (mantissa, exponent) = exp_form.split_once('e').unwrap_or((exp_form.as_str(), "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let k = digits.len() as i64;
    let n_exp = exponent.parse::<i64>().unwrap_or(0) + 1;
    if k <= n_exp && n_exp <= 21 {
        format!("{digits}{}", "0".repeat((n_exp - k) as usize))
    } else if 0 < n_exp && n_exp <= 21 {
        let (head, tail) = digits.split_at(n_exp as usize);
        format!("{head}.{tail}")
    } else if -6 < n_exp && n_exp <= 0 {
        format!("0.{}{digits}", "0".repeat((-n_exp) as usize))
    } else {
        let e = n_exp - 1;
        let sign = if e < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{sign}{}", e.abs())
        } else {
            format!("{first}.{rest}e{sign}{}", e.abs())
        }
    }
}

/// `String(value)`.
pub(crate) fn to_js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => num_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { to_js_string(Some(item)) })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `String(value ?? '')`.
pub(crate) fn to_js_string_or_empty(value: Option<&Value>) -> String {
    if is_nullish(value) {
        String::new()
    } else {
        to_js_string(value)
    }
}

/// `Math.round(n)` (halves round up, toward +Infinity).
pub(crate) fn round(n: f64) -> f64 {
    if !n.is_finite() {
        return n;
    }
    let floor = n.floor();
    if n - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `Math.min(a, b)` (NaN wins).
pub(crate) fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

/// `Math.max(a, b)` (NaN wins).
pub(crate) fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// `n || fallback` for a number.
pub(crate) fn or_number(n: f64, fallback: f64) -> f64 {
    if n == 0.0 || n.is_nan() {
        fallback
    } else {
        n
    }
}

/// A JS number as a JSON value: an integer when it is one (so it prints like JS).
pub(crate) fn number_value(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// `arr.slice(0, n)` with a JS number bound (`ToIntegerOrInfinity`, negative from the end).
pub(crate) fn slice_count(len: usize, n: f64) -> usize {
    if n.is_nan() {
        return 0;
    }
    let n = n.trunc();
    if n >= len as f64 {
        len
    } else if n >= 0.0 {
        n as usize
    } else {
        let from_end = len as f64 + n;
        if from_end <= 0.0 {
            0
        } else {
            from_end as usize
        }
    }
}

/// Is `key` an array index (`Object.entries` lists those first, ascending)?
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    key.parse::<u64>().ok().filter(|n| *n < u64::from(u32::MAX)).map(|n| n as u32)
}

/// `Object.entries(map)` in JS property order: integer keys ascending, then the
/// other keys in insertion order.
pub(crate) fn entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut indexed: Vec<(u32, &String, &Value)> =
        map.iter().filter_map(|(k, v)| array_index(k).map(|i| (i, k, v))).collect();
    indexed.sort_by_key(|(i, _, _)| *i);
    let mut out: Vec<(&String, &Value)> = indexed.into_iter().map(|(_, k, v)| (k, v)).collect();
    out.extend(map.iter().filter(|(k, _)| array_index(k).is_none()));
    out
}

/// `JSON.stringify(value)`: JS key order, JS number formatting, JS string escaping.
pub(crate) fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() => out.push_str(&num_to_string(f)),
            _ => out.push_str("null"),
        },
        Value::String(s) => quote(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in entries(map).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                quote(key, out);
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn quote(s: &str, out: &mut String) {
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

/// `JSON.parse(text)`, or `None` where it would throw.
///
/// `JSON.parse` accepts `\uD83D` escapes that do not form a surrogate pair and
/// keeps the lone surrogate; serde_json rejects them. Such escapes are replaced
/// by `\uFFFD` first (see [`slice16`] for why U+FFFD).
pub(crate) fn json_parse(text: &str) -> Option<Value> {
    serde_json::from_str(&repair_lone_surrogates(text)).ok()
}

/// Replace `\uXXXX` escapes of unpaired surrogates with `\uFFFD`.
fn repair_lone_surrogates(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let escape_at = |i: usize| -> Option<u32> {
        let hex = bytes.get(i..i + 6)?;
        if hex[0] != b'\\' || hex[1] != b'u' {
            return None;
        }
        std::str::from_utf8(&hex[2..]).ok().and_then(|h| u32::from_str_radix(h, 16).ok())
    };
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let Some(code) = escape_at(i) else {
            // Any other escape: skip it whole, so `\\u...` stays an escaped backslash.
            i += 2;
            continue;
        };
        let paired = (0xD800..0xDC00).contains(&code) && escape_at(i + 6).is_some_and(|low| (0xDC00..0xE000).contains(&low));
        if paired {
            i += 12;
        } else if (0xD800..0xE000).contains(&code) {
            let buffer = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buffer.push_str(&text[copied..i]);
            buffer.push_str("\\uFFFD");
            i += 6;
            copied = i;
        } else {
            i += 6;
        }
    }
    match out {
        Some(mut buffer) => {
            buffer.push_str(&text[copied..]);
            Cow::Owned(buffer)
        }
        None => Cow::Borrowed(text),
    }
}

/// One `char` per UTF-16 code unit: every astral character becomes two
/// private-use characters, so a regex counts and looks around code units the
/// way a JS regex without the `u` flag does (`[^()]{1,30}` is 30 units, not 30
/// characters). Undo with [`from_units`].
pub(crate) fn to_units(s: &str) -> Cow<'_, str> {
    if s.chars().all(|c| c.len_utf16() == 1) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        let mut pair = [0u16; 2];
        for unit in c.encode_utf16(&mut pair) {
            match *unit {
                // Surrogate code units land in Supplementary Private Use Area-A
                // (U+F0000..U+F07FF). Real characters there are astral too, so
                // they are encoded as well and never collide.
                unit @ 0xD800..=0xDFFF => out.push(char::from_u32(UNIT_BASE + u32::from(unit) - 0xD800).unwrap_or('\u{FFFD}')),
                unit => out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')),
            }
        }
    }
    Cow::Owned(out)
}

const UNIT_BASE: u32 = 0xF0000;

/// Undo [`to_units`]. An unpaired unit (a cut through a pair) becomes U+FFFD.
pub(crate) fn from_units(s: &str) -> Cow<'_, str> {
    let is_unit = |c: char| (UNIT_BASE..UNIT_BASE + 0x800).contains(&u32::from(c));
    if !s.chars().any(is_unit) {
        return Cow::Borrowed(s);
    }
    let units = s.chars().map(|c| if is_unit(c) { (u32::from(c) - UNIT_BASE + 0xD800) as u16 } else { c as u32 as u16 });
    // Every non-unit char here is in the BMP (to_units made it so), so `as u16` is exact.
    Cow::Owned(char::decode_utf16(units).map(|r| r.unwrap_or('\u{FFFD}')).collect())
}

/// Strip Markdown code fences the way the plugin's
/// `.replace(/^```[a-z]*\n?|```$/gi, '')` does (`multiline` adds the `m` flag,
/// so `^`/`$` also match at line breaks: `\n`, `\r`, U+2028, U+2029).
/// `[a-z]` with the `i` flag matches ASCII letters only, as in JS.
pub(crate) fn strip_fences(text: &str, multiline: bool) -> String {
    let is_terminator = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let at_start = |i: usize| i == 0 || (multiline && text[..i].chars().next_back().is_some_and(is_terminator));
    let at_end = |i: usize| i == text.len() || (multiline && text[i..].chars().next().is_some_and(is_terminator));
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i..].starts_with("```") {
            if at_start(i) {
                let mut j = i + 3;
                while j < text.len() && text.as_bytes()[j].is_ascii_alphabetic() {
                    j += 1;
                }
                if j < text.len() && text.as_bytes()[j] == b'\n' {
                    j += 1;
                }
                i = j;
                continue;
            }
            if at_end(i + 3) {
                i += 3;
                continue;
            }
        }
        let Some(c) = text[i..].chars().next() else { break };
        out.push(c);
        i += c.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_print_like_js() {
        for (n, s) in [
            (1.0, "1"),
            (-0.0, "0"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (1e-6, "0.000001"),
            (123456789012345680000.0, "123456789012345680000"),
            (2.5, "2.5"),
            (-1.5e-10, "-1.5e-10"),
            (1.2345e25, "1.2345e+25"),
        ] {
            assert_eq!(num_to_string(n), s, "{n}");
        }
    }

    #[test]
    fn strings_convert_like_number() {
        assert_eq!(string_to_number(" 12 "), 12.0);
        assert_eq!(string_to_number(""), 0.0);
        assert_eq!(string_to_number("0x1f"), 31.0);
        assert!(string_to_number("12px").is_nan());
        assert!(string_to_number("inf").is_nan());
        assert_eq!(string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(string_to_number(".5e1"), 5.0);
        assert!(string_to_number(".").is_nan());
    }

    #[test]
    fn round_matches_math_round() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(0.49999999999999994), 0.0);
    }

    #[test]
    fn stringify_matches_json_stringify() {
        let value = json!({"b": 1.5, "2": "x", "1": [true, null, "q\"\\\n\u{1}"], "a": 1e21});
        assert_eq!(stringify(&value), r#"{"1":[true,null,"q\"\\\n\u0001"],"2":"x","b":1.5,"a":1e+21}"#);
    }

    #[test]
    fn slices_utf16() {
        assert_eq!(slice16("a😀b", 2), "a\u{FFFD}");
        assert_eq!(slice16("a😀b", 1), "a");
        assert_eq!(slice16("a😀b", 3), "a😀");
        assert_eq!(len16("a😀"), 3);
    }

    #[test]
    fn lone_surrogate_escapes_parse_like_json_parse() {
        let value = json_parse(r#"{"a": "x\ud83d y", "b": "\ud83d\ude00", "c": "\udc00\ud800", "d": "\\ud83d"}"#).expect("parses");
        assert_eq!(value["a"], "x\u{FFFD} y");
        assert_eq!(value["b"], "😀");
        assert_eq!(value["c"], "\u{FFFD}\u{FFFD}");
        assert_eq!(value["d"], "\\ud83d");
        assert!(json_parse("[1, 2,]").is_none());
    }

    #[test]
    fn code_units_round_trip() {
        for s in ["", "abc", "a😀b🇫🇷\u{F0000}\u{10FFFF}", "漢字"] {
            let units = to_units(s);
            assert_eq!(units.chars().count(), len16(s));
            assert_eq!(from_units(&units), s);
        }
    }

    #[test]
    fn fences() {
        assert_eq!(strip_fences("```json\n{}\n```", false), "{}\n");
        assert_eq!(strip_fences("x\n```js\n{}\n```\ny", true), "x\n{}\ny");
        assert_eq!(strip_fences("a```b", true), "a```b");
    }
}

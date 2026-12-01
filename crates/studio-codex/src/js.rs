//! Small re-implementations of JavaScript built-ins that the plugin's parsers
//! rely on, so the Rust port gives the same answers for the same JSON.
//!
//! Only what `lib/vision.js` and `lib/codex.js` use is here: the `\s` class and
//! `String.prototype.trim`, `String.prototype.slice` (UTF-16 code units),
//! `Number(value)`, `String(value)`, `Math.round` and truthiness.

use serde_json::Value;

/// True for the characters JavaScript's `\s` and `String.prototype.trim`
/// treat as white space (WhiteSpace + LineTerminator in ECMA-262).
///
/// This differs from [`char::is_whitespace`]: U+0085 is not JS white space,
/// and U+FEFF is.
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// `text.trim()`.
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `text.slice(0, max)`, counting UTF-16 code units like JavaScript.
///
/// When the cut falls inside a surrogate pair JavaScript keeps a lone high
/// surrogate, which a Rust `String` cannot hold. It becomes U+FFFD: that is
/// what Node writes to codex's stdin for a lone surrogate, and what
/// `String.prototype.toWellFormed` (and the browser's display) makes of it.
pub fn slice_utf16(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    let mut units = 0usize;
    for (index, c) in text.char_indices() {
        let width = c.len_utf16();
        if units + width > max {
            if units < max {
                // Only half of a surrogate pair fits.
                return std::borrow::Cow::Owned(format!("{}\u{fffd}", &text[..index]));
            }
            return std::borrow::Cow::Borrowed(&text[..index]);
        }
        units += width;
    }
    std::borrow::Cow::Borrowed(text)
}

/// The plugin's `str(value, max)`: strings only, white-space runs collapsed to
/// one space, trimmed, cut to `max` UTF-16 units (`None` = `Infinity`).
pub fn clean(value: Option<&Value>, max: Option<usize>) -> String {
    match value {
        Some(Value::String(text)) => clean_str(text, max),
        _ => String::new(),
    }
}

/// [`clean`] for a string that is known to be a string.
pub fn clean_str(text: &str, max: Option<usize>) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_space {
                collapsed.push(' ');
                in_space = true;
            }
        } else {
            collapsed.push(c);
            in_space = false;
        }
    }
    let trimmed = trim(&collapsed);
    match max {
        Some(max) => slice_utf16(trimmed, max).into_owned(),
        None => trimmed.to_string(),
    }
}

/// `Math.round(x)`: nearest integer, halves toward +∞ (`Math.round(-2.5) === -2`).
pub fn round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let floor = x.floor();
    if x - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `Number(value)` for a JSON value (`None` is `undefined`).
pub fn to_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => string_to_number(text),
        // ToPrimitive of an array is its `join(',')`: two or more items always
        // contain a comma (NaN); one item converts like its own string form.
        Some(Value::Array(items)) => match items.as_slice() {
            [] => 0.0,
            [only] => match only {
                Value::Null => 0.0,
                Value::Bool(_) | Value::Object(_) => f64::NAN,
                Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
                Value::String(text) => string_to_number(text),
                Value::Array(_) => to_number(Some(only)),
            },
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// ECMAScript `StringToNumber`.
pub fn string_to_number(text: &str) -> f64 {
    let text = trim(text);
    if text.is_empty() {
        return 0.0;
    }
    let (sign, unsigned) = match text.as_bytes()[0] {
        b'+' => (1.0, &text[1..]),
        b'-' => (-1.0, &text[1..]),
        _ => (1.0, text),
    };
    if unsigned == "Infinity" {
        return sign * f64::INFINITY;
    }
    // 0x / 0o / 0b literals take no sign.
    if unsigned.len() == text.len() && text.len() > 2 && text.as_bytes()[0] == b'0' {
        let radix = match text.as_bytes()[1] {
            b'x' | b'X' => Some(16),
            b'o' | b'O' => Some(8),
            b'b' | b'B' => Some(2),
            _ => None,
        };
        if let Some(radix) = radix {
            return radix_to_number(&text[2..], radix);
        }
    }
    if is_decimal_literal(unsigned) {
        // The grammar is checked above, so Rust's parser only sees forms it
        // reads the same way (never "inf" or "nan").
        return text.parse::<f64>().unwrap_or(f64::NAN);
    }
    f64::NAN
}

fn radix_to_number(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let mut value = 0f64;
    for c in digits.chars() {
        match c.to_digit(radix) {
            Some(digit) => value = value * f64::from(radix) + f64::from(digit),
            None => return f64::NAN,
        }
    }
    value
}

/// `StrUnsignedDecimalLiteral` without `Infinity`: `1`, `1.`, `1.5`, `.5`, each with an optional exponent.
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - frac_start;
    }
    if int_digits == 0 && frac_digits == 0 {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

/// `String(number)` (ECMAScript `Number::toString`).
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    if x < 0.0 {
        return format!("-{}", number_to_string(-x));
    }
    if x.is_infinite() {
        return "Infinity".into();
    }
    // Rust's `{:e}` gives the shortest round-trip digits, like JS.
    let formatted = format!("{x:e}");
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((formatted.as_str(), "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i64 = exponent.parse().unwrap_or(0);
    let k = digits.len() as i64;
    let n = exponent + 1;
    if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let (head, tail) = digits.split_at(n as usize);
        format!("{head}.{tail}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{sign}{}", e.abs())
        } else {
            format!("{first}.{rest}e{sign}{}", e.abs())
        }
    }
}

/// `String(value)` for a JSON value.
pub fn to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { to_string(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// JavaScript truthiness of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_convert_like_js() {
        let cases: &[(Value, f64)] = &[
            (json!(" 3 "), 3.0),
            (json!(""), 0.0),
            (json!("0x1A"), 26.0),
            (json!("-0x1A"), f64::NAN),
            (json!("1e3"), 1000.0),
            (json!(".5"), 0.5),
            (json!("5."), 5.0),
            (json!("inf"), f64::NAN),
            (json!("-Infinity"), f64::NEG_INFINITY),
            (json!(true), 1.0),
            (json!(null), 0.0),
            (json!([]), 0.0),
            (json!([7]), 7.0),
            (json!(["8"]), 8.0),
            (json!([[9]]), 9.0),
            (json!([1, 2]), f64::NAN),
            (json!({}), f64::NAN),
        ];
        for (value, expected) in cases {
            let got = to_number(Some(value));
            assert!(got == *expected || (got.is_nan() && expected.is_nan()), "{value} -> {got}, want {expected}");
        }
        assert!(to_number(None).is_nan());
    }

    #[test]
    fn numbers_print_like_js() {
        for (x, s) in [
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (1.5e-7, "1.5e-7"),
            (0.000001, "0.000001"),
            (123.0, "123"),
            (0.1, "0.1"),
            (-2.5, "-2.5"),
            (123.456, "123.456"),
        ] {
            assert_eq!(number_to_string(x), s);
        }
    }

    #[test]
    fn rounds_like_math_round() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(0.49999999999999994), 0.0);
    }

    #[test]
    fn slices_by_utf16_units() {
        assert_eq!(slice_utf16("a😀b", 3), "a😀");
        assert_eq!(slice_utf16("a😀b", 1), "a");
        // JS keeps the lone high surrogate; Node and toWellFormed() turn it into U+FFFD.
        assert_eq!(slice_utf16("a😀b", 2), "a\u{fffd}");
        assert_eq!(slice_utf16("😀", 0), "");
        assert_eq!(clean_str(" a \u{a0}\u{feff} b\u{85} ", None), "a b\u{85}");
    }
}

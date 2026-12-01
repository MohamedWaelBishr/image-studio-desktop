//! Small helpers that reproduce JavaScript semantics the plugin relied on
//! (`Number(x) || 1`, truthiness, `decodeURIComponent`, lenient base64, data URLs),
//! so the Rust routes answer exactly like `lib/index.js`.

use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use serde_json::Value;
use studio_core::StudioError;

/// `Number(value)`: numbers as-is, numeric strings parsed, booleans 0/1,
/// `null` 0, everything else `NaN`.
pub fn number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => number_str(s),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        Value::Array(items) => match items.as_slice() {
            [] => 0.0,
            [one] => number(one),
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

/// `Number(text)` for a string: trimmed, empty is 0, otherwise a decimal number.
pub fn number_str(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust accepts "inf"/"nan" spellings JS does not; refuse anything alphabetic
    // except an exponent marker.
    if trimmed.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number(value) || fallback`: `NaN` and `0` give `fallback`.
pub fn number_or(value: Option<&Value>, fallback: f64) -> f64 {
    let n = value.map(number).unwrap_or(f64::NAN);
    if n.is_nan() || n == 0.0 {
        fallback
    } else {
        n
    }
}

/// A JS number as JSON: whole numbers are written without a fraction (`600`, not `600.0`).
pub fn number_value(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        Value::from(n as i64)
    } else if n.is_finite() {
        Value::from(n)
    } else {
        // JSON.stringify writes NaN/Infinity as null.
        Value::Null
    }
}

/// `String(n)` for a number.
pub fn number_string(n: f64) -> String {
    match number_value(n) {
        Value::Null if n.is_nan() => "NaN".into(),
        Value::Null if n > 0.0 => "Infinity".into(),
        Value::Null => "-Infinity".into(),
        other => other.to_string(),
    }
}

/// JavaScript truthiness of a JSON value.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `String(value)` for the values the routes interpolate into text.
pub fn string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Number(n) => number_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::Bool(b) => b.to_string(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `typeof value === 'string' && value.length > 0`.
pub fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `decodeURIComponent`: percent-decodes and fails on malformed or non-UTF-8 sequences.
pub fn decode_uri_component(text: &str) -> Result<String, StudioError> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let valid = bytes.get(index + 1..index + 3).is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit));
            if !valid {
                return Err(StudioError::new("URI malformed"));
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    percent_encoding::percent_decode_str(text).decode_utf8().map(|cow| cow.into_owned()).map_err(|_| StudioError::new("URI malformed"))
}

/// `Buffer.from(text, 'base64')`: Node ignores characters outside the alphabet,
/// accepts the URL-safe alphabet and missing padding, and drops a dangling char.
pub fn decode_base64_lenient(text: &str) -> Vec<u8> {
    let mut clean: String = text
        .chars()
        .take_while(|&c| c != '=')
        .filter_map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => Some(c),
            '-' => Some('+'),
            '_' => Some('/'),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true).with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    LENIENT.decode(clean.as_bytes()).unwrap_or_default()
}

/// `dataUrlToBuffer`: `(mime, bytes)` of a `data:` URL.
pub fn data_url_to_buffer(data_url: &str) -> Result<(String, Vec<u8>), StudioError> {
    let invalid = || StudioError::new("reference image must be a data URL");
    let rest = data_url.strip_prefix("data:").ok_or_else(invalid)?;
    let comma = rest.find(',').ok_or_else(invalid)?;
    let (meta, body) = (&rest[..comma], &rest[comma + 1..]);
    // /^data:([^;,]+)?(;base64)?,(.*)$/s: the meta part is an optional mime then an optional ";base64".
    let (mime, base64) = match meta.strip_suffix(";base64") {
        Some(mime) => (mime, true),
        None => (meta, false),
    };
    if mime.contains(';') {
        return Err(invalid());
    }
    let mime = if mime.is_empty() { "image/png".to_string() } else { mime.to_string() };
    let buffer = if base64 { decode_base64_lenient(body) } else { decode_uri_component(body)?.into_bytes() };
    Ok((mime, buffer))
}

/// `normalizeBaseUrl`: keep a trailing slash, otherwise append `/v1/` unless the
/// path already ends in a version segment.
pub fn normalize_base_url(raw: Option<&Value>) -> Result<String, StudioError> {
    let value = raw.and_then(Value::as_str).map(str::trim).unwrap_or("");
    if value.is_empty() {
        return Err(StudioError::new("baseUrl is required"));
    }
    if value.ends_with('/') {
        return Ok(value.to_string());
    }
    let trimmed = value.trim_end_matches('/');
    let has_version = trimmed
        .rsplit_once("/v")
        .is_some_and(|(_, digits)| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()));
    if has_version {
        Ok(format!("{trimmed}/"))
    } else {
        Ok(format!("{trimmed}/v1/"))
    }
}

/// `endpoint(baseUrl, path)`.
pub fn endpoint(base_url: Option<&Value>, path: &str) -> Result<String, StudioError> {
    let base = normalize_base_url(base_url)?;
    Ok(format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/')))
}

/// `maskKey`: `abc••••wxyz`, `••••` for short keys, `''` when empty.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    // JS measures UTF-16 length; keys are ASCII in practice.
    if key.encode_utf16().count() <= 8 {
        return "••••".into();
    }
    let head: String = chars.iter().take(3).collect();
    let tail: String = chars[chars.len().saturating_sub(4)..].iter().collect();
    format!("{head}••••{tail}")
}

/// `text.slice(0, n)` measured in characters.
pub fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Node's `path.extname` of the last `/`-separated segment.
pub fn extname(path: &str) -> &str {
    let segment = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match segment.rfind('.') {
        Some(0) | None => "",
        Some(dot) => &segment[dot..],
    }
}

/// Constant-time byte comparison (lengths are compared first, like `timingSafeEqual` callers do).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_follow_js() {
        assert_eq!(number(&json!("3")), 3.0);
        assert!(number(&json!("abc")).is_nan());
        assert!(number(&json!("inf")).is_nan());
        assert_eq!(number(&json!(null)), 0.0);
        assert_eq!(number(&json!(true)), 1.0);
        assert_eq!(number_or(Some(&json!("0")), 1.0), 1.0);
        assert_eq!(number_or(None, 7.0), 7.0);
        assert_eq!(number_value(600.0), json!(600));
        assert_eq!(number_value(2.5), json!(2.5));
        assert_eq!(number_string(4.0), "4");
    }

    #[test]
    fn base_urls_normalize_like_the_plugin() {
        assert_eq!(normalize_base_url(Some(&json!("https://api.openai.com/v1"))).unwrap(), "https://api.openai.com/v1/");
        assert_eq!(normalize_base_url(Some(&json!("https://x.test"))).unwrap(), "https://x.test/v1/");
        assert_eq!(normalize_base_url(Some(&json!("https://x.test/api/"))).unwrap(), "https://x.test/api/");
        assert_eq!(normalize_base_url(Some(&json!("https://x.test/v2//"))).unwrap(), "https://x.test/v2//");
        assert!(normalize_base_url(Some(&json!("  "))).is_err());
        assert_eq!(endpoint(Some(&json!("https://x.test/v1")), "/images/edits").unwrap(), "https://x.test/v1/images/edits");
    }

    #[test]
    fn masks_keys() {
        assert_eq!(mask_key(""), "");
        assert_eq!(mask_key("short"), "••••");
        assert_eq!(mask_key("sk-abcdefghijkl"), "sk-••••ijkl");
    }

    #[test]
    fn data_urls_and_base64() {
        let (mime, bytes) = data_url_to_buffer("data:image/jpeg;base64,aGVsbG8").unwrap();
        assert_eq!((mime.as_str(), bytes.as_slice()), ("image/jpeg", b"hello".as_slice()));
        let (mime, bytes) = data_url_to_buffer("data:,a%20b").unwrap();
        assert_eq!((mime.as_str(), bytes.as_slice()), ("image/png", b"a b".as_slice()));
        assert!(data_url_to_buffer("https://x").is_err());
        assert_eq!(decode_base64_lenient("aGVs\nbG8="), b"hello");
    }

    #[test]
    fn misc() {
        assert_eq!(extname("assets/app.js"), ".js");
        assert_eq!(extname("deep/route"), "");
        assert_eq!(extname(".hidden"), "");
        assert!(decode_uri_component("%E0%A4%A").is_err());
        assert_eq!(decode_uri_component("a%2Fb").unwrap(), "a/b");
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(truthy(Some(&json!("x"))) && !truthy(Some(&json!(0))));
    }
}

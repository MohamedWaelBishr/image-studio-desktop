//! One generation or edit round trip against an OpenAI-compatible Images API
//! (port of `callUpstream`, index.js:476-543).

use crate::http_util::reqwest_message;
use crate::js;
use crate::store::DEFAULT_TIMEOUT_SECONDS;
use serde_json::{json, Map, Value};
use std::time::Duration;
use studio_core::util::extension_for;
use studio_core::StudioError;

/// What `/api/generate` asks for.
pub struct UpstreamRequest<'a> {
    pub profile: &'a Value,
    pub prompt: &'a str,
    pub size: &'a str,
    /// Sent when truthy.
    pub quality: Option<String>,
    /// `body.n` as given (clamped 1..10 here).
    pub n: Option<&'a Value>,
    pub background: Option<&'static str>,
    /// Model to use instead of the profile's (a non-empty string wins).
    pub model: &'a Value,
    /// Reference images as data URLs (an edit when non-empty).
    pub references: &'a [String],
    pub format: &'static str,
}

/// One decoded result image.
pub struct UpstreamImage {
    pub buffer: Vec<u8>,
    pub revised_prompt: Option<Value>,
}

pub struct UpstreamResult {
    pub results: Vec<UpstreamImage>,
    pub model: Value,
}

/// Run the request with the profile's timeout (`Upstream request timed out (N s)`).
pub async fn call_upstream(http: &reqwest::Client, request: UpstreamRequest<'_>) -> Result<UpstreamResult, StudioError> {
    let configured = js::number(request.profile.get("timeout").unwrap_or(&Value::Null));
    let seconds = if configured > 0.0 { configured } else { DEFAULT_TIMEOUT_SECONDS };
    let timeout = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::from_secs(600));
    match tokio::time::timeout(timeout, run(http, request)).await {
        Ok(result) => result,
        Err(_) => Err(StudioError::new(format!("Upstream request timed out ({} s)", seconds.round()))),
    }
}

async fn run(http: &reqwest::Client, request: UpstreamRequest<'_>) -> Result<UpstreamResult, StudioError> {
    let profile = request.profile;
    let api_key = profile.get("apiKey").map(js::string).unwrap_or_default();
    let authorization = format!("Bearer {api_key}");
    let chosen_model = match request.model {
        Value::String(model) if !model.is_empty() => Value::String(model.clone()),
        _ => profile.get("model").cloned().unwrap_or(Value::Null),
    };
    let model_text = match &chosen_model {
        Value::Null => "undefined".to_string(),
        other => js::string(other),
    };
    let count = js::number_or(request.n, 1.0).clamp(1.0, 10.0);

    let response = if !request.references.is_empty() {
        let mut form = reqwest::multipart::Form::new()
            .text("model", model_text)
            .text("prompt", request.prompt.to_string())
            .text("n", js::number_string(count));
        if !request.size.is_empty() && request.size != "auto" {
            form = form.text("size", request.size.to_string());
        }
        if let Some(quality) = &request.quality {
            form = form.text("quality", quality.clone());
        }
        if let Some(background) = request.background {
            form = form.text("background", background);
        }
        form = form.text("output_format", request.format);
        for (index, reference) in request.references.iter().take(16).enumerate() {
            let (mime, buffer) = js::data_url_to_buffer(reference)?;
            let file_name = format!("reference-{}.{}", index + 1, extension_for(&mime));
            // A Blob with a type the browser cannot use is sent as untyped bytes,
            // never refused; do the same for a MIME type `mime` cannot parse.
            let part = match reqwest::multipart::Part::bytes(buffer.clone()).file_name(file_name.clone()).mime_str(&mime) {
                Ok(part) => part,
                Err(_) => reqwest::multipart::Part::bytes(buffer).file_name(file_name).mime_str("application/octet-stream").map_err(|error| StudioError::new(reqwest_message(&error)))?,
            };
            form = form.part("image[]", part);
        }
        let url = js::endpoint(profile.get("baseUrl"), "images/edits")?;
        http.post(url).header("authorization", &authorization).multipart(form).send().await
    } else {
        let mut body = Map::new();
        body.insert("model".into(), chosen_model.clone());
        body.insert("prompt".into(), json!(request.prompt));
        body.insert("n".into(), js::number_value(count));
        if !request.size.is_empty() && request.size != "auto" {
            body.insert("size".into(), json!(request.size));
        }
        if let Some(quality) = &request.quality {
            body.insert("quality".into(), json!(quality));
        }
        if let Some(background) = request.background {
            body.insert("background".into(), json!(background));
        }
        body.insert("output_format".into(), json!(request.format));
        let url = js::endpoint(profile.get("baseUrl"), "images/generations")?;
        http.post(url)
            .header("authorization", &authorization)
            .header("content-type", "application/json")
            .body(Value::Object(body).to_string())
            .send()
            .await
    }
    .map_err(|error| StudioError::new(reqwest_message(&error)))?;

    let status = response.status();
    let text = response.text().await.map_err(|error| StudioError::new(reqwest_message(&error)))?;
    let payload: Value = if text.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&text)
            .map_err(|_| StudioError::new(format!("upstream returned non-JSON ({}): {}", status.as_u16(), js::clip(&text, 300))))?
    };
    if !status.is_success() {
        return Err(upstream_error(&payload, status.as_u16()));
    }
    let items = match (payload.get("data"), payload.get("images")) {
        (Some(Value::Array(items)), _) => items.clone(),
        (_, Some(Value::Array(items))) => items.clone(),
        _ => Vec::new(),
    };
    if items.is_empty() {
        return Err(StudioError::new("upstream returned no images"));
    }
    let mut results = Vec::new();
    for item in &items {
        let revised_prompt = item.get("revised_prompt").cloned();
        if let Some(b64) = js::non_empty_str(item.get("b64_json")) {
            results.push(UpstreamImage { buffer: js::decode_base64_lenient(b64), revised_prompt });
            continue;
        }
        let url = match (item.get("url"), item) {
            (Some(Value::String(url)), _) => url.clone(),
            (_, Value::String(url)) => url.clone(),
            _ => continue,
        };
        // Not a plain GET: the API chose this address, so it must not reach
        // this computer's network unless it is the API's own address.
        let trusted = js::endpoint(profile.get("baseUrl"), "").ok().and_then(|base| reqwest::Url::parse(&base).ok());
        let buffer = crate::outbound::download_result(&url, trusted.as_ref()).await?;
        results.push(UpstreamImage { buffer, revised_prompt });
    }
    if results.is_empty() {
        return Err(StudioError::new("upstream returned no usable image payload"));
    }
    Ok(UpstreamResult { results, model: chosen_model })
}

/// `upstreamError(payload, status)`: the most specific message the provider gave.
pub fn upstream_error(payload: &Value, status: u16) -> StudioError {
    let detail = payload.get("error");
    let message = js::non_empty_str(detail)
        .or_else(|| js::non_empty_str(detail.and_then(|d| d.get("message"))))
        .or_else(|| js::non_empty_str(payload.get("message")))
        .or_else(|| js::non_empty_str(payload.get("error_msg")))
        .map(str::to_string)
        .unwrap_or_else(|| format!("upstream responded {status}"));
    StudioError::new(message)
}

/// `normalizeSize(raw)`: presets as-is, `WxH` rounded to multiples of 16 within 256..4096.
pub fn normalize_size(raw: Option<&Value>) -> String {
    const PRESETS: [&str; 11] = ["auto", "1024x1024", "1536x1024", "1024x1536", "2048x2048", "2048x1152", "1152x2048", "3840x2160", "2160x3840", "1792x1024", "1024x1792"];
    let Some(raw) = js::non_empty_str(raw) else { return "auto".into() };
    let value = raw.trim().to_lowercase();
    if PRESETS.contains(&value.as_str()) {
        return value;
    }
    // JavaScript's `\d` is ASCII only and its `\s` also covers U+FEFF; Rust's
    // `\d` would accept any Unicode digit.
    static PATTERN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^([0-9]{2,5})[\s\x{FEFF}]*[x×*][\s\x{FEFF}]*([0-9]{2,5})$").expect("valid regex"));
    let Some(captures) = PATTERN.captures(&value) else { return "auto".into() };
    let round = |text: &str| -> i64 {
        let n: f64 = text.parse().unwrap_or(0.0);
        // Math.round rounds halves up.
        let rounded = ((n / 16.0) + 0.5).floor() * 16.0;
        rounded.clamp(256.0, 4096.0) as i64
    };
    format!("{}x{}", round(&captures[1]), round(&captures[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_normalize() {
        assert_eq!(normalize_size(Some(&json!("1024x1024"))), "1024x1024");
        assert_eq!(normalize_size(Some(&json!(" 1000 × 700 "))), "1008x704");
        assert_eq!(normalize_size(Some(&json!("1x5"))), "auto");
        assert_eq!(normalize_size(Some(&json!("100x9000"))), "256x4096");
        assert_eq!(normalize_size(None), "auto");
        // JavaScript's `\d` is ASCII only: Arabic-Indic digits are not a size.
        assert_eq!(normalize_size(Some(&json!("١٠٢٤x١٠٢٤"))), "auto");
    }

    #[test]
    fn upstream_errors_pick_the_message() {
        assert_eq!(upstream_error(&json!({ "error": { "message": "boom" } }), 500).message, "boom");
        assert_eq!(upstream_error(&json!({ "error": "bad" }), 500).message, "bad");
        assert_eq!(upstream_error(&json!({}), 418).message, "upstream responded 418");
    }
}

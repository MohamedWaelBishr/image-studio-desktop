//! OpenAI Images API look-alike backed by `codex exec` (port of index.js:762-843).
//!
//! It spends the user's ChatGPT plan and starts a local agent process, so every
//! call needs the per-install bearer token (a multipart POST is a CORS "simple"
//! request any web page could otherwise fire at this port).

use crate::http_util::{content_type, json, read_raw, request_token, MAX_BODY_BYTES};
use crate::js;
use crate::state::AppState;
use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request};
use axum::response::Response;
use bytes::Bytes;
use serde_json::{json, Value};
use std::time::Instant;
use studio_codex::ImageJob;
use studio_core::util::unix_seconds;
use studio_core::{routes, StudioError};

fn fail(status: u16, message: impl Into<String>) -> Response {
    json(status, json!({ "error": { "message": message.into(), "type": "codex_bridge_error" } }))
}

/// The bearer token from `authorization` (`Bearer ` prefix optional, any case).
pub fn bearer(headers: &HeaderMap) -> String {
    let raw = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    let without = match raw.get(..6) {
        Some(prefix) if prefix.eq_ignore_ascii_case("bearer") && raw[6..].starts_with(char::is_whitespace) => &raw[6..],
        _ => raw,
    };
    without.trim().to_string()
}

/// Constant-time check of the per-install token.
pub async fn token_ok(state: &AppState, headers: &HeaderMap) -> Result<bool, StudioError> {
    let token = state.settings.codex_token().await?;
    Ok(js::constant_time_eq(bearer(headers).as_bytes(), token.as_bytes()))
}

/// What a generation/edit request asked for.
#[derive(Default)]
struct Parsed {
    prompt: String,
    n: f64,
    model: Option<String>,
    images: Vec<Vec<u8>>,
    mask: Option<Vec<u8>>,
    markup: Option<Vec<u8>>,
}

pub async fn handle(state: &AppState, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().get(routes::CODEX.len()..).unwrap_or("").trim_end_matches('/').to_string();
    match token_ok(state, request.headers()).await {
        Ok(true) => {}
        Ok(false) => return fail(401, "Codex bridge: missing or wrong API Key. Use the \"Use Codex CLI\" button in the ⚙ panel to set up the profile."),
        Err(e) => return fail(500, e.message),
    }
    if method == Method::GET && path.ends_with("/models") {
        return json(200, json!({ "object": "list", "data": [{ "id": "codex-image", "object": "model", "owned_by": "codex-cli" }] }));
    }
    let is_generation = path.ends_with("/images/generations");
    let is_edit = path.ends_with("/images/edits");
    if method != Method::POST || (!is_generation && !is_edit) {
        return fail(404, format!("Codex bridge: unsupported endpoint {method} {path}"));
    }

    let content_type = content_type(request.headers());
    let parsed = match parse(request.into_body(), &content_type).await {
        Ok(parsed) => parsed,
        Err(e) => return fail(400, format!("Codex bridge: cannot read request ({})", e.message)),
    };
    if parsed.prompt.trim().is_empty() {
        return fail(400, "Prompt cannot be empty");
    }

    let (cancel, _guard) = request_token(&state.shutdown);
    let options = state.codex_options().await;
    let count = parsed.n.trunc().clamp(1.0, 4.0) as usize;
    let job = ImageJob { prompt: parsed.prompt, images: parsed.images, mask: parsed.mask, markup: parsed.markup, model: parsed.model };
    let started = Instant::now();
    let runs = futures::future::join_all((0..count).map(|_| {
        let (job, cancel, options, limit) = (job.clone(), cancel.clone(), &options, state.codex_limit.clone());
        async move {
            let _permit = limit.acquire_owned().await.map_err(|_| StudioError::cancelled())?;
            if cancel.is_cancelled() {
                return Err(StudioError::new("request cancelled"));
            }
            studio_codex::run_image(options, job, cancel).await
        }
    }))
    .await;

    let mut data = Vec::new();
    let mut first_error = None;
    for run in runs {
        match run {
            Ok(png) => data.push(json!({ "b64_json": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png) })),
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }
    if data.is_empty() {
        let message = first_error.map(|e| e.message).unwrap_or_else(|| "Codex CLI failed".into());
        tracing::warn!("gpt-image-playground: {message}");
        return fail(502, message);
    }
    tracing::info!("gpt-image-playground: codex produced {} image(s) in {} s", data.len(), started.elapsed().as_secs_f64().round());
    json(200, json!({ "created": unix_seconds(), "output_format": "png", "data": data }))
}

/// Read a multipart or JSON body (index.js:786-814).
async fn parse(body: Body, content_type: &str) -> Result<Parsed, StudioError> {
    let raw = read_raw(body, MAX_BODY_BYTES).await?;
    let mut parsed = Parsed::default();
    if content_type.to_ascii_lowercase().contains("multipart/form-data") {
        let boundary = multer::parse_boundary(content_type).map_err(|e| StudioError::new(e.to_string()))?;
        let stream = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(raw) });
        let mut form = multer::Multipart::new(stream, boundary);
        let mut n_field = None;
        while let Some(field) = form.next_field().await.map_err(|e| StudioError::new(e.to_string()))? {
            let name = field.name().unwrap_or("").to_string();
            let is_file = field.file_name().is_some();
            let bytes = field.bytes().await.map_err(|e| StudioError::new(e.to_string()))?;
            if !is_file {
                // FormData.get returns the first value of a name.
                let text = String::from_utf8_lossy(&bytes).into_owned();
                match name.as_str() {
                    "prompt" if parsed.prompt.is_empty() => parsed.prompt = text,
                    "n" if n_field.is_none() => n_field = Some(text),
                    "model" if parsed.model.is_none() => parsed.model = Some(text),
                    _ => {}
                }
                continue;
            }
            match name.as_str() {
                "image" | "image[]" => parsed.images.push(bytes.to_vec()),
                "mask" => parsed.mask = Some(bytes.to_vec()),
                "markup" => parsed.markup = Some(bytes.to_vec()),
                _ => {}
            }
        }
        parsed.n = n_or_one(n_field.as_deref().map(js::number_str).unwrap_or(0.0));
    } else {
        let body: Value = if raw.is_empty() { json!({}) } else { serde_json::from_slice(&raw).map_err(|e| StudioError::new(e.to_string()))? };
        parsed.prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("").to_string();
        parsed.n = n_or_one(body.get("n").map(js::number).unwrap_or(f64::NAN));
        parsed.model = match body.get("model") {
            None | Some(Value::Null) => None,
            Some(model) => Some(js::string(model)),
        };
        // JSON edits (images as data URLs) are accepted too.
        let source = match (body.get("images"), body.get("image")) {
            (Some(images), _) if !images.is_null() => images.clone(),
            (_, Some(image)) if !image.is_null() => image.clone(),
            _ => json!([]),
        };
        let items = match source {
            Value::Array(items) => items,
            other => vec![other],
        };
        for item in items {
            let url = match &item {
                Value::String(url) => Some(url.clone()),
                Value::Object(_) => match (item.get("image_url"), item.get("url")) {
                    (Some(found), _) if !found.is_null() => found.as_str().map(str::to_string),
                    (_, Some(found)) => found.as_str().map(str::to_string),
                    _ => None,
                },
                _ => None,
            };
            if let Some(url) = url.filter(|u| u.starts_with("data:")) {
                parsed.images.push(js::data_url_to_buffer(&url)?.1);
            }
        }
    }
    Ok(parsed)
}

/// `Number(x) || 1`.
fn n_or_one(n: f64) -> f64 {
    if n.is_nan() || n == 0.0 {
        1.0
    } else {
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn bearer_prefix_is_optional() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("bearer  abc "));
        assert_eq!(bearer(&headers), "abc");
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("abc"));
        assert_eq!(bearer(&headers), "abc");
    }

    #[tokio::test]
    async fn parses_multipart() {
        let body = "--XX\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\na cat\r\n--XX\r\nContent-Disposition: form-data; name=\"n\"\r\n\r\n3\r\n--XX\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNG\r\n--XX\r\nContent-Disposition: form-data; name=\"mask\"; filename=\"m.png\"\r\n\r\nM\r\n--XX--\r\n";
        let parsed = parse(Body::from(body), "multipart/form-data; boundary=XX").await.unwrap();
        assert_eq!(parsed.prompt, "a cat");
        assert_eq!(parsed.n, 3.0);
        assert_eq!(parsed.images, vec![b"PNG".to_vec()]);
        assert_eq!(parsed.mask.as_deref(), Some(b"M".as_slice()));
    }

    #[tokio::test]
    async fn parses_json_with_data_urls() {
        let body = r#"{"prompt":"x","n":"2","images":[{"image_url":"data:image/png;base64,aGk="},"https://skip"]}"#;
        let parsed = parse(Body::from(body), "application/json").await.unwrap();
        assert_eq!((parsed.n, parsed.images.len()), (2.0, 1));
        assert!(parse(Body::from("{"), "application/json").await.is_err());
    }
}

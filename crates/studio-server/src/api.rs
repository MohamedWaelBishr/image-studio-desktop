//! `/api/*` (port of index.js:966-1284): profiles, generation, history,
//! images, prompt tools, slide checks, import, the local upscaler and backups.

use crate::http_util::{content_type_is, error, is_json, json, query_param, read_json_object, read_raw, request_token};
use crate::js;
use crate::state::{AppState, InstallFuture};
use crate::store::{now_iso, present_task, public_profile};
use crate::upstream::{call_upstream, normalize_size, UpstreamRequest};
use axum::body::Body;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::FutureExt;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use studio_core::llm::NOT_CONFIGURED;
use studio_core::{routes, StudioError, StudioResult};
use studio_media::upscaler;

/// `POST /api/assist` gives up after this long.
const ASSIST_TIMEOUT: Duration = Duration::from_secs(240);
/// `POST /api/test` gives up after this long.
const TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// `{ error }` from a subsystem error, with `fallback` when it has no status.
fn fail(e: &StudioError, fallback: u16) -> Response {
    let status = match e.status {
        Some(status) if status != 0 => status,
        _ => fallback,
    };
    error(status, e.message.clone())
}

pub async fn handle(state: Arc<AppState>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let raw = request.uri().path().get(routes::API.len()..).unwrap_or("");
    let path = if raw.is_empty() { "/".to_string() } else { raw.to_string() };
    match route(&state, &method, &path, request).await {
        Ok(response) => response,
        Err(e) => error(500, e.message),
    }
}

/// Dispatch one request. `Err` becomes a 500 `{ error }` like the plugin's outer catch.
async fn route(state: &Arc<AppState>, method: &Method, path: &str, request: Request<Body>) -> StudioResult<Response> {
    let query = request.uri().query().map(str::to_string);
    let query = query.as_deref();
    let is = |p: &str, m: Method| path == p && *method == m;

    if is("/profiles", Method::GET) {
        let profiles = state.store.list_profiles().await?;
        return Ok(json(200, json!({ "profiles": profiles.iter().map(public_profile).collect::<Vec<_>>() })));
    }
    if is("/profiles", Method::POST) {
        let body = read_json_object(request.into_body()).await?;
        let saved = state.store.save_profile(&body).await?;
        return Ok(json(200, json!({ "profile": saved })));
    }
    if let (Some(id), &Method::DELETE) = (path.strip_prefix("/profiles/"), method) {
        let id = js::decode_uri_component(id)?;
        let removed = state.store.delete_profile(&id).await?;
        return Ok(json(if removed { 200 } else { 404 }, json!({ "ok": removed })));
    }
    if is("/generate", Method::POST) {
        let body = read_json_object(request.into_body()).await?;
        return generate(state, body).await;
    }
    if is("/inbox", Method::GET) {
        // Images other tools recorded, newest last; the studio imports them into its gallery.
        let since = js::number_or(query_param(query, "since").map(Value::String).as_ref(), 0.0);
        let items: Vec<Value> = state
            .store
            .read_inbox()
            .await?
            .into_iter()
            .filter(|item| item.get("createdAt").map(js::number).is_some_and(|created| created > since))
            .collect();
        return Ok(json(200, json!({ "items": items })));
    }
    if is("/me", Method::GET) {
        // Avatar initial in the studio header; just the login name, nothing else.
        let name = tokio::task::spawn_blocking(whoami::username).await.unwrap_or_default();
        return Ok(json(200, json!({ "name": name })));
    }
    if is("/assist", Method::GET) {
        if !state.settings.get().await.llm.is_configured() {
            return Ok(json(200, json!({ "available": false, "reason": NOT_CONFIGURED })));
        }
        let route = state.llm.route().await;
        let model = route.as_ref().map(|r| r.model.clone()).filter(|m| !m.is_empty());
        return Ok(json(
            200,
            json!({ "available": model.is_some(), "model": model, "provider": route.map(|r| r.provider) }),
        ));
    }
    if is("/assist", Method::POST) {
        // JSON only (CORS preflight): other sites must not spend the user's tokens.
        if !is_json(request.headers()) {
            return Ok(error(415, "assist requests must be application/json"));
        }
        if !state.settings.get().await.llm.is_configured() {
            return Ok(error(503, NOT_CONFIGURED));
        }
        let body = read_json_object(request.into_body()).await?;
        return Ok(assist(state, body).await);
    }
    if (path == "/vision" || path == "/import") && *method == Method::POST {
        // JSON only (CORS preflight): other sites must not spend the user's plan or fetch through us.
        if !is_json(request.headers()) {
            return Ok(error(415, format!("{} requests must be application/json", &path[1..])));
        }
        let body = read_json_object(request.into_body()).await?;
        return Ok(if path == "/import" { import(state, body).await } else { vision(state, body).await });
    }
    if is("/upscaler", Method::GET) {
        return Ok(json(200, upscaler_status(state).await));
    }
    if is("/upscaler/install", Method::POST) {
        // JSON only (CORS preflight): other sites must not make this host download programs.
        if !is_json(request.headers()) {
            return Ok(error(415, "install requests must be application/json"));
        }
        return Ok(install_upscaler(state).await);
    }
    if is("/upscale", Method::POST) {
        // An image body is not a CORS "simple" request, so other sites cannot run the GPU job.
        let headers = request.headers();
        if !["image/png", "image/jpeg", "image/webp"].iter().any(|kind| content_type_is(headers, kind)) {
            return Ok(error(415, "send the image as image/png, image/jpeg or image/webp"));
        }
        let model = query_param(query, "model").unwrap_or_default();
        return Ok(upscale(state, request.into_body(), model).await);
    }
    if is("/backups", Method::GET) {
        let dir = state.backup_dir(&state.settings.get().await);
        let backups = studio_media::backups::list(&dir).await;
        return Ok(json(200, json!({ "dir": dir.to_string_lossy(), "backups": backups })));
    }
    if is("/backups", Method::POST) {
        // A zip body is not a CORS "simple" request, so other sites cannot write files here.
        if !content_type_is(request.headers(), "application/zip") {
            return Ok(error(415, "backups must be posted as application/zip"));
        }
        let name = query_param(query, "name").unwrap_or_default();
        return save_backup(state, &name, request.into_body()).await;
    }
    if let (Some(name), true) = (path.strip_prefix("/backups/"), *method == Method::GET || *method == Method::DELETE) {
        return backup_file(state, method, name).await;
    }
    if is("/history", Method::GET) {
        let limit = js::number_or(query_param(query, "limit").map(Value::String).as_ref(), 100.0);
        let tasks = state.store.list_tasks(limit).await?;
        return Ok(json(200, json!({ "tasks": tasks.iter().map(present_task).collect::<Vec<_>>() })));
    }
    if let (Some(id), &Method::DELETE) = (path.strip_prefix("/history/"), method) {
        let id = js::decode_uri_component(id)?;
        let removed = state.store.delete_task(&id).await?;
        return Ok(json(if removed { 200 } else { 404 }, json!({ "ok": removed })));
    }
    if is("/history", Method::DELETE) {
        state.store.clear_tasks().await?;
        let pruned = state.store.prune_orphan_images().await?;
        return Ok(json(200, json!({ "ok": true, "pruned": pruned })));
    }
    if let (Some(name), true) = (path.strip_prefix("/image/"), *method == Method::GET || *method == Method::HEAD) {
        let Some((buffer, mime)) = state.store.read_image(name).await else {
            return Ok(error(404, "image not found"));
        };
        return Ok(bytes_response(method, buffer, mime, "public, max-age=31536000, immutable"));
    }
    if is("/test", Method::POST) {
        let body = read_json_object(request.into_body()).await?;
        return test_profile(state, body).await;
    }
    Ok(error(404, format!("unknown endpoint: {method} {path}")))
}

/// 200 with `buffer` (no body for HEAD) and an explicit length.
fn bytes_response(method: &Method, buffer: Vec<u8>, mime: &str, cache: &'static str) -> Response {
    let length = buffer.len();
    let body = if *method == Method::HEAD { Body::empty() } else { Body::from(buffer) };
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    response
}

/// A generation task as stored in tasks.json (key order as in the plugin).
struct Task {
    fields: Map<String, Value>,
}

impl Task {
    fn set(&mut self, key: &str, value: Value) {
        self.fields.insert(key.into(), value);
    }

    fn value(&self) -> Value {
        Value::Object(self.fields.clone())
    }
}

/// Records a "running" task as failed when the request is dropped before it settles.
struct PendingTask {
    state: Arc<AppState>,
    task: Option<Value>,
    started: Instant,
}

impl Drop for PendingTask {
    fn drop(&mut self) {
        let Some(mut task) = self.task.take() else { return };
        if let Value::Object(fields) = &mut task {
            fields.insert("status".into(), json!("failed"));
            fields.insert("error".into(), json!("request cancelled"));
            fields.insert("durationMs".into(), json!(self.started.elapsed().as_millis() as u64));
        }
        let state = self.state.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(e) = state.store.add_task(&task).await {
                    tracing::warn!("cannot record cancelled task: {}", e.message);
                }
            });
        }
    }
}

/// `POST /api/generate` (index.js:988-1049).
async fn generate(state: &Arc<AppState>, body: Value) -> StudioResult<Response> {
    let prompt = body.get("prompt").and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    if prompt.is_empty() {
        return Ok(error(400, "Prompt cannot be empty"));
    }
    let Some(profile) = state.store.find_profile(body.get("profileId")).await? else {
        return Ok(error(400, "No API profile available"));
    };
    if !js::truthy(profile.get("apiKey")) {
        return Ok(error(400, "This profile has no API Key yet"));
    }
    let references: Vec<String> = match body.get("references") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let size = normalize_size(body.get("size"));
    let quality = match js::non_empty_str(body.get("quality")) {
        Some(quality) => Some(json!(quality)),
        None => profile.get("quality").cloned(),
    };
    let format = match body.get("format").and_then(Value::as_str) {
        Some("jpeg") => "jpeg",
        Some("webp") => "webp",
        _ => "png",
    };
    let model = match js::non_empty_str(body.get("model")) {
        Some(model) => json!(model),
        None => profile.get("model").cloned().unwrap_or(Value::Null),
    };

    let mut params = Map::new();
    params.insert("size".into(), json!(size));
    if let Some(quality) = quality.clone() {
        params.insert("quality".into(), quality);
    }
    params.insert("n".into(), js::number_value(js::number_or(body.get("n"), 1.0)));
    params.insert(
        "background".into(),
        match body.get("background") {
            None | Some(Value::Null) => json!("opaque"),
            Some(background) => background.clone(),
        },
    );
    params.insert("format".into(), json!(format));
    params.insert("references".into(), json!(references.len()));

    let mut task = Task { fields: Map::new() };
    task.set("id", json!(uuid::Uuid::new_v4().to_string()));
    task.set("createdAt", json!(now_iso()));
    task.set("profileId", profile.get("id").cloned().unwrap_or(Value::Null));
    task.set("profileName", profile.get("name").cloned().unwrap_or(Value::Null));
    task.set("model", model.clone());
    task.set("prompt", json!(prompt));
    task.set("params", Value::Object(params));
    task.set("status", json!("running"));
    task.set("images", json!([]));
    task.set("durationMs", json!(0));

    let started = Instant::now();
    state.store.add_task(&task.value()).await?;
    let mut pending = PendingTask { state: state.clone(), task: Some(task.value()), started };

    let quality_text = quality.as_ref().filter(|q| js::truthy(Some(q))).map(js::string);
    let outcome = call_upstream(
        &state.api_http,
        UpstreamRequest {
            profile: &profile,
            prompt: &prompt,
            size: &size,
            quality: quality_text,
            n: body.get("n"),
            background: (body.get("background").and_then(Value::as_str) == Some("transparent")).then_some("transparent"),
            model: &model,
            references: &references,
            format,
        },
    )
    .await;

    let stored = match outcome {
        Ok(result) => {
            let mut images = Vec::new();
            let mut revised = None;
            let mut store_error = None;
            for item in &result.results {
                match state.store.put_image(&item.buffer).await {
                    Ok(image) => images.push(image.to_json()),
                    Err(e) => {
                        store_error = Some(e);
                        break;
                    }
                }
                if js::truthy(item.revised_prompt.as_ref()) {
                    revised = item.revised_prompt.clone();
                }
            }
            match store_error {
                Some(e) => Err(e),
                None => Ok((images, revised, result.model)),
            }
        }
        Err(e) => Err(e),
    };
    let duration = started.elapsed().as_millis() as u64;
    pending.task = None;
    match stored {
        Ok((images, revised, model)) => {
            if let Some(revised) = revised {
                // `revisedPrompt` sits right after `prompt`, where the plugin's object declared it.
                let mut fields = Map::new();
                for (key, value) in std::mem::take(&mut task.fields) {
                    let after_prompt = key == "prompt";
                    fields.insert(key, value);
                    if after_prompt {
                        fields.insert("revisedPrompt".into(), revised.clone());
                    }
                }
                task.fields = fields;
            }
            task.set("status", json!("succeeded"));
            task.set("images", Value::Array(images));
            task.set("model", model);
            task.set("durationMs", json!(duration));
            state.store.add_task(&task.value()).await?;
            Ok(json(200, json!({ "task": present_task(&task.value()) })))
        }
        Err(e) => {
            task.set("status", json!("failed"));
            task.set("error", json!(e.message));
            task.set("durationMs", json!(duration));
            state.store.add_task(&task.value()).await?;
            Ok(json(502, json!({ "task": present_task(&task.value()), "error": e.message })))
        }
    }
}

/// `POST /api/assist` (index.js:1072-1100).
async fn assist(state: &Arc<AppState>, body: Value) -> Response {
    let (cancel, _guard) = request_token(&state.shutdown);
    let frames = js::number(body.get("frames").unwrap_or(&Value::Null));
    let request = studio_assist::AssistRequest {
        action: match body.get("action") {
            None | Some(Value::Null) => String::new(),
            Some(action) => js::string(action),
        },
        prompt: body.get("prompt").and_then(Value::as_str).unwrap_or("").to_string(),
        error: body.get("error").and_then(Value::as_str).map(str::to_string),
        complaint: body.get("complaint").and_then(Value::as_str).map(str::to_string),
        frames: (frames != 0.0 && !frames.is_nan()).then_some(frames),
        options: body.get("options").filter(|o| o.is_object() || o.is_array()).cloned(),
    };
    let run = studio_assist::run_assist(state.llm.as_ref(), request, cancel.clone());
    match tokio::time::timeout(ASSIST_TIMEOUT, run).await {
        Ok(Ok(result)) => json(200, result),
        Ok(Err(e)) => fail(&e, 502),
        Err(_) => {
            cancel.cancel();
            error(502, "The text model took too long (4 min)")
        }
    }
}

/// `POST /api/import`: a web page (30 s limit) or a PDF.
async fn import(state: &Arc<AppState>, body: Value) -> Response {
    let (cancel, _guard) = request_token(&state.shutdown);
    // `import_url` applies the plugin's 30 s limit itself.
    let result = match body.get("pdf").and_then(Value::as_str) {
        Some(pdf) => studio_media::importer::import_pdf(pdf, cancel).await,
        None => studio_media::importer::import_url(body.get("url").and_then(Value::as_str).unwrap_or(""), cancel).await,
    };
    match result {
        Ok(value) => json(200, value),
        Err(e) => fail(&e, 502),
    }
}

/// `POST /api/vision`: slide, ad and worksheet checks on Codex CLI (index.js:1116-1133).
async fn vision(state: &Arc<AppState>, body: Value) -> Response {
    use studio_codex::vision::{parse_vision, vision_request, VISION_BATCH};
    let kind = body.get("kind").and_then(Value::as_str).filter(|k| ["style", "look", "verify"].contains(k)).unwrap_or("text");
    let single = kind == "look" || kind == "verify";
    let take = if kind == "style" { VISION_BATCH + 1 } else if single { 1 } else { VISION_BATCH };
    let slides: Vec<Value> = match body.get("slides") {
        Some(Value::Array(items)) => items.iter().take(take).cloned().collect(),
        _ => Vec::new(),
    };
    if slides.len() < if kind == "style" { 2 } else { 1 } {
        return error(400, if kind == "style" { "Send the reference slide and at least one other slide" } else { "Send at least one image" });
    }
    let images: Vec<Vec<u8>> = slides
        .iter()
        .map(|slide| {
            let image = match slide.get("image") {
                None | Some(Value::Null) => String::new(),
                Some(image) => js::string(image),
            };
            js::decode_base64_lenient(strip_data_prefix(&image))
        })
        .collect();
    if images.iter().any(|image| image.len() < 8) {
        return error(400, "Every slide needs its image");
    }
    let style = body.get("style").and_then(Value::as_str).unwrap_or("");
    let media = body.get("media").and_then(Value::as_str).filter(|m| ["ad", "worksheet"].contains(m)).unwrap_or("slide");
    let (prompt, schema) = vision_request(kind, &slides, style, media);
    let (cancel, _guard) = request_token(&state.shutdown);
    let options = state.codex_options().await;
    let started = Instant::now();
    let answer = {
        let Ok(_permit) = state.codex_limit.clone().acquire_owned().await else {
            return error(503, "the server is shutting down");
        };
        studio_codex::run_json(&options, prompt, images, schema, cancel).await
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(e) => return fail(&e, 502),
    };
    tracing::info!("gpt-image-playground: codex {kind} check of {} slide(s) in {} s", slides.len(), started.elapsed().as_secs_f64().round());
    match kind {
        "verify" => json(200, json!({ "check": parse_vision(kind, &answer, 1) })),
        "look" => {
            let look = parse_vision(kind, &answer, 1);
            if js::truthy(Some(&look)) {
                json(200, json!({ "look": look }))
            } else {
                error(502, "Codex CLI did not describe a style")
            }
        }
        _ => json(200, json!({ "results": parse_vision(kind, &answer, slides.len()) })),
    }
}

/// `/^data:[^,]*,/` removed.
fn strip_data_prefix(text: &str) -> &str {
    match (text.starts_with("data:"), text.find(',')) {
        (true, Some(comma)) => &text[comma + 1..],
        _ => text,
    }
}

/// `upscalerStatus()` (index.js:745-756).
async fn upscaler_status(state: &Arc<AppState>) -> Value {
    let settings = state.settings.get().await;
    let found = upscaler::resolve(&state.paths, &settings).await;
    let release = upscaler::release();
    let installing = state.upscaler_install.lock().await.is_some();
    json!({
        "available": found.is_some(),
        "source": found.as_ref().map(|f| f.source.clone()),
        "models": found.map(|f| f.models).unwrap_or_default(),
        "installing": installing,
        "installable": release.is_some(),
        "downloadBytes": release.map(|r| r.bytes).unwrap_or(0),
    })
}

/// `POST /api/upscaler/install`: one install at a time; concurrent requests
/// await the same one. The install keeps going if a requester disconnects.
async fn install_upscaler(state: &Arc<AppState>) -> Response {
    let install: InstallFuture = {
        let mut slot = state.upscaler_install.lock().await;
        match slot.as_ref() {
            Some(running) => running.clone(),
            None => {
                let task_state = state.clone();
                let handle = tokio::spawn(async move {
                    let started = Instant::now();
                    // `install` applies the plugin's 15 min limit itself.
                    let result = upscaler::install(&task_state.http, &task_state.paths, task_state.shutdown.child_token()).await;
                    if let Ok(done) = &result {
                        let bin = done.get("bin").map(js::string).unwrap_or_default();
                        tracing::info!("gpt-image-playground: local upscaler installed at {bin} in {} s", started.elapsed().as_secs_f64().round());
                    }
                    *task_state.upscaler_install.lock().await = None;
                    result
                });
                let shared = handle
                    .map(|joined| joined.unwrap_or_else(|e| Err(StudioError::new(format!("upscaler install stopped: {e}")))))
                    .boxed()
                    .shared();
                *slot = Some(shared.clone());
                shared
            }
        }
    };
    match install.await {
        Ok(_) => json(200, upscaler_status(state).await),
        Err(e) => fail(&e, 502),
    }
}

/// `POST /api/upscale?model=…` with the raw image as the body.
async fn upscale(state: &Arc<AppState>, body: Body, model: String) -> Response {
    let settings = state.settings.get().await;
    let Some(found) = upscaler::resolve(&state.paths, &settings).await else {
        return error(409, "The local upscaler is not installed yet");
    };
    let (cancel, _guard) = request_token(&state.shutdown);
    let input = match read_raw(body, upscaler::MAX_UPSCALE_INPUT_BYTES).await {
        Ok(input) => input.to_vec(),
        Err(e) => return fail(&e, 502),
    };
    let started = Instant::now();
    let output = {
        let Ok(_permit) = state.upscale_limit.clone().acquire_owned().await else {
            return error(503, "the server is shutting down");
        };
        upscaler::run(&found, input, &model, cancel).await
    };
    let output = match output {
        Ok(output) => output,
        Err(e) => {
            let fallback = if e.message.contains("too large") { 413 } else { 502 };
            return fail(&e, fallback);
        }
    };
    let size = upscaler::image_size(&output);
    let (width, height) = size.map(|(w, h)| (w.to_string(), h.to_string())).unwrap_or_default();
    tracing::info!(
        "gpt-image-playground: upscaled with {model} to {}x{} in {:.1} s",
        if width.is_empty() { "undefined" } else { &width },
        if height.is_empty() { "undefined" } else { &height },
        started.elapsed().as_secs_f64()
    );
    let mut response = bytes_response(&Method::POST, output, "image/png", "no-store");
    let headers = response.headers_mut();
    for (name, value) in [("x-image-width", width), ("x-image-height", height)] {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    }
    response
}

/// `POST /api/backups?name=…` with the zip streamed to disk.
async fn save_backup(state: &Arc<AppState>, name: &str, body: Body) -> StudioResult<Response> {
    if !studio_media::backups::is_valid_name(name) {
        return Ok(error(400, "invalid backup file name"));
    }
    let settings = state.settings.get().await;
    let dir = state.backup_dir(&settings);
    // Streamed to disk; `backups::save` enforces the 2 GB cap and the zip check.
    let saved = match studio_media::backups::save(&dir, name, body.into_data_stream()).await {
        Ok(saved) => saved,
        Err(e) => return Ok(fail(&e, 500)),
    };
    let pruned = studio_media::backups::prune(&dir, settings.backup_keep()).await?;
    tracing::info!(
        "gpt-image-playground: library backup saved to {} ({} bytes)",
        saved.get("path").map(js::string).unwrap_or_default(),
        saved.get("bytes").map(js::string).unwrap_or_default()
    );
    let mut out = match saved {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("pruned".into(), json!(pruned));
    Ok(json(200, Value::Object(out)))
}

/// `GET|DELETE /api/backups/<name>`.
async fn backup_file(state: &Arc<AppState>, method: &Method, raw_name: &str) -> StudioResult<Response> {
    let name = js::decode_uri_component(raw_name)?;
    if !studio_media::backups::is_valid_name(&name) {
        return Ok(error(404, "backup not found"));
    }
    let file = state.backup_dir(&state.settings.get().await).join(&name);
    if *method == Method::DELETE {
        match tokio::fs::remove_file(&file).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        return Ok(json(200, json!({ "ok": true })));
    }
    let (Ok(info), Ok(handle)) = (tokio::fs::metadata(&file).await, tokio::fs::File::open(&file).await) else {
        return Ok(error(404, "backup not found"));
    };
    if !info.is_file() {
        return Ok(error(404, "backup not found"));
    }
    let stream = tokio_util::io::ReaderStream::new(handle);
    let mut response = (StatusCode::OK, Body::from_stream(stream)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(info.len()));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `POST /api/test`: is the profile's endpoint reachable?
async fn test_profile(state: &Arc<AppState>, body: Value) -> StudioResult<Response> {
    let Some(profile) = state.store.find_profile(body.get("profileId")).await? else {
        return Ok(error(404, "Profile not found"));
    };
    let started = Instant::now();
    let attempt = async {
        let url = js::endpoint(profile.get("baseUrl"), "models")?;
        let key = profile.get("apiKey").map(|k| if k.is_null() { "undefined".to_string() } else { js::string(k) }).unwrap_or_else(|| "undefined".into());
        let response = state
            .http
            .get(url)
            .header("authorization", format!("Bearer {key}"))
            .send()
            .await
            .map_err(|e| StudioError::new(crate::http_util::reqwest_message(&e)))?;
        Ok::<u16, StudioError>(response.status().as_u16())
    };
    let outcome = match tokio::time::timeout(TEST_TIMEOUT, attempt).await {
        Ok(outcome) => outcome,
        Err(_) => Err(StudioError::new("The operation was aborted due to timeout")),
    };
    let latency = started.elapsed().as_millis() as u64;
    Ok(match outcome {
        Ok(status) => {
            let ok = (200..300).contains(&status);
            json(
                200,
                json!({
                    "ok": ok,
                    "status": status,
                    "latencyMs": latency,
                    "detail": if ok { "Endpoint reachable".to_string() } else { format!("Endpoint returned {status}") },
                }),
            )
        }
        Err(e) => json(200, json!({ "ok": false, "latencyMs": latency, "detail": e.message })),
    })
}

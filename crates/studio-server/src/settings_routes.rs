//! `/settings*` (port of index.js:907-964) plus the new text-model settings
//! routes the shell uses (docs/ARCHITECTURE.md, "Settings API").

use crate::http_util::{error, is_json, json, read_json_object, reqwest_message};
use crate::js;
use crate::state::{effective_codex_home, AppState};
use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::path::Path;
use studio_core::llm::NOT_CONFIGURED;
use studio_core::paths::PRODUCT_NAME;
use studio_core::{routes, LlmSettings};

pub async fn handle(state: &AppState, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().get(routes::SETTINGS.len()..).unwrap_or("").trim_end_matches('/').to_string();
    match (path.as_str(), &method) {
        ("/agent", &Method::GET) => agent(state).await,
        ("/codex", &Method::GET) => codex(state).await,
        ("/llm", &Method::GET) => json(200, llm_view(&state.settings.get().await.llm)),
        ("/llm", &Method::POST) => {
            if !is_json(request.headers()) {
                return error(415, "settings must be posted as application/json");
            }
            match read_json_object(request.into_body()).await {
                Ok(body) => save_llm(state, &body).await,
                Err(e) => error(e.status_or(500), e.message),
            }
        }
        ("/llm/test", &Method::POST) => {
            if !is_json(request.headers()) {
                return error(415, "settings must be posted as application/json");
            }
            match read_json_object(request.into_body()).await {
                Ok(body) => test_llm(state, &body).await,
                Err(e) => error(e.status_or(500), e.message),
            }
        }
        ("/llm/balance", &Method::GET) => llm_balance(state).await,
        ("/llm/spending", &Method::GET) => llm_spending(state).await,
        (_, &Method::GET) => json(200, general(state).await),
        (_, &Method::POST) => {
            // JSON only: forces a CORS preflight, so other sites cannot rewrite
            // the proxy target or the codex binary with a "simple" text/plain POST.
            if !is_json(request.headers()) {
                return error(415, "settings must be posted as application/json");
            }
            match read_json_object(request.into_body()).await {
                Ok(body) => save_general(state, &body).await,
                Err(e) => error(e.status_or(500), e.message),
            }
        }
        _ => error(405, "method not allowed"),
    }
}

/// `GET /settings/agent`: how Agent mode reaches the text model and Codex.
async fn agent(state: &AppState) -> Response {
    let token = match state.settings.codex_token().await {
        Ok(token) => token,
        Err(e) => return error(500, e.message),
    };
    let configured = state.settings.get().await.llm.is_configured();
    let model = if configured { state.llm.route().await } else { None };
    json(
        200,
        json!({
            "available": configured,
            "model": model.map(|route| json!({ "provider": route.provider, "model": route.model })),
            "chatRoute": format!("{}/v1", routes::CHAT),
            "codexRoute": format!("{}/v1", routes::CODEX),
            "token": token,
        }),
    )
}

/// `GET /settings/codex`: probe the codex binary.
async fn codex(state: &AppState) -> Response {
    let options = state.codex_options().await;
    let probe = studio_codex::probe(&options).await;
    let token = match state.settings.codex_token().await {
        Ok(token) => token,
        Err(e) => return error(500, e.message),
    };
    let mut body = match probe {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    body.insert("codexHome".into(), json!(options.codex_home.to_string_lossy()));
    body.insert("codexRoute".into(), json!(routes::CODEX));
    body.insert("token".into(), json!(token));
    json(200, Value::Object(body))
}

/// `GET /settings`: the plugin's fields plus the desktop app's.
async fn general(state: &AppState) -> Value {
    let settings = state.settings.get().await;
    json!({
        "proxyTarget": settings.proxy_target,
        "appRoute": routes::APP,
        "proxyRoute": routes::PROXY,
        "codexRoute": routes::CODEX,
        "codexBin": settings.codex_bin,
        "pluginVersion": state.version,
        "codexHome": effective_codex_home(&settings.codex_home).to_string_lossy(),
        "backupDir": state.backup_dir(&settings).to_string_lossy(),
        "backupKeep": settings.backup_keep(),
        "dataDir": state.paths.data_dir.to_string_lossy(),
        "appName": PRODUCT_NAME,
        "version": state.version,
    })
}

/// True for `codex`, `codex.exe` or `codex.cmd` (any case).
fn is_codex_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| matches!(name.to_ascii_lowercase().as_str(), "codex" | "codex.exe" | "codex.cmd"))
        .unwrap_or(false)
}

/// `path.isAbsolute` on either OS's spelling (a Windows app may store `C:\…`).
fn is_absolute(text: &str) -> bool {
    Path::new(text).is_absolute()
}

/// `POST /settings`: one field per request, checked in the plugin's order
/// (`codexBin`, then the desktop fields, then `proxyTarget`).
async fn save_general(state: &AppState, body: &Value) -> Response {
    if let Some(bin) = body.get("codexBin").and_then(Value::as_str) {
        let bin = bin.trim().to_string();
        if !bin.is_empty() && !(is_absolute(&bin) && is_codex_name(Path::new(&bin))) {
            return error(400, "Codex path must be an absolute path to the codex binary");
        }
        return match state.settings.update(|s| s.codex_bin = bin.clone()).await {
            Ok(saved) => json(200, json!({ "codexBin": saved.codex_bin })),
            Err(e) => error(500, e.message),
        };
    }
    if let Some(home) = body.get("codexHome").and_then(Value::as_str) {
        let home = home.trim().to_string();
        if !home.is_empty() && !is_absolute(&home) {
            return error(400, "Codex home must be an absolute folder path");
        }
        return match state.settings.update(|s| s.codex_home = home.clone()).await {
            Ok(saved) => json(200, json!({ "codexHome": effective_codex_home(&saved.codex_home).to_string_lossy() })),
            Err(e) => error(500, e.message),
        };
    }
    if let Some(dir) = body.get("backupDir").and_then(Value::as_str) {
        let dir = dir.trim().to_string();
        if !dir.is_empty() && !is_absolute(&dir) {
            return error(400, "Backup folder must be an absolute path");
        }
        return match state.settings.update(|s| s.backup_dir = dir.clone()).await {
            Ok(saved) => json(200, json!({ "backupDir": state.backup_dir(&saved).to_string_lossy() })),
            Err(e) => error(500, e.message),
        };
    }
    if let Some(keep) = body.get("backupKeep") {
        let n = js::number(keep);
        if !(n.fract() == 0.0 && (1.0..=100.0).contains(&n)) {
            return error(400, "Backups to keep must be a whole number from 1 to 100");
        }
        return match state.settings.update(|s| s.backup_keep = n as u32).await {
            Ok(saved) => json(200, json!({ "backupKeep": saved.backup_keep() })),
            Err(e) => error(500, e.message),
        };
    }
    let current = state.settings.get().await.proxy_target;
    let target = match body.get("proxyTarget") {
        Some(Value::String(target)) => target.trim().to_string(),
        _ => current,
    };
    if !target.is_empty() && !is_http_url(&target) {
        return error(400, "Proxy target must be an http(s) address");
    }
    match state.settings.update(|s| s.proxy_target = target.clone()).await {
        Ok(saved) => json(200, json!({ "proxyTarget": saved.proxy_target })),
        Err(e) => error(500, e.message),
    }
}

/// `new URL(text)` parses and the protocol is http or https.
fn is_http_url(text: &str) -> bool {
    reqwest::Url::parse(text).map(|url| matches!(url.scheme(), "http" | "https")).unwrap_or(false)
}

/// `GET /settings/llm` view: never the key itself.
pub fn llm_view(llm: &LlmSettings) -> Value {
    json!({
        "preset": llm.preset,
        "provider": llm.provider,
        "baseUrl": llm.base_url,
        "model": llm.model,
        "reasoningEfforts": llm.reasoning_efforts,
        "headers": llm.headers,
        "hasKey": !llm.api_key.is_empty(),
        "keyHint": js::mask_key(&llm.api_key),
    })
}

/// Apply the fields present in `body` to `llm`. `apiKey`: a non-empty string
/// replaces the key, `null` clears it, omitted or empty keeps it.
fn apply_llm_fields(llm: &mut LlmSettings, body: &Value) -> Result<(), String> {
    let text = |key: &str| -> Result<Option<String>, String> {
        match body.get(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(String::new())),
            Some(Value::String(value)) => Ok(Some(value.trim().to_string())),
            Some(_) => Err(format!("{key} must be a string")),
        }
    };
    if let Some(preset) = text("preset")? {
        llm.preset = preset;
    }
    if let Some(provider) = text("provider")? {
        llm.provider = provider;
    }
    if let Some(base_url) = text("baseUrl")? {
        if !base_url.is_empty() && !is_http_url(&base_url) {
            return Err("Base URL must be an http(s) address".into());
        }
        llm.base_url = base_url;
    }
    if let Some(model) = text("model")? {
        llm.model = model;
    }
    match body.get("reasoningEfforts") {
        None => {}
        Some(Value::Null) => llm.reasoning_efforts.clear(),
        Some(Value::Array(items)) => {
            llm.reasoning_efforts = items.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        }
        Some(_) => return Err("reasoningEfforts must be a list of strings".into()),
    }
    match body.get("headers") {
        None => {}
        Some(Value::Null) => llm.headers.clear(),
        Some(Value::Object(map)) => {
            let mut headers = Map::new();
            for (name, value) in map {
                let name = name.trim();
                let Some(value) = value.as_str() else { return Err(format!("header {name} must be a string")) };
                let valid_name = axum::http::HeaderName::from_bytes(name.as_bytes()).is_ok();
                let valid_value = axum::http::HeaderValue::from_str(value).is_ok();
                if !valid_name || !valid_value {
                    return Err(format!("header {name} is not a valid HTTP header"));
                }
                headers.insert(name.to_string(), Value::String(value.to_string()));
            }
            llm.headers = headers;
        }
        Some(_) => return Err("headers must be an object".into()),
    }
    match body.get("apiKey") {
        Some(Value::String(key)) if !key.trim().is_empty() => llm.api_key = key.trim().to_string(),
        Some(Value::Null) => llm.api_key.clear(),
        _ => {}
    }
    Ok(())
}

/// `POST /settings/llm`.
async fn save_llm(state: &AppState, body: &Value) -> Response {
    let mut next = state.settings.get().await.llm;
    if let Err(message) = apply_llm_fields(&mut next, body) {
        return error(400, message);
    }
    match state.settings.update(|s| s.llm = next.clone()).await {
        Ok(saved) => json(200, llm_view(&saved.llm)),
        Err(e) => error(500, e.message),
    }
}

/// Refusal when a test would send the stored key to an address it was not saved for.
const KEY_FOR_NEW_ADDRESS: &str = "Enter the API key to test a different address: the saved key is only sent to the saved base URL";

/// `POST /settings/llm/test`: try the stored settings with `body`'s overrides.
///
/// The stored key goes only to the stored base URL: a test of another
/// address must bring its own key, or any page script could send the
/// (otherwise never shown) key wherever it likes.
async fn test_llm(state: &AppState, body: &Value) -> Response {
    let stored = state.settings.get().await.llm;
    let mut candidate = stored.clone();
    if let Err(message) = apply_llm_fields(&mut candidate, body) {
        return error(400, message);
    }
    let same_address = |a: &str, b: &str| a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/');
    let new_key = matches!(body.get("apiKey"), Some(Value::String(key)) if !key.trim().is_empty());
    // Nothing to call yet: say so before any key rule applies.
    if !candidate.is_configured() {
        return json(200, json!({ "ok": false, "latencyMs": 0, "detail": NOT_CONFIGURED }));
    }
    if !stored.api_key.is_empty() && !new_key && !same_address(&candidate.base_url, &stored.base_url) {
        return error(400, KEY_FOR_NEW_ADDRESS);
    }
    json(200, studio_llm::test_connection(&state.http, &candidate).await)
}

/// Only DeepSeek's own API reports a balance; the stored key goes to this host only.
const DEEPSEEK_HOST: &str = "api.deepseek.com";
const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
const BALANCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Where to ask for the balance of `base_url`'s account, or `None` when that
/// text model reports none. Debug builds only: `STUDIO_TEST_DEEPSEEK_BALANCE_URL`
/// treats every text model as DeepSeek and asks that address (the browser test's
/// fake server).
fn balance_url(base_url: &str) -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("STUDIO_TEST_DEEPSEEK_BALANCE_URL") {
        return Some(url);
    }
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https" && host.eq_ignore_ascii_case(DEEPSEEK_HOST)).then(|| DEEPSEEK_BALANCE_URL.to_string())
}

/// `GET /settings/llm/balance`: the text model account's balance (DeepSeek's
/// `GET /user/balance`), so the studio can show it next to the image provider's.
/// `{ supported: false }` when no text model is set up or it reports no balance.
/// Failures are 502 with `{ error }`; a refused key is not a 401, which the
/// studio would read as a lost session.
async fn llm_balance(state: &AppState) -> Response {
    let llm = state.settings.get().await.llm;
    let Some(url) = llm.is_configured().then(|| balance_url(&llm.base_url)).flatten() else {
        return json(200, json!({ "supported": false }));
    };
    let request = state.http.get(&url).bearer_auth(llm.api_key.trim()).header("accept", "application/json").timeout(BALANCE_TIMEOUT);
    // When the reading was asked for: of two overlapping readings, the later one wins.
    let started = std::time::Instant::now();
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => return error(502, format!("Could not reach DeepSeek: {}", reqwest_message(&e))),
    };
    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        return error(502, "DeepSeek rejected the API key");
    }
    if !(200..300).contains(&status) {
        return error(502, format!("DeepSeek returned {status}"));
    }
    let Some(balance) = response.json::<Value>().await.ok().as_ref().and_then(parse_deepseek_balance) else {
        return error(502, "DeepSeek sent an unexpected reply");
    };
    // Keep a snapshot for the spending history; a failure to write it must not hide the balance.
    let readings: Vec<crate::spending::Reading> = balance["balances"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|b| {
                    Some(crate::spending::Reading {
                        currency: b["currency"].as_str()?.to_string(),
                        total: b["total"].as_f64()?,
                        granted: b["granted"].as_f64().unwrap_or(0.0),
                        topped_up: b["toppedUp"].as_f64().unwrap_or(0.0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if !readings.is_empty() {
        let mut recorder = state.spending.lock().await;
        let account = crate::spending::account_id(&llm.api_key);
        if let Err(e) = crate::spending::record(&mut recorder, &spending_file(state), &account, &readings, started, studio_core::util::unix_millis()).await {
            tracing::warn!("could not record the DeepSeek balance for the spending history: {}", e.message);
        }
    }
    json(200, balance)
}

fn spending_file(state: &AppState) -> std::path::PathBuf {
    state.paths.data_dir.join("spending.json")
}

/// `GET /settings/llm/spending`: the DeepSeek balance snapshots of the last 90
/// days (oldest first, every account), for the studio's spending history.
/// `{ supported: false }` when the text model reports no balance.
async fn llm_spending(state: &AppState) -> Response {
    let llm = state.settings.get().await.llm;
    if !llm.is_configured() || balance_url(&llm.base_url).is_none() {
        return json(200, json!({ "supported": false }));
    }
    let snapshots = {
        let _guard = state.spending.lock().await;
        crate::spending::load(&spending_file(state)).await.map(|mut list| {
            crate::spending::prune(&mut list);
            list
        })
    };
    match snapshots {
        Ok(snapshots) => json(200, json!({ "supported": true, "provider": "DeepSeek", "account": crate::spending::account_id(&llm.api_key), "snapshots": snapshots })),
        Err(e) => error(500, e.message),
    }
}

/// DeepSeek's `{ is_available, balance_infos: [{ currency, total_balance,
/// granted_balance, topped_up_balance }] }` (amounts are decimal strings).
fn parse_deepseek_balance(body: &Value) -> Option<Value> {
    let infos = body.get("balance_infos")?.as_array()?;
    let amount = |value: Option<&Value>| -> Option<f64> {
        let number = match value? {
            Value::String(text) => text.trim().parse::<f64>().ok()?,
            Value::Number(number) => number.as_f64()?,
            _ => return None,
        };
        number.is_finite().then_some(number)
    };
    let balances: Vec<Value> = infos
        .iter()
        .filter_map(|info| {
            let currency = info.get("currency")?.as_str()?.trim().to_ascii_uppercase();
            if currency.is_empty() {
                return None;
            }
            Some(json!({
                "currency": currency,
                "total": amount(info.get("total_balance"))?,
                "granted": amount(info.get("granted_balance")).unwrap_or(0.0),
                "toppedUp": amount(info.get("topped_up_balance")).unwrap_or(0.0),
            }))
        })
        .collect();
    let available = body.get("is_available").and_then(Value::as_bool).unwrap_or(!balances.is_empty());
    Some(json!({ "supported": true, "provider": "DeepSeek", "available": available, "balances": balances }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use studio_core::Settings;

    #[test]
    fn llm_fields_apply() {
        let mut llm = Settings::default().llm;
        llm.api_key = "sk-keep-this-key".into();
        apply_llm_fields(&mut llm, &json!({ "baseUrl": "https://api.deepseek.com/v1", "model": "m", "apiKey": "" })).unwrap();
        assert_eq!(llm.api_key, "sk-keep-this-key");
        assert_eq!(llm.base_url, "https://api.deepseek.com/v1");
        apply_llm_fields(&mut llm, &json!({ "apiKey": null })).unwrap();
        assert!(llm.api_key.is_empty());
        assert!(apply_llm_fields(&mut llm, &json!({ "baseUrl": "ftp://x" })).is_err());
        assert!(apply_llm_fields(&mut llm, &json!({ "headers": { "X-Title": 5 } })).is_err());
    }

    #[test]
    fn deepseek_balance_parses() {
        let body = json!({ "is_available": true, "balance_infos": [
            { "currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00" },
            { "currency": "USD", "total_balance": "bad" },
        ] });
        assert_eq!(
            parse_deepseek_balance(&body).unwrap(),
            json!({ "supported": true, "provider": "DeepSeek", "available": true, "balances": [{ "currency": "CNY", "total": 110.0, "granted": 10.0, "toppedUp": 100.0 }] })
        );
        assert_eq!(parse_deepseek_balance(&json!({ "is_available": false, "balance_infos": [] })).unwrap()["available"], false);
        assert!(parse_deepseek_balance(&json!({ "error": "x" })).is_none());
    }

    #[test]
    fn balance_only_for_deepseek() {
        if std::env::var_os("STUDIO_TEST_DEEPSEEK_BALANCE_URL").is_some() {
            return;
        }
        assert_eq!(balance_url("https://api.deepseek.com").as_deref(), Some(DEEPSEEK_BALANCE_URL));
        assert_eq!(balance_url("https://API.DeepSeek.com/v1/").as_deref(), Some(DEEPSEEK_BALANCE_URL));
        assert_eq!(balance_url("http://api.deepseek.com"), None);
        assert_eq!(balance_url("https://api.deepseek.com.evil.test/v1"), None);
        assert_eq!(balance_url("https://openrouter.ai/api/v1"), None);
        assert_eq!(balance_url("not a url"), None);
    }

    #[test]
    fn codex_names() {
        assert!(is_codex_name(Path::new("/usr/local/bin/codex")));
        assert!(is_codex_name(Path::new("/x/CODEX.EXE")));
        assert!(!is_codex_name(Path::new("/bin/sh")));
    }
}

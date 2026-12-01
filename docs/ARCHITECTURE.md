# Image Studio desktop: architecture

Image Studio is a standalone desktop app for **macOS (13.3+) and Windows 11**. It does
everything the DeepSeek Harness (DSH) plugin `dsh-gpt-image-playground` does, without
DSH and without Node.js. The backend is Rust. The interface is the plugin's
existing web app.

Plugin source (the behaviour reference): `../dsh-plugins/dsh-gpt-image-playground` (a sibling checkout; paths here are relative to this repository)
(`lib/*.js`, `test-server.mjs`). Frontend fork source: `../dsh-plugins/_upstream/gpt_image_playground`.

## How it fits together

```
┌──────────────────────── Tauri 2 window (WKWebView / WebView2) ───────────────────────┐
│  http://127.0.0.1:41807/            shell page (shell/): plays the DSH host           │
│   └─ <iframe> /plugins/dsh-gpt-image-playground/app/index.html   (app/ = vendor-app)  │
│        fetch('/plugins/dsh-gpt-image-playground/{api,settings,codex,dsh-llm,proxy}')  │
└──────────────────────────────────────────┬────────────────────────────────────────────┘
                                           │ same origin
                     studio-server (axum, 127.0.0.1 only)
        ┌──────────────┬───────────────┬───────────────┬────────────────┐
   studio-llm     studio-assist    studio-codex     studio-media     studio-core
 (text model,    (prompt tools)   (codex exec,     (import, upscaler,  (errors, settings,
  Responses                        vision checks)   backups)           paths, Llm trait)
  bridge)
```

- **The frontend is unchanged.** `app/` is a copy of the plugin's `vendor-app/` build
  (`scripts/sync-frontend.mjs` refreshes it and rewrites a few DSH-only strings). The app
  already calls its backend only through absolute `/plugins/dsh-gpt-image-playground/...`
  paths, so serving it from our own origin makes every call land on the Rust server.
  One rewrite is functional: the upstream app has its own Tauri desktop mode, switched on
  by `window.isTauri`. Tauri defines that flag in the main frame, and on Windows (WebView2)
  in every subframe too, so the studio iframe would send its HTTP calls and commands
  (`skill_info`, `proxy_get`, ...) through Tauri IPC this app does not provide. The sync
  script makes the app's `isTauri()` return false; `scripts/e2e-browser.mjs` emulates the
  Windows globals in every frame and fails if the studio ever calls a Tauri command.
  Updates must reach the web view: the server caches `name-HASH.js` assets for a year, so
  the sync script gives every edited asset (and every asset that refers to one) a new name.
  It also replaces the studio's offline service worker, which served the app cache-first,
  with one that deletes its caches and unregisters itself. The e2e "update" scenarios
  load the plugin's original build, switch the server to `app/` under the same origin
  (`STUDIO_APP_DIR`, debug builds only) and check that the new build runs at once.
- **The shell page replaces DSH's `lib/client.js`.** The app treats `window.parent !== window`
  as "inside a host" and then shows Codex setup, auto-backup and the host settings button,
  which sends `postMessage({type:'dsh-gipg:open-host-settings'})` to the parent. The shell is
  the top page, iframes the app, and answers that message with its settings panel (Text model,
  Codex CLI, API proxy, Backups, About). An optional `section` (`llm`, `codex`, `proxy`,
  `backups`, `about`) picks the tab; the start page's Codex CLI "Connect" sends
  `section:'codex'` (added by a `scripts/sync-frontend.mjs` rewrite).
- **The DSH model is replaced by a user-configured text model** (`Settings.llm`): any
  OpenAI-compatible Chat Completions endpoint (DeepSeek, OpenAI, OpenRouter, custom).
  `studio-llm` implements `studio_core::llm::Llm` over it.
- **The DSH chat tool is dropped.** `/api/inbox` stays and returns the inbox file's items
  (empty unless something writes it), so the app's poller keeps working.

## Crates and ownership

| Crate | Ports | Owns |
|---|---|---|
| `studio-core` | shared types | errors, settings store, paths, `Llm` trait, helpers. **Only the integrator edits it.** |
| `studio-llm` | `lib/agent-llm.js` + the DSH `llm` service | Chat Completions streaming client, Responses API bridge, connection test |
| `studio-assist` | `lib/assist.js`, `deck.js`, `campaign.js`, `worksheet.js` | all 27 prompt actions and their parsers |
| `studio-codex` | `lib/codex.js`, `lib/vision.js` | binary discovery, probe, `codex exec` runs, process-tree kill, vision prompts/parsers |
| `studio-media` | `lib/importer.js`, `lib/upscaler.js`, backup helpers in `lib/index.js` | URL/PDF import, Real-ESRGAN install/run, backup files |
| `studio-server` | `lib/index.js` routes | axum router, security, static files, proxy, settings, Codex bridge, Agent chat bridge, `/api/*`, dev binary |
| `src-tauri` | `lib/client.js` (host side) | window, downloads, single instance, bundling |
| `shell/` | `lib/client.js` (UI side) | host page + settings panel |

Rules for parallel work:

1. Edit only the crate or folder you own. Keep every public signature in the stubs; add
   items freely. If you need something in `studio-core`, put a local helper in your crate
   and mention it in your report.
2. Port behaviour exactly: same JSON shapes, field names, status codes, error messages
   (except wording that names DSH/DeepSeek Harness, see below), limits and timeouts. Cite
   the JS `file:line` in doc comments where it helps.
3. Use your own target dir to avoid cargo lock contention:
   `CARGO_TARGET_DIR=target-<crate>`.
   Cargo is at `~/.cargo/bin` (add it to `PATH`).
4. Before you finish: `cargo test -p <crate>`, `cargo clippy -p <crate> --all-targets -- -D warnings`
   and `cargo check -p <crate> --target x86_64-pc-windows-msvc` (report if a C dependency
   makes the Windows check impossible on this Mac).
5. Async everywhere (tokio). Long operations take a `CancellationToken` and must also stop
   when their future is dropped (axum drops a handler when the client disconnects).

## Wording

User-visible text must not claim DSH is required. Replace "only inside DeepSeek Harness",
"DSH model", "No DeepSeek model is selected in DSH", etc. with wording about the configured
text model; use `studio_core::llm::NOT_CONFIGURED` when nothing is configured. Where the
plugin said "DeepSeek" meaning "the text model" (e.g. "DeepSeek returned an empty answer"),
say "The text model". Everything else stays word for word.

## Security model (studio-server)

The server binds **127.0.0.1 only**, on a fixed port (default 41807; the web app's IndexedDB
library belongs to the origin, so the port must not change between launches).

- **Host check:** every request's `Host` must be `127.0.0.1:<port>` or `localhost:<port>`
  (blocks DNS rebinding). Otherwise 403.
- **Session cookie:** at startup the server makes a random launch token and a random
  session secret. The window first opens `/__launch?token=<launch token>`; the server sets
  `studio_session=<secret>; HttpOnly; SameSite=Strict; Path=/` and redirects to `/`. Each
  launch token works once. All routes except static GETs (`/`, shell assets, `/plugins/.../app/*`,
  `/favicon.ico`) require the cookie. Other local processes and websites never see the secret.
- The plugin's own checks stay: the per-install bearer token on `/codex` and `/dsh-llm`,
  JSON-only content types on state-changing routes, zip/image content types, size limits.
- `ServerConfig.require_session = false` disables only the cookie check (headless tests).
- **Proxy answers are data, never pages** (`proxy.rs`): the upstream answers on the studio
  origin, so only metadata headers pass (`x-*` request ids and rate limits, `openai-*`,
  `request-id`, `retry-after`, caching headers). `set-cookie`, `clear-site-data`,
  `access-control-*`, `content-security-policy`, `location`, `refresh`, `link` and the like are
  dropped; content types other than JSON, SSE, plain text, octet-stream and image/video/audio
  become `text/plain`; every answer gets `X-Content-Type-Options: nosniff` and
  `Content-Security-Policy: sandbox`.
- **The image API cannot steer the server** (`outbound.rs`): the proxy and `/api/generate`
  follow redirects only within the same host (otherwise the proxy answers 502); result
  `data[].url` links are fetched like the URL importer fetches pages (resolved first, local and
  private addresses refused unless on the API's own origin, pinned DNS, redirects re-checked,
  64 MB cap).

## Settings API (new routes for the shell)

Existing plugin routes keep their exact behaviour. New:

- `GET /plugins/dsh-gpt-image-playground/settings/llm` →
  `{ preset, provider, baseUrl, model, reasoningEfforts, headers, hasKey, keyHint }`
  (`keyHint` masked like `maskKey`: `abc••••wxyz`, `••••` when ≤ 8 chars, `''` when empty).
- `POST .../settings/llm` (`application/json`, else 415) with any of
  `{ preset, provider, baseUrl, model, reasoningEfforts, headers, apiKey }`. An omitted or
  empty `apiKey` keeps the stored key; `apiKey: null` clears it. `baseUrl` must be http(s)
  (400 otherwise). Returns the same object as GET.
- `POST .../settings/llm/test` (`application/json`) with optional overrides (same fields;
  omitted `apiKey` uses the stored key, but only for the stored `baseUrl`: testing another
  address without an `apiKey` is a 400, so no page script can send the key elsewhere)
  → `{ ok, status?, latencyMs, detail, model? }`.
- `GET .../settings/llm/balance` → `{ supported: false }` unless the text model is DeepSeek's
  own API (`https://api.deepseek.com`); then the server asks `GET /user/balance` with the stored
  key (the key goes to that host only) and answers
  `{ supported: true, provider: "DeepSeek", available, balances: [{ currency, total, granted, toppedUp }] }`,
  or 502 `{ error }`. The studio shows it above the OpenRouter balance (Connections card,
  start page). Debug builds: `STUDIO_TEST_DEEPSEEK_BALANCE_URL` points it at a test server.
- `GET .../settings/llm/spending` → `{ supported: false }`, or `{ supported: true, provider, account,
  snapshots: [{ at, currency, total, granted, toppedUp, account }] }`: every balance reading that
  changed, kept in `<data>/spending.json` (0600, 90 days, one baseline kept per series; see
  `crates/studio-server/src/spending.rs`). The studio counts the drops within one account and
  currency as spending (top-ups and key switches are not), next to the per-image `usage.cost`
  the image APIs report (its own ledger, `localStorage` `studio-spending-v1`).
- `GET .../settings` adds `codexHome`, `backupDir` (effective), `backupKeep`, `dataDir`,
  `appName` ("Image Studio") and `version` to the plugin's fields (`pluginVersion` stays too).
- `POST .../settings` also accepts `{ backupDir }` (absolute path or empty = default) and
  `{ backupKeep }` (1..100), each on its own like `codexBin`.

`GET .../api/assist` and `GET .../settings/agent` report `available: true` when
`Settings.llm.is_configured()`; the model is `{ provider, model }` from `Llm::route()`.

## Data locations

- App data: Tauri `app_data_dir()` → `~/Library/Application Support/com.imagestudio.desktop`
  (macOS), `%APPDATA%\com.imagestudio.desktop` (Windows). Holds `settings.json`,
  `profiles.json`, `tasks.json`, `images/`, `chat-images.json`, `upscaler/`, `logs/`.
- Backups: `~/Pictures/Image Studio/Backups` unless `Settings.backupDir` is set.
- The web app's own library (IndexedDB, localStorage) lives in the WebView profile for origin
  `http://127.0.0.1:41807`.

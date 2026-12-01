# Image Studio

A desktop app for making, editing and organising AI images, for **macOS 13.3+** and
**Windows 11**. It is the standalone version of the DeepSeek Harness plugin
`dsh-gpt-image-playground`: the same studio (gallery, Agent, Slides, Campaign Kit,
Worksheets, LUT Studio, style library, local upscaler, library backups), without
DeepSeek Harness and without Node.js.

The interface is the plugin's web app, built from a fork of
[CookSleep/gpt_image_playground](https://github.com/CookSleep/gpt_image_playground) (MIT).
The backend is Rust: a small local server on `127.0.0.1` inside a Tauri 2 window.

## Compared with the plugin

| | DSH plugin | Image Studio |
|---|---|---|
| Runs inside | DeepSeek Harness | its own window (WKWebView on macOS, WebView2 on Windows) |
| Backend | Node.js host process | Rust (`crates/*`), no runtime to install |
| Text model for Assist, Ideas, Slides / Campaign / Worksheet planning and Agent chat | the model selected in DSH | any OpenAI-compatible Chat Completions endpoint you set up: DeepSeek, OpenAI, OpenRouter or custom (avatar menu → **Settings… → Text model**) |
| Image providers, Codex CLI (ChatGPT plan), same-origin API proxy | yes | yes, same behaviour, except that the proxy follows redirects only within the proxy target's host and result links to local network addresses are not downloaded |
| Account balances in the Connections card | OpenRouter | DeepSeek (when it is the text model) above OpenRouter |
| Cost per image, spending history (today / 7 / 30 days, daily chart), low-balance warnings | no | yes: image cost from the provider's `usage.cost` (OpenRouter), DeepSeek spending from balance changes |
| Library backups, restore, daily backup | yes | yes; default folder `~/Pictures/Image Studio/Backups` |
| Local upscaler (Real-ESRGAN), URL / PDF import, compare, LUT Studio | yes | yes |
| **DSH chat tool** (images sent from a DSH chat into the gallery) | yes | **dropped**: there is no DSH chat. The inbox route stays (it is just empty), so nothing in the studio breaks. |

Wording that said "only inside DeepSeek Harness" or "DSH model" now talks about the text
model you configured.

## Install

Download the latest build for your system from the project's Releases (or the
`image-studio-*` artifacts of a CI run).

- **macOS**: open the `.dmg` and drag **Image Studio** to Applications.
- **Windows**: run `Image Studio_<version>_x64-setup.exe`. It installs for the current
  user only (no administrator rights). If WebView2 is missing (rare on Windows 11), the
  installer downloads it.

### Unsigned builds

Builds without signing secrets are not signed with a developer certificate (the app is
only ad-hoc signed, `bundle.macOS.signingIdentity: "-"`), so the system warns the first time:

- **macOS Gatekeeper** ("cannot be opened because the developer cannot be verified"):
  in Finder, **right-click (or Control-click) Image Studio → Open**, then **Open** in the
  dialog. You only do this once. On macOS 15 and later, if there is no Open button, go to
  **System Settings → Privacy & Security** and click **Open Anyway** next to Image Studio.
  If macOS still refuses (for example "is damaged and can't be opened"), remove the
  download quarantine in Terminal: `xattr -dr com.apple.quarantine "/Applications/Image Studio.app"`.
- **Windows SmartScreen** ("Windows protected your PC"): click **More info → Run anyway**.

## First run

1. Avatar menu (top right) → **Settings…** → **Text model**: pick DeepSeek, OpenAI,
   OpenRouter or Custom, paste your API key, **Test connection**, then **Save** and
   **Reload the studio**. The key is stored on this computer only and is never shown
   again (only a hint like `sk-••••cdef`).
2. Settings → **API config** in the studio for your image provider, or Settings… →
   **Codex CLI** → **Use Codex CLI** to make images on your ChatGPT plan (install the
   Codex CLI and run `codex login` first).

## Where your data lives

| What | macOS | Windows |
|---|---|---|
| App data: `settings.json` (API keys, mode 0600 on macOS), `profiles.json`, `tasks.json`, `images/`, `chat-images.json`, `upscaler/` | `~/Library/Application Support/com.imagestudio.desktop` | `%APPDATA%\com.imagestudio.desktop` |
| Logs (one file per day, 14 kept) | `…/com.imagestudio.desktop/logs` | `…\com.imagestudio.desktop\logs` |
| Library backups | `~/Pictures/Image Studio/Backups` | `%USERPROFILE%\Pictures\Image Studio\Backups` |
| The studio's own library (images, history, favourites, chats in IndexedDB / localStorage) | WebKit storage of the app, for origin `http://127.0.0.1:41807` | `%LOCALAPPDATA%\com.imagestudio.desktop\EBWebView` |
| Downloads from the studio | `~/Downloads` (never overwritten: `name (1).png`, …) | `%USERPROFILE%\Downloads` |

Settings… → **About** shows the data folder; **Backups** changes the backup folder and
how many backups are kept (1-100).

The library belongs to the page origin, which includes the port. That is why the port is
fixed (41807). If another program holds it, Image Studio says so and quits instead of
silently opening an empty library on another port. `STUDIO_PORT=<n>` overrides it (for
testing; a different port shows a different, empty library).

## Moving your library from DeepSeek Harness

1. In DSH, open the studio → avatar menu → **Library backup…** → back up now. The zip
   lands in `~/Pictures/DSH Image Studio/Backups` (or the plugin's `backupDir`).
2. Copy that zip into Image Studio's backup folder (`~/Pictures/Image Studio/Backups`,
   or the folder set in Settings… → **Backups**). Alternatively point Settings… → Backups
   at the DSH backup folder for a moment.
3. In Image Studio: avatar menu → **Library backup…** → pick the backup → **Restore**.
   Restore adds the images, history, favourites and Agent chats and deletes nothing.

API keys and settings are not in backups: set up the text model and image providers again.

## Security model

- The server listens on **127.0.0.1 only**, never on the network.
- Every request's `Host` header must be `127.0.0.1:<port>` or `localhost:<port>` (blocks
  DNS rebinding).
- At launch the server creates a one-time launch token and a random session secret. The
  window opens `/__launch?token=…`, which sets an `HttpOnly; SameSite=Strict` session
  cookie and redirects to the app. Every non-static route requires that cookie, so other
  local programs and web sites cannot use the server.
- The plugin's own checks stay: a per-install bearer token on the Codex and text-model
  bridges, JSON-only content types on state-changing routes, size limits.
- The window has **no IPC bridge**: it is an ordinary web page on the local origin, and the
  Tauri capability file grants it nothing. Downloads, popups and links are handled by the
  Rust host through the web view's own hooks:
  - same-origin `window.open` (the Slides audience view) opens a real child window that
    keeps `window.opener`;
  - web links open in your default browser; `file:`, `javascript:` and unknown schemes are
    refused;
  - "Show in folder" on a download notice navigates to `/__host/reveal/<id>`, which the
    host intercepts (it never reaches the server) and answers by revealing that one
    download.
- **CSP is `null` in `tauri.conf.json`.** Tauri's CSP applies only to pages Tauri serves
  from its own asset protocol; this window loads `http://127.0.0.1:<port>` from our own
  server. Every file it serves carries `X-Content-Type-Options: nosniff`; its HTML pages
  also carry `X-Frame-Options: SAMEORIGIN` and `Content-Security-Policy: frame-ancestors 'self'`,
  so only the shell may frame the studio. Answers from the API proxy are additionally
  sandboxed (`Content-Security-Policy: sandbox`). The API itself is protected by the
  `Host` check and the `SameSite=Strict` session cookie above.
  The bundled `dist/` page is a placeholder that is never shown.

## Build from source

Requirements: Rust 1.90+ (`rustup`), Node.js 18+ (only for the Tauri CLI), and

- macOS: Xcode Command Line Tools (`xcode-select --install`);
- Windows: Visual Studio Build Tools with "Desktop development with C++", and WebView2
  (already on Windows 11).

```bash
npm install            # Tauri CLI
npm run dev            # debug build, opens the window
npm run build          # release bundles for this machine
npm run build:mac      # macOS universal (Apple silicon + Intel): .app and .dmg
                       #   needs: rustup target add aarch64-apple-darwin x86_64-apple-darwin
npm run build:win      # Windows x64 NSIS installer (run on Windows)
cargo test --workspace # all Rust tests
```

Bundles land in `target/<target>/release/bundle/`. The headless server alone (no window,
for testing the API): `cargo run -p studio-server -- --port 41807`.

CI (`.github/workflows/build.yml`) builds macOS (universal) and Windows on every push,
runs the tests and uploads the bundles. Signing is optional: set `APPLE_CERTIFICATE`,
`APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY` (and `APPLE_ID`,
`APPLE_PASSWORD`, `APPLE_TEAM_ID` for notarization) as repository secrets; for Windows add
a `certificateThumbprint` or `signCommand` to `src-tauri/tauri.windows.conf.json`.

### Updating the studio interface

`app/` is a copy of the plugin's `vendor-app/` build with a few user-visible strings
rewritten (DSH wording). To refresh it:

```bash
npm run sync                                  # from ../dsh-plugins/dsh-gpt-image-playground/vendor-app
node scripts/sync-frontend.mjs --from <dir>   # from another build
node scripts/sync-frontend.mjs --dry-run      # report only
```

Each rewrite prints its match count; if one matches nothing (the frontend changed), the
script fails and leaves `app/` untouched. It also regenerates `shell/fonts.css`, which
points the host page at the app's bundled Inter font.

## Layout

```
app/          the studio web app (generated by scripts/sync-frontend.mjs)
shell/        host page: frames the studio, settings panel, download notices
crates/       studio-core, studio-llm, studio-assist, studio-codex, studio-media, studio-server
src-tauri/    the desktop app: window, downloads, popups, single instance, bundling
docs/         ARCHITECTURE.md
```

## Known limitations

- **Element fullscreen** (`requestFullscreen`, used by Slides present mode) works on macOS
  (wry turns on `WKPreferences.elementFullscreenEnabled` on 12.3+) and on Windows (Tauri
  turns WebView2's fullscreen-element signal into window fullscreen).
- On macOS the web view asks the host about subframe navigations too, so an `<iframe>`
  pointing at another web site would open in the browser instead of loading. The studio
  embeds no such frames.
- There is no folder picker in Settings… (the window has no IPC); paste a full path.

## License

MIT, see [LICENSE](LICENSE). The studio interface is based on GPT Image Playground by
CookSleep (MIT); see [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

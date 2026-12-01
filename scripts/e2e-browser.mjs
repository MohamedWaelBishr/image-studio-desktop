#!/usr/bin/env node
/**
 * Browser end-to-end check of the studio server, the shell page and the studio app.
 *
 *   node scripts/e2e-browser.mjs [--out DIR] [--chrome PATH] [--server-bin PATH] [--keep]
 *
 * What it does:
 *  - starts a fake OpenAI-compatible Chat Completions server (SSE and plain JSON)
 *    and a fake `codex` script, writes <tmp>/data/settings.json with the fake
 *    model as the text model, then starts the dev server WITH the session check;
 *  - drives headless Google Chrome over the DevTools protocol (Node's built-in
 *    WebSocket, no npm packages);
 *  - checks the launch link (cookie + redirect, single use), the shell and the
 *    studio iframe (console errors and failed requests in both frames), the
 *    studio's API calls, the host settings panel (avatar menu → Settings…),
 *    saving Text model / API proxy / Codex path (and that they persist), Enhance
 *    end to end through the Assist menu, the Codex "Use Codex CLI" link import,
 *    dark mode and the layout at 1440x900 and 1024x700;
 *  - writes screenshots and report.json into --out and prints a summary.
 *
 * Exit code 0 when every check passed, 1 otherwise. Needs Node 22+ and Chrome
 * (default: /Applications/Google Chrome.app). The server binary defaults to
 * target/debug/studio-server (built with cargo when missing).
 */
import { spawn, spawnSync } from 'node:child_process'
import { createServer, request as httpRequest } from 'node:http'
import { existsSync, mkdirSync, readFileSync, writeFileSync, chmodSync, rmSync, symlinkSync, unlinkSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { setTimeout as sleep } from 'node:timers/promises'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const BASE = '/plugins/dsh-gpt-image-playground'

// ------------------------------------------------------------------ arguments

function parseArgs() {
  const args = { out: '', chrome: '', serverBin: '', keep: false }
  const argv = process.argv.slice(2)
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--out') args.out = argv[++i]
    else if (a === '--chrome') args.chrome = argv[++i]
    else if (a === '--server-bin') args.serverBin = argv[++i]
    else if (a === '--keep') args.keep = true
    else {
      console.error(`unknown argument ${a}`)
      process.exit(2)
    }
  }
  const tmpRoot = existsSync('/private/tmp') ? '/private/tmp' : '/tmp'
  args.out ||= join(tmpRoot, `image-studio-e2e-${Date.now()}`)
  args.chrome ||= process.env.CHROME_PATH || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
  args.serverBin ||= join(ROOT, 'target', 'debug', process.platform === 'win32' ? 'studio-server.exe' : 'studio-server')
  return args
}

const args = parseArgs()
const OUT = resolve(args.out)
mkdirSync(OUT, { recursive: true })
const SHOTS = join(OUT, 'screenshots')
mkdirSync(SHOTS, { recursive: true })

// ------------------------------------------------------------------- reporting

const results = [] // { name, ok, detail }
const problems = [] // free-form observations that are not pass/fail checks
const screenshots = []
function check(name, ok, detail = '') {
  results.push({ name, ok: Boolean(ok), detail: typeof detail === 'string' ? detail : JSON.stringify(detail) })
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  -- ${typeof detail === 'string' ? detail : JSON.stringify(detail)}` : ''}`)
  return Boolean(ok)
}
function note(text) {
  problems.push(text)
  console.log(`NOTE  ${text}`)
}

// ----------------------------------------------------------- child processes

const children = []
function track(child) {
  children.push(child)
  return child
}
function killAll() {
  for (const child of children) {
    try {
      if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL')
    } catch {
      /* gone */
    }
  }
}
process.on('exit', killAll)
process.on('SIGINT', () => {
  killAll()
  process.exit(130)
})

// ------------------------------------------------------------ fake text model

const llmLog = []
const imageLog = []
const balanceLog = []
/** The fake DeepSeek account; the test lowers it to make spending appear. */
const fakeDeepSeek = { total: 110 }
/** USD the fake image API reports per call as usage.cost (like OpenRouter). */
const FAKE_IMAGE_COST = 0.064
/** 8x8 opaque PNG answered by the fake image API. */
const TINY_PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAFElEQVR4nGP4z8CAFTGMSgwpCQBPt/8BqVZGpAAAAABJRU5ErkJggg=='
const ENHANCED = 'A red fox curled up in fresh snow at golden hour, soft rim light, shallow depth of field'
function fakeAnswer(body) {
  const system = (body.messages || []).find((m) => m.role === 'system')
  const sys = typeof system?.content === 'string' ? system.content : JSON.stringify(system?.content ?? '')
  if (/title/i.test(sys) && /tags/i.test(sys) && !/enhance|rewrite/i.test(sys)) {
    return JSON.stringify({ title: 'Snow fox', tags: ['fox', 'snow'] })
  }
  if ((body.messages || []).some((m) => m.content === 'Reply with OK')) return 'OK'
  return JSON.stringify({ prompt: ENHANCED, kind: 'scene', changes: ['added light', 'added lens'] })
}

function startFakeLlm() {
  return new Promise((resolveStart) => {
    const server = createServer((req, res) => {
      let raw = ''
      req.on('data', (chunk) => (raw += chunk))
      req.on('end', async () => {
        let body = {}
        try {
          body = JSON.parse(raw || '{}')
        } catch {
          /* keep {} */
        }
        // The studio calls image APIs straight from the page (cross origin), like a real provider.
        res.setHeader('access-control-allow-origin', '*')
        res.setHeader('access-control-allow-headers', '*')
        res.setHeader('access-control-allow-methods', 'GET, POST, OPTIONS')
        if (req.method === 'OPTIONS') {
          res.writeHead(204)
          res.end()
          return
        }
        if (req.method === 'GET' && req.url === '/user/balance') {
          balanceLog.push({ auth: req.headers.authorization || '', at: Date.now() })
          res.writeHead(200, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ is_available: true, balance_infos: [{ currency: 'CNY', total_balance: fakeDeepSeek.total.toFixed(2), granted_balance: '10.00', topped_up_balance: (fakeDeepSeek.total - 10).toFixed(2) }] }))
          return
        }
        if (req.method === 'POST' && req.url.endsWith('/images/generations')) {
          imageLog.push({ url: req.url, auth: req.headers.authorization || '', model: body.model, prompt: body.prompt, at: Date.now() })
          res.writeHead(200, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ created: Math.floor(Date.now() / 1000), data: [{ b64_json: TINY_PNG }], usage: { cost: FAKE_IMAGE_COST } }))
          return
        }
        llmLog.push({ method: req.method, url: req.url, auth: req.headers.authorization || '', stream: body.stream, model: body.model, at: Date.now() })
        if (req.method !== 'POST' || !req.url.endsWith('/chat/completions')) {
          res.writeHead(404, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ error: { message: 'not found' } }))
          return
        }
        const content = fakeAnswer(body)
        if (!body.stream) {
          res.writeHead(200, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ id: 'c1', object: 'chat.completion', model: body.model, choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5 } }))
          return
        }
        res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' })
        res.write(': ping\n\n')
        const pieces = content.match(/.{1,12}/gs) || ['']
        for (const piece of pieces) {
          res.write(`data: ${JSON.stringify({ id: 'c1', object: 'chat.completion.chunk', model: body.model, choices: [{ index: 0, delta: { content: piece } }] })}\n\n`)
          await sleep(5)
        }
        res.write(`data: ${JSON.stringify({ id: 'c1', object: 'chat.completion.chunk', model: body.model, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 20 } })}\n\n`)
        res.write('data: [DONE]\n\n')
        res.end()
      })
    })
    server.listen(0, '127.0.0.1', () => resolveStart(server))
  })
}

// ------------------------------------------------------------------ dev server

function ensureServerBin() {
  if (existsSync(args.serverBin)) return
  console.log('building studio-server…')
  const env = { ...process.env, PATH: `${process.env.HOME}/.cargo/bin:${process.env.PATH}` }
  const built = spawnSync('cargo', ['build', '-p', 'studio-server'], { cwd: ROOT, env, stdio: 'inherit' })
  if (built.status !== 0) throw new Error('cargo build -p studio-server failed')
}

function startStudioServer(dataDir, backupDir, extraEnv = {}) {
  return new Promise((resolveStart, reject) => {
    const child = track(spawn(args.serverBin, ['--port', '0', '--data', dataDir, '--backups', backupDir], { stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env, RUST_LOG: 'info', ...extraEnv } }))
    let out = ''
    const logFile = join(OUT, 'studio-server.log')
    const lines = []
    const onData = (chunk) => {
      const text = chunk.toString()
      lines.push(text)
      out += text
      const origin = out.match(/server on (http:\/\/127\.0\.0\.1:\d+)/)
      const launch = out.match(/open:\s+(http:\/\/\S+__launch\?token=\w+)/)
      if (origin && launch) resolveStart({ child, origin: origin[1], launchUrl: launch[1], log: () => lines.join('') })
    }
    child.stdout.on('data', onData)
    child.stderr.on('data', (chunk) => lines.push(chunk.toString()))
    child.on('exit', (code) => {
      writeFileSync(logFile, lines.join(''))
      reject(new Error(`studio-server exited early (${code}): ${lines.join('').slice(-2000)}`))
    })
    setTimeout(() => reject(new Error(`studio-server did not print its URLs: ${out}`)), 30000)
  })
}

// -------------------------------------------------------------- CDP plumbing

class Cdp {
  constructor(url) {
    this.url = url
    this.id = 0
    this.pending = new Map()
    this.listeners = []
  }
  async open() {
    this.ws = new WebSocket(this.url)
    await new Promise((ok, fail) => {
      this.ws.addEventListener('open', ok, { once: true })
      this.ws.addEventListener('error', fail, { once: true })
    })
    this.ws.addEventListener('message', (event) => {
      const msg = JSON.parse(typeof event.data === 'string' ? event.data : Buffer.from(event.data).toString())
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const { ok, fail, method } = this.pending.get(msg.id)
        this.pending.delete(msg.id)
        if (msg.error) fail(new Error(`${method}: ${msg.error.message} ${msg.error.data || ''}`))
        else ok(msg.result)
      } else if (msg.method) {
        for (const listener of this.listeners) listener(msg)
      }
    })
  }
  send(method, params = {}, sessionId) {
    const id = ++this.id
    const payload = { id, method, params }
    if (sessionId) payload.sessionId = sessionId
    return new Promise((ok, fail) => {
      this.pending.set(id, { ok, fail, method })
      this.ws.send(JSON.stringify(payload))
    })
  }
  on(listener) {
    this.listeners.push(listener)
  }
  close() {
    try {
      this.ws.close()
    } catch {
      /* closed */
    }
  }
}

async function startChrome(profileDir) {
  if (!existsSync(args.chrome)) throw new Error(`Chrome not found at ${args.chrome} (pass --chrome)`)
  const child = track(
    spawn(
      args.chrome,
      [
        '--headless=new',
        '--remote-debugging-port=0',
        `--user-data-dir=${profileDir}`,
        '--no-first-run',
        '--no-default-browser-check',
        '--disable-gpu',
        '--disable-extensions',
        '--disable-background-networking',
        '--disable-sync',
        '--hide-scrollbars',
        '--mute-audio',
        '--window-size=1440,900',
        'about:blank',
      ],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    ),
  )
  const portFile = join(profileDir, 'DevToolsActivePort')
  for (let i = 0; i < 150; i++) {
    if (existsSync(portFile)) {
      const [port, path] = readFileSync(portFile, 'utf8').trim().split('\n')
      if (port && path) return { child, wsUrl: `ws://127.0.0.1:${port}${path}` }
    }
    await sleep(100)
  }
  throw new Error('Chrome did not start (no DevToolsActivePort)')
}

/** One page target with console / network bookkeeping. */
class Page {
  constructor(cdp, sessionId, label) {
    this.cdp = cdp
    this.sid = sessionId
    this.label = label
    this.frames = new Map() // frameId -> url
    this.contexts = new Map() // executionContextId -> frameId
    this.console = [] // { frame, level, text, url, source }
    this.requests = new Map() // requestId -> { url, method, frameId, status, failed, type }
    this.mainFrameId = null
    cdp.on((msg) => {
      if (msg.sessionId !== this.sid) return
      this.onEvent(msg.method, msg.params)
    })
  }
  send(method, params) {
    return this.cdp.send(method, params, this.sid)
  }
  frameLabel(frameId) {
    if (!frameId) return 'unknown'
    if (frameId === this.mainFrameId) return 'shell'
    const url = this.frames.get(frameId) || ''
    if (url.includes('/app/')) return 'app'
    return `frame(${url || frameId})`
  }
  onEvent(method, p) {
    switch (method) {
      case 'Page.frameNavigated':
        this.frames.set(p.frame.id, p.frame.url)
        if (!p.frame.parentId) this.mainFrameId = p.frame.id
        break
      case 'Runtime.executionContextCreated':
        if (p.context.auxData?.frameId) this.contexts.set(p.context.id, p.context.auxData.frameId)
        break
      case 'Runtime.consoleAPICalled': {
        const text = p.args.map((a) => (a.value !== undefined ? String(a.value) : a.description || a.type)).join(' ')
        const frame = this.frameLabel(this.contexts.get(p.executionContextId))
        const top = p.stackTrace?.callFrames?.[0]
        this.console.push({ frame, level: p.type, text, url: top ? `${top.url}:${top.lineNumber + 1}` : '', source: 'console' })
        break
      }
      case 'Runtime.exceptionThrown': {
        const d = p.exceptionDetails
        const frame = this.frameLabel(this.contexts.get(d.executionContextId))
        this.console.push({ frame, level: 'uncaught', text: d.exception?.description || d.text, url: d.url ? `${d.url}:${d.lineNumber + 1}` : '', source: 'exception' })
        break
      }
      case 'Log.entryAdded': {
        const e = p.entry
        this.console.push({ frame: e.url && e.url.includes('/app/') ? 'app' : 'browser', level: e.level, text: e.text, url: e.url || '', source: `log:${e.source}` })
        break
      }
      case 'Network.requestWillBeSent': {
        const prev = this.requests.get(p.requestId)
        if (prev && p.redirectResponse) {
          prev.status = p.redirectResponse.status
          prev.redirectHeaders = p.redirectResponse.headers
          this.requests.set(`${p.requestId}#${prev.url}`, prev)
        }
        this.requests.set(p.requestId, { url: p.request.url, method: p.request.method, frameId: p.frameId, type: p.type, status: 0, failed: '', at: Date.now() })
        break
      }
      case 'Network.responseReceived': {
        const r = this.requests.get(p.requestId)
        if (r) {
          r.status = p.response.status
          r.mime = p.response.mimeType
        }
        break
      }
      case 'Network.responseReceivedExtraInfo': {
        const r = this.requests.get(p.requestId)
        if (r && p.headers) r.extraHeaders = { ...(r.extraHeaders || {}), [p.statusCode]: p.headers }
        break
      }
      case 'Network.loadingFailed': {
        const r = this.requests.get(p.requestId)
        if (r) {
          r.failed = p.errorText
          r.canceled = p.canceled
          r.blocked = p.blockedReason
        }
        break
      }
      default:
    }
  }
  async init({ tauri = true } = {}) {
    // Emulate the Tauri window on Windows: Tauri defines a non-configurable
    // window.isTauri = true and __TAURI_INTERNALS__, and WebView2 runs these init
    // scripts in subframes too (wry: "scripts are always added to subframes"), so the
    // studio iframe sees them. This app grants the page no commands, so every invoke
    // is refused like Tauri's ACL refuses it; the calls are recorded per frame.
    if (tauri) await this.send('Page.addScriptToEvaluateOnNewDocument', {
      source: `Object.defineProperty(window, 'isTauri', { value: true });
        Object.defineProperty(window, '__tauriInvokes', { value: [] });
        Object.defineProperty(window, '__TAURI_INTERNALS__', { value: {
          plugins: {},
          metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } },
          transformCallback() { return 0 },
          unregisterCallback() {},
          convertFileSrc(p) { return p },
          invoke(cmd) { window.__tauriInvokes.push(cmd); return Promise.reject('Command ' + cmd + ' not allowed by ACL') },
        } });`,
    })
    await this.send('Page.enable')
    await this.send('Runtime.enable')
    await this.send('Network.enable')
    await this.send('Log.enable')
    const tree = await this.send('Page.getFrameTree')
    this.mainFrameId = tree.frameTree.frame.id
  }
  async navigate(url, waitMs = 15000) {
    const loaded = this.waitEvent('Page.loadEventFired', waitMs)
    const result = await this.send('Page.navigate', { url })
    await loaded.catch(() => {})
    return result
  }
  waitEvent(name, timeout) {
    return new Promise((ok, fail) => {
      const timer = setTimeout(() => fail(new Error(`timeout waiting for ${name}`)), timeout)
      const listener = (msg) => {
        if (msg.sessionId === this.sid && msg.method === name) {
          clearTimeout(timer)
          this.cdp.listeners = this.cdp.listeners.filter((l) => l !== listener)
          ok(msg.params)
        }
      }
      this.cdp.on(listener)
    })
  }
  /** Evaluate an expression (or a function source called with no args) in the top page. */
  async eval(source) {
    const expression = typeof source === 'function' ? `(${source.toString()})()` : source
    const r = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true, userGesture: true })
    if (r.exceptionDetails) throw new Error(`eval failed: ${r.exceptionDetails.exception?.description || r.exceptionDetails.text}`)
    return r.result.value
  }
  /** Evaluate `body` (a function source taking (doc, win)) inside the studio iframe. */
  async app(fnSource, ...params) {
    const call = `(async () => { const f = document.getElementById('studio'); const doc = f && f.contentDocument; const win = f && f.contentWindow; if (!doc) throw new Error('no app frame'); return await (${fnSource.toString()})(doc, win, ...${JSON.stringify(params)}) })()`
    return this.eval(call)
  }
  async waitFor(fnSource, { timeout = 15000, interval = 200, inApp = false, params = [] } = {}) {
    const end = Date.now() + timeout
    let last
    while (Date.now() < end) {
      try {
        last = inApp ? await this.app(fnSource, ...params) : await this.eval(`(${fnSource.toString()})(...${JSON.stringify(params)})`)
        if (last) return last
      } catch (error) {
        last = error.message
      }
      await sleep(interval)
    }
    return null
  }
  async screenshot(name) {
    const { data } = await this.send('Page.captureScreenshot', { format: 'png' })
    const file = join(SHOTS, `${name}.png`)
    writeFileSync(file, Buffer.from(data, 'base64'))
    screenshots.push(file)
    return file
  }
  async viewport(width, height) {
    await this.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false })
    await sleep(600)
  }
  async colorScheme(value) {
    await this.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value }] })
    await sleep(600)
  }
  async click(x, y) {
    await this.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y })
    await this.send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1 })
    await this.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 })
    await sleep(250)
  }
  /** Click the centre of the element `finder(doc)` returns, in the app frame or the shell. */
  async clickWhere(finderSource, { inApp = true, params = [] } = {}) {
    const fn = `(doc, win, ...params) => { const el = (${finderSource.toString()})(doc, ...params); if (!el) return null; el.scrollIntoView({block:'center', inline:'center'}); const r = el.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height, text: (el.textContent || el.getAttribute('aria-label') || '').trim().slice(0, 60) } }`
    let box
    if (inApp) {
      box = await this.app(fn, ...params)
      if (box) {
        const offset = await this.eval(`(() => { const r = document.getElementById('studio').getBoundingClientRect(); return { x: r.left, y: r.top } })()`)
        box.x += offset.x
        box.y += offset.y
      }
    } else {
      box = await this.eval(`(${fn})(document, window, ...${JSON.stringify(params)})`)
    }
    if (!box || box.w === 0 || box.h === 0) return null
    await this.click(box.x, box.y)
    return box
  }
  async type(text) {
    await this.send('Input.insertText', { text })
    await sleep(150)
  }
  async key(key, code = key, keyCode = 0) {
    await this.send('Input.dispatchKeyEvent', { type: 'keyDown', key, code, windowsVirtualKeyCode: keyCode })
    await this.send('Input.dispatchKeyEvent', { type: 'keyUp', key, code, windowsVirtualKeyCode: keyCode })
    await sleep(100)
  }
}

async function newPage(cdp, label, browserContextId, { tauri = true } = {}) {
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank', ...(browserContextId ? { browserContextId } : {}) })
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true })
  const page = new Page(cdp, sessionId, label)
  page.targetId = targetId
  await page.init({ tauri })
  return page
}

// ----------------------------------------------------------- DOM finders
// (run inside the page; written as plain functions so they serialise)

const byText = (doc, tag, text) => Array.from(doc.querySelectorAll(tag)).find((el) => (el.textContent || '').trim() === text && el.getClientRects().length > 0)
const byLabel = (doc, label) => Array.from(doc.querySelectorAll(`[aria-label="${label}"]`)).find((el) => el.getClientRects().length > 0)

// ----------------------------------------------------------------------- main

async function main() {
  ensureServerBin()
  const work = join(OUT, 'work')
  rmSync(work, { recursive: true, force: true })
  const dataDir = join(work, 'data')
  const backupDir = join(work, 'backups')
  const chromeProfile = join(work, 'chrome-profile')
  mkdirSync(dataDir, { recursive: true })
  mkdirSync(backupDir, { recursive: true })
  mkdirSync(chromeProfile, { recursive: true })

  const fakeLlm = await startFakeLlm()
  const llmPort = fakeLlm.address().port
  const llmBase = `http://127.0.0.1:${llmPort}/v1`

  // Named `codex` because the server (like the plugin) only accepts a path whose basename is codex[.exe|.cmd].
  mkdirSync(join(work, 'bin'), { recursive: true })
  const fakeCodex = join(work, 'bin', 'codex')
  writeFileSync(fakeCodex, '#!/bin/sh\ncase "$1" in\n  login) echo "Logged in using ChatGPT"; exit 0 ;;\n  --version) echo "codex-cli 0.0.0-fake"; exit 0 ;;\n  *) echo "fake codex: $*" >&2; exit 1 ;;\nesac\n')
  chmodSync(fakeCodex, 0o755)

  const settingsFile = join(dataDir, 'settings.json')
  writeFileSync(
    settingsFile,
    JSON.stringify({ llm: { preset: 'custom', provider: 'Fake LLM', baseUrl: llmBase, apiKey: 'sk-fake-key-1234567890', model: 'fake-model', reasoningEfforts: [], headers: {} } }, null, 2),
  )

  // The fake model also answers DeepSeek's GET /user/balance (debug builds only).
  const server = await startStudioServer(dataDir, backupDir, { STUDIO_TEST_DEEPSEEK_BALANCE_URL: `http://127.0.0.1:${llmPort}/user/balance` })
  const { origin, launchUrl } = server
  console.log(`server ${origin}  launch ${launchUrl}  fake llm ${llmBase}`)

  // --- session gate, before the browser --------------------------------------------
  const noCookie = await fetch(`${origin}${BASE}/api/me`)
  check('API without the session cookie is refused (401)', noCookie.status === 401, `status ${noCookie.status}`)
  const staticOk = await fetch(`${origin}/`)
  check('Shell page is served without the cookie', staticOk.status === 200, `status ${staticOk.status}`)
  const badHost = await new Promise((ok) => {
    const req = httpRequest(`${origin}/`, { headers: { host: 'evil.test' } }, (res) => {
      res.resume()
      ok({ status: res.statusCode })
    })
    req.on('error', (e) => ok({ status: `error ${e.message}` }))
    req.end()
  })
  check('Foreign Host header is refused (403)', badHost.status === 403, `status ${badHost.status}`)

  // --- browser ------------------------------------------------------------------------
  const chrome = await startChrome(chromeProfile)
  const cdp = new Cdp(chrome.wsUrl)
  await cdp.open()
  const page = await newPage(cdp, 'main')
  await page.viewport(1440, 900)
  await page.colorScheme('light')

  // 1. launch link: cookie + redirect to /
  await page.navigate(launchUrl, 20000)
  const launchReq = [...page.requests.values()].find((r) => r.url.startsWith(launchUrl.split('?')[0]))
  // Chrome reports Set-Cookie only in responseReceivedExtraInfo, which for a redirect may land on the follow-up entry.
  const headerBags = [...page.requests.values()].flatMap((r) => [...Object.values(r.extraHeaders || {}), r.redirectHeaders || {}])
  const setCookie = headerBags.map((h) => Object.entries(h).filter(([k]) => k.toLowerCase() === 'set-cookie').map(([, v]) => v).join(' ')).join(' ')
  if (!setCookie) note(`launch request as recorded: ${JSON.stringify(launchReq).replace(/studio_session=\w+/g, 'studio_session=<secret>').slice(0, 800)}`)
  check('Launch URL answers 302 with a redirect', launchReq && launchReq.status === 302, launchReq ? `status ${launchReq.status}` : 'no request seen')
  check('Launch URL sets studio_session HttpOnly SameSite=Strict', /studio_session=\w+/.test(setCookie) && /HttpOnly/i.test(setCookie) && /SameSite=Strict/i.test(setCookie), setCookie.replace(/studio_session=\w+/, 'studio_session=<secret>'))
  const finalUrl = await page.eval('location.href')
  check('Launch URL redirects to /', finalUrl === `${origin}/`, finalUrl)
  const { cookies } = await page.send('Network.getCookies', { urls: [origin] })
  const session = cookies.find((c) => c.name === 'studio_session')
  check('Browser holds the session cookie (HttpOnly, SameSite Strict, Path /)', session && session.httpOnly && session.sameSite === 'Strict' && session.path === '/', session ? JSON.stringify({ httpOnly: session.httpOnly, sameSite: session.sameSite, path: session.path, session: session.session }) : 'missing')
  const docCookie = await page.eval('document.cookie')
  check('Session cookie is not readable from page script', !/studio_session/.test(docCookie), JSON.stringify(docCookie))

  // 2. launch link is single use
  const reuse = await fetch(launchUrl, { redirect: 'manual' })
  const reuseText = await reuse.text()
  check('Second use of the launch URL (no cookie) is refused', reuse.status === 403 && !reuse.headers.get('set-cookie'), `status ${reuse.status} ${reuseText.slice(0, 120)}`)
  const { browserContextId } = await cdp.send('Target.createBrowserContext')
  const fresh = await newPage(cdp, 'fresh', browserContextId)
  await fresh.navigate(launchUrl)
  const freshReq = [...fresh.requests.values()].find((r) => r.url.includes('/__launch'))
  const freshCookies = (await fresh.send('Network.getCookies', { urls: [origin] })).cookies
  check('Second use of the launch URL in a fresh browser profile is refused', freshReq && freshReq.status === 403 && !freshCookies.some((c) => c.name === 'studio_session'), `status ${freshReq?.status}, cookie ${freshCookies.some((c) => c.name === 'studio_session')}`)
  const freshApi = await fresh.eval(`fetch('${BASE}/api/me').then(r => r.status)`)
  check('Without the cookie the app API is refused in the browser too', freshApi === 401, `status ${freshApi}`)
  await cdp.send('Target.closeTarget', { targetId: fresh.targetId })
  await cdp.send('Target.disposeBrowserContext', { browserContextId })

  // 3. shell + app render
  const appReady = await page.waitFor(() => {
    const f = document.getElementById('studio')
    const d = f && f.contentDocument
    return Boolean(d && d.querySelector('[aria-label="Profile"]'))
  }, { timeout: 30000 })
  check('Studio iframe renders (avatar button present)', appReady)
  // Let the studio settle: agent setup, assist probe, two inbox polls.
  await sleep(12000)
  await page.screenshot('01-light-1440x900')

  const apiCalls = [...page.requests.values()].filter((r) => r.url.includes(`${BASE}/`) && !r.url.includes('/app/'))
  const want = { '/api/me': 'GET', '/api/assist': 'GET', '/settings/agent': 'GET', '/api/inbox': 'GET', '/api/upscaler': 'GET' }
  for (const [path, method] of Object.entries(want)) {
    const hits = apiCalls.filter((r) => new URL(r.url).pathname === `${BASE}${path}` && r.method === method)
    const ok = hits.length > 0 && hits.every((r) => r.status === 200)
    check(`App calls ${method} ${path} with the cookie (200)`, ok, hits.length ? hits.map((r) => r.status).join(',') + ` x${hits.length}` : 'never called')
  }
  // DeepSeek balance: the host asks with the stored key; the studio shows it above OpenRouter.
  const balanceApi = await page.eval(`fetch('${BASE}/settings/llm/balance').then(async r => ({ status: r.status, body: await r.json() }))`)
  check('GET /settings/llm/balance returns the DeepSeek balance', balanceApi.status === 200 && balanceApi.body.supported === true && balanceApi.body.provider === 'DeepSeek' && balanceApi.body.balances?.[0]?.currency === 'CNY' && balanceApi.body.balances[0].total === 110 && balanceApi.body.balances[0].toppedUp === 100, JSON.stringify(balanceApi))
  check('Balance request reached DeepSeek with the stored key', balanceLog.length > 0 && balanceLog.every((l) => l.auth === 'Bearer sk-fake-key-1234567890'), `${balanceLog.length} requests`)
  const card = await page.app((doc) => {
    const btn = Array.from(doc.querySelectorAll('button')).find((b) => /^Connections/.test((b.textContent || '').trim()) && b.getClientRects().length)
    return btn ? (btn.textContent || '').replace(/\s+/g, ' ').trim() : ''
  })
  check('Connections card shows the DeepSeek balance above OpenRouter', /DeepSeek\s*¥110\.00 left/.test(card) && card.indexOf('DeepSeek') < card.indexOf('OpenRouter'), card)
  const startRow = await page.app((doc) => (doc.body.textContent || '').includes('DeepSeek · ¥110.00 left'))
  check('Start page "Text model" row shows the DeepSeek balance', startRow)
  const opened = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => /^Connections/.test((b.textContent || '').trim()) && b.getClientRects().length))
  const details = opened ? await page.waitFor((doc) => {
    const label = Array.from(doc.querySelectorAll('dt')).find((d) => d.textContent === 'Topped up' && d.getClientRects().length)
    return label ? (label.closest('div')?.textContent || '').replace(/\s+/g, ' ') : null
  }, { inApp: true, timeout: 5000 }) : null
  check('Connections popover lists DeepSeek topped up, granted and balance', /Topped up\s*¥100\.00/.test(details || '') && /Granted\s*¥10\.00/.test(details || '') && /Balance\s*¥110\.00/.test(details || ''), details || 'no popover')
  await page.screenshot('01b-connections-balances')
  if (opened) await page.key('Escape')
  await page.clickWhere((doc) => doc.querySelector('h1'))

  const inboxHits = apiCalls.filter((r) => r.url.includes('/api/inbox'))
  check('Inbox polling repeats', inboxHits.length >= 2, `${inboxHits.length} calls`)
  const assistInfo = await page.eval(`fetch('${BASE}/api/assist').then(r => r.json())`)
  check('GET /api/assist reports the fake text model', assistInfo.available === true && assistInfo.model === 'fake-model', JSON.stringify(assistInfo))
  const agentInfo = await page.eval(`fetch('${BASE}/settings/agent').then(r => r.json())`)
  check('GET /settings/agent available with model', agentInfo.available === true && agentInfo.model?.model === 'fake-model', JSON.stringify({ ...agentInfo, token: agentInfo.token ? '<token>' : agentInfo.token }))

  // 4. host settings panel via the avatar menu
  const avatar = await page.clickWhere((doc) => doc.querySelector('[aria-label="Profile"]'))
  check('Avatar button clicked', Boolean(avatar), avatar?.text)
  const menuItem = await page.waitFor((doc) => Array.from(doc.querySelectorAll('button')).some((b) => (b.textContent || '').trim() === 'Settings…' && b.getClientRects().length), { inApp: true, timeout: 5000 })
  check('Avatar menu shows "Settings…"', Boolean(menuItem))
  await page.screenshot('02-avatar-menu')
  await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Settings…' && b.getClientRects().length))
  const panelOpen = await page.waitFor(() => !document.getElementById('settings').hidden, { timeout: 5000 })
  check('Settings… opens the host settings panel', Boolean(panelOpen))
  await sleep(800)
  await page.screenshot('03-settings-text-model-light')

  // Text model tab
  const llmForm = await page.eval(() => ({ preset: document.getElementById('llm-preset').value, base: document.getElementById('llm-base').value, model: document.getElementById('llm-model').value, hint: document.getElementById('llm-key-hint').textContent, provider: document.getElementById('llm-provider').value, providerHidden: document.getElementById('llm-provider-field').hidden }))
  check('Text model form shows saved values', llmForm.preset === 'custom' && llmForm.base === llmBase && llmForm.model === 'fake-model' && /sk-•+7890/.test(llmForm.hint) && !llmForm.hint.includes('1234567890'), JSON.stringify(llmForm))
  await page.clickWhere((doc) => doc.getElementById('llm-test'), { inApp: false })
  const testStatus = await page.waitFor(() => {
    const s = document.getElementById('llm-status')
    return s.classList.contains('ok') || s.classList.contains('err') ? s.textContent : ''
  }, { timeout: 25000 })
  check('Test connection succeeds against the fake model', /^Connected in \d+ ms/.test(testStatus || ''), testStatus)

  await page.clickWhere((doc) => doc.getElementById('llm-model'), { inApp: false })
  await page.eval(() => document.getElementById('llm-model').select())
  await page.type('fake-model-2')
  await page.clickWhere((doc) => doc.getElementById('llm-save'), { inApp: false })
  const saveStatus = await page.waitFor(() => {
    const s = document.getElementById('llm-status')
    return s.classList.contains('ok') || s.classList.contains('err') ? s.textContent : ''
  }, { timeout: 10000 })
  check('Text model Save reports saved', /^Saved/.test(saveStatus || ''), saveStatus)
  const reloadRowShown = await page.eval(() => !document.getElementById('llm-reload-row').hidden)
  check('Text model Save shows "Reload the studio"', reloadRowShown)
  const diskAfterLlm = JSON.parse(readFileSync(settingsFile, 'utf8'))
  check('Text model change persists in settings.json and keeps the key', diskAfterLlm.llm?.model === 'fake-model-2' && diskAfterLlm.llm?.apiKey === 'sk-fake-key-1234567890' && diskAfterLlm.llm?.baseUrl === llmBase, JSON.stringify({ model: diskAfterLlm.llm?.model, keyKept: diskAfterLlm.llm?.apiKey === 'sk-fake-key-1234567890' }))
  const llmGet = await page.eval(`fetch('${BASE}/settings/llm').then(r => r.json())`)
  check('GET /settings/llm returns the saved model and masks the key', llmGet.model === 'fake-model-2' && llmGet.hasKey === true && !JSON.stringify(llmGet).includes('1234567890'), JSON.stringify(llmGet))

  // API proxy tab
  await page.clickWhere((doc) => doc.getElementById('tab-proxy'), { inApp: false })
  const proxyUrl = await page.eval(() => document.getElementById('proxy-url').textContent)
  check('Proxy tab shows this origin\'s proxy address', proxyUrl === `${origin}${BASE}/proxy`, proxyUrl)
  await page.clickWhere((doc) => doc.getElementById('proxy-target'), { inApp: false })
  await page.eval(() => document.getElementById('proxy-target').select())
  await page.type(llmBase)
  await page.screenshot('04-settings-proxy')
  const framesBefore = page.requests.size
  await page.clickWhere((doc) => doc.getElementById('proxy-save'), { inApp: false })
  const proxyStatus = await page.waitFor(() => {
    const s = document.getElementById('proxy-status')
    return s.classList.contains('ok') || s.classList.contains('err') ? s.textContent : ''
  }, { timeout: 8000 })
  check('Proxy Save reports saved', /^Saved/.test(proxyStatus || ''), proxyStatus)
  await sleep(2500)
  const reloaded = [...page.requests.values()].slice(0).some((r, i) => i >= 0 && r.url.endsWith('/app/index.html') && r.at > Date.now() - 4000)
  check('Proxy Save reloads the studio', reloaded || page.requests.size > framesBefore, reloaded ? 'app/index.html requested again' : 'no reload seen')
  const diskAfterProxy = JSON.parse(readFileSync(settingsFile, 'utf8'))
  check('Proxy target persists in settings.json', diskAfterProxy.proxyTarget === llmBase, diskAfterProxy.proxyTarget)
  // Through the proxy: the request reaches the fake model.
  const before = llmLog.length
  const proxied = await page.eval(`fetch('${BASE}/proxy/chat/completions', { method: 'POST', headers: { 'content-type': 'application/json', authorization: 'Bearer sk-proxy' }, body: JSON.stringify({ model: 'fake-model', stream: false, messages: [{ role: 'user', content: 'Reply with OK' }] }) }).then(async r => ({ status: r.status, text: (await r.text()).slice(0, 200) }))`)
  check('Same-origin proxy forwards to the saved target', proxied.status === 200 && llmLog.length > before, JSON.stringify(proxied))

  // Codex tab: save path, probe, Use Codex CLI
  await page.clickWhere((doc) => doc.getElementById('tab-codex'), { inApp: false })
  await page.clickWhere((doc) => doc.getElementById('codex-bin'), { inApp: false })
  await page.eval(() => document.getElementById('codex-bin').select())
  await page.type(fakeCodex)
  await page.clickWhere((doc) => doc.getElementById('codex-save'), { inApp: false })
  const codexPathStatus = await page.waitFor(() => {
    const s = document.getElementById('codex-path-status')
    return s.classList.contains('ok') || s.classList.contains('err') ? s.textContent : ''
  }, { timeout: 8000 })
  check('Codex path Save reports saved', codexPathStatus === 'Saved.', codexPathStatus)
  const codexProbe = await page.waitFor(() => {
    const s = document.getElementById('codex-status')
    return s.classList.contains('ok') || s.classList.contains('err') ? s.textContent : ''
  }, { timeout: 15000 })
  check('Codex probe uses the saved binary and succeeds', /^✓ Logged in using ChatGPT/.test(codexProbe || '') && (codexProbe || '').includes(fakeCodex), codexProbe)
  const diskAfterCodex = JSON.parse(readFileSync(settingsFile, 'utf8'))
  check('Codex path persists in settings.json', diskAfterCodex.codexBin === fakeCodex, diskAfterCodex.codexBin)
  await page.screenshot('05-settings-codex')
  const useEnabled = await page.eval(() => !document.getElementById('codex-use').disabled)
  check('"Use Codex CLI" is enabled after a good probe', useEnabled)

  // Persistence across a server-side reread: reopen the panel and read the forms back.
  const focusBeforeEsc = await page.eval(() => {
    const a = document.activeElement
    return a ? `${a.tagName.toLowerCase()}${a.id ? '#' + a.id : ''}${a.disabled ? '[disabled]' : ''}` : 'none'
  })
  await page.key('Escape', 'Escape', 27)
  let closed = await page.waitFor(() => document.getElementById('settings').hidden, { timeout: 3000 })
  check('Escape closes the settings panel right after "Save path"', Boolean(closed), `focus was on ${focusBeforeEsc}`)
  if (!closed) {
    await page.clickWhere((doc) => doc.getElementById('codex-bin'), { inApp: false })
    await page.key('Escape', 'Escape', 27)
    closed = await page.waitFor(() => document.getElementById('settings').hidden, { timeout: 3000 })
    check('Escape closes the settings panel with focus inside it', Boolean(closed))
    if (!closed) await page.clickWhere((doc) => doc.getElementById('settings-close'), { inApp: false })
  }
  await page.app((doc, win) => {
    win.eval("parent.postMessage({ type: 'dsh-gipg:open-host-settings' }, '*')")
    return true
  })
  const reopened = await page.waitFor(() => !document.getElementById('settings').hidden, { timeout: 5000 })
  check('postMessage from the iframe opens the settings panel', Boolean(reopened))
  await sleep(1200)
  const persisted = await page.eval(() => ({ codexBin: document.getElementById('codex-bin').value, proxy: document.getElementById('proxy-target').value, model: document.getElementById('llm-model').value }))
  check('Reopened panel shows the saved Codex path, proxy and model', persisted.codexBin === fakeCodex && persisted.proxy === llmBase && persisted.model === 'fake-model-2', JSON.stringify(persisted))
  const staleStatus = await page.eval(() => ({
    lines: ['llm-status', 'codex-path-status', 'proxy-status', 'backup-status', 'about-status'].map((id) => [id, document.getElementById(id).textContent]).filter(([, text]) => text),
    reloadRow: !document.getElementById('llm-reload-row').hidden,
  }))
  check('Reopened panel shows no status lines from the last visit', staleStatus.lines.length === 0 && !staleStatus.reloadRow, JSON.stringify(staleStatus))
  // A message from the shell itself (not the iframe) must not open it.
  await page.clickWhere((doc) => doc.getElementById('settings-close'), { inApp: false })
  await page.waitFor(() => document.getElementById('settings').hidden, { timeout: 3000 })
  await page.eval(`window.postMessage({ type: 'dsh-gipg:open-host-settings' }, '*')`)
  await sleep(400)
  const openedBySelf = await page.eval(() => !document.getElementById('settings').hidden)
  check('A message not from the studio frame is ignored', !openedBySelf)

  // Codex link import, like the plugin's setupCodex
  const profilesBefore = await page.app((doc, win) => {
    const raw = win.localStorage.getItem('gpt-image-playground')
    const s = raw ? JSON.parse(raw).state?.settings : null
    return (s?.profiles || []).map((p) => ({ id: p.id, name: p.name, baseUrl: p.baseUrl, codexCli: p.codexCli, apiMode: p.apiMode, model: p.model, hasKey: Boolean(p.apiKey) }))
  })
  await page.app((doc, win) => {
    win.eval("parent.postMessage({ type: 'dsh-gipg:open-host-settings' }, '*')")
    return true
  })
  await page.waitFor(() => !document.getElementById('settings').hidden, { timeout: 5000 })
  await page.clickWhere((doc) => doc.getElementById('tab-codex'), { inApp: false })
  await page.waitFor(() => !document.getElementById('codex-use').disabled, { timeout: 15000 })
  await page.clickWhere((doc) => doc.getElementById('codex-use'), { inApp: false })
  await sleep(500)
  const frameSrc = await page.eval(() => document.getElementById('studio').getAttribute('src'))
  const params = new URL(frameSrc, origin).searchParams
  check('Use Codex CLI loads the studio with the plugin\'s link-import parameters', params.get('profileName') === 'Codex CLI (ChatGPT)' && params.get('apiUrl') === `${origin}${BASE}/codex/v1` && params.get('apiMode') === 'images' && params.get('model') === 'gpt-image-2' && params.get('codexCli') === 'true' && params.get('streamImages') === 'false' && (params.get('apiKey') || '').startsWith('gipg-codex-'), frameSrc.replace(/apiKey=[^&]+/, 'apiKey=<token>'))
  const toast = await page.eval(() => document.getElementById('toasts').textContent)
  // The studio's agent setup already made the Codex profile, so the import just selects it (no dialog).
  const codexKnown = profilesBefore.some((p) => p.codexCli === true && p.baseUrl === `${origin}${BASE}/codex/v1` && p.apiMode === 'images' && p.model === 'gpt-image-2' && p.hasKey)
  check(
    codexKnown ? 'Shell says the existing Codex profile is now used (no "Confirm the import")' : 'Shell shows the "Confirm the import" notice',
    codexKnown ? /is ready/.test(toast) && !/Confirm the import/.test(toast) : /Confirm the import/.test(toast),
    toast,
  )
  await page.waitFor(() => {
    const d = document.getElementById('studio').contentDocument
    return d && d.readyState === 'complete' && d.querySelector('[aria-label="Profile"]')
  }, { timeout: 20000 })
  await sleep(2500)
  await page.screenshot('06-codex-import-confirm')
  const dialog = await page.app((doc) => {
    const importBtn = Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Import' && b.getClientRects().length)
    const box = importBtn ? importBtn.parentElement.parentElement : null
    return { open: Boolean(importBtn), text: box ? (box.textContent || '').replace(/\s+/g, ' ').slice(0, 400) : '', buttons: importBtn ? ['Import'] : [] }
  })
  note(`After "Use Codex CLI" with a Codex profile already present, confirm dialog shown: ${dialog.open} ${dialog.open ? JSON.stringify(dialog) : ''}`)
  if (dialog.open) {
    const confirmLabel = 'Import'
    await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Import' && b.getClientRects().length))
    await sleep(1500)
    note(`Codex import dialog confirmed with "${confirmLabel}"`)
  }
  const toastsInApp = await page.app((doc) => Array.from(doc.querySelectorAll('[role="status"], [role="alert"], .toast, [class*="toast"]')).map((t) => (t.textContent || '').trim()).filter(Boolean).slice(0, 5))
  note(`Studio notices after the import: ${JSON.stringify(toastsInApp)}`)
  const profilesAfter = await page.app((doc, win) => {
    const raw = win.localStorage.getItem('gpt-image-playground')
    const s = raw ? JSON.parse(raw).state?.settings : null
    return { active: s?.activeProfileId, profiles: (s?.profiles || []).map((p) => ({ id: p.id, name: p.name, baseUrl: p.baseUrl, codexCli: p.codexCli, apiMode: p.apiMode, model: p.model, streamImages: p.streamImages, hasKey: Boolean(p.apiKey) })) }
  })
  const codexProfiles = profilesAfter.profiles.filter((p) => p.name === 'Codex CLI (ChatGPT)')
  const goodCodex = codexProfiles.find((p) => p.baseUrl === `${origin}${BASE}/codex/v1` && p.codexCli === true && p.apiMode === 'images' && p.model === 'gpt-image-2' && p.hasKey)
  check('Studio has a "Codex CLI (ChatGPT)" profile on the bridge', Boolean(goodCodex), JSON.stringify(codexProfiles))
  check('Exactly one "Codex CLI (ChatGPT)" profile after the import', codexProfiles.length === 1, `${codexProfiles.length} profiles (before import: ${JSON.stringify(profilesBefore.filter((p) => p.name === 'Codex CLI (ChatGPT)').map((p) => p.id))}; after: ${JSON.stringify(codexProfiles.map((p) => p.id))})`)
  const urlAfter = await page.app((doc, win) => win.location.search)
  check('Link-import parameters are removed from the studio URL afterwards', !/apiKey=/.test(urlAfter), urlAfter.replace(/apiKey=[^&]+/, 'apiKey=<token>'))
  const textProfile = profilesAfter.profiles.find((p) => p.id === 'dsh-agent-chat')
  check('Agent chat profile points at the text-model bridge', textProfile && textProfile.baseUrl === `${origin}${BASE}/dsh-llm/v1` && /Text model/.test(textProfile.name) && textProfile.hasKey, JSON.stringify(textProfile))

  // Start page "Connect" for Codex (shown only when no Codex profile exists).
  const connect = await page.app((doc) => {
    const b = Array.from(doc.querySelectorAll('button')).find((x) => (x.textContent || '').trim() === 'Connect' && x.getClientRects().length)
    return Boolean(b)
  })
  note(`Start page Codex "Connect" button visible: ${connect}`)

  // 5. Enhance through the UI
  const promptBox = (doc) => Array.from(doc.querySelectorAll('[contenteditable="true"], textarea')).find((t) => t.getClientRects().length && !t.closest('[role="dialog"]'))
  const focused = await page.clickWhere(promptBox)
  check('Composer prompt box found', Boolean(focused), JSON.stringify(focused))
  await page.type('a fox in the snow')
  const typed = await page.app((doc) => {
    const el = Array.from(doc.querySelectorAll('[contenteditable="true"], textarea')).find((t) => t.getClientRects().length)
    return el ? (el.value ?? el.textContent) : ''
  })
  check('Typing reaches the composer', /fox in the snow/.test(typed || ''), typed)
  const assistBtn = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('[aria-label="Assist"]')).find((b) => b.getClientRects().length))
  check('Assist chip found and opened', Boolean(assistBtn))
  await sleep(500)
  await page.screenshot('07-assist-menu')
  const llmBefore = llmLog.length
  const enhanceRow = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('[role="menu"] button, [role="menuitem"]')).find((b) => (b.textContent || '').includes('Enhance') && b.getClientRects().length))
  check('Enhance menu row clicked', Boolean(enhanceRow), enhanceRow?.text)
  const enhanced = await page.waitFor((doc) => {
    const use = Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Use this prompt' && b.getClientRects().length)
    if (!use) return ''
    let box = use
    for (let i = 0; i < 6 && box && !/Enhanced/.test(box.textContent || ''); i++) box = box.parentElement
    return box ? (box.textContent || '').replace(/\s+/g, ' ') : ''
  }, { inApp: true, timeout: 30000 })
  check('Enhance panel shows the fake model\'s rewrite', /golden hour, soft rim light, shallow depth of field/.test(enhanced || '') && /added light/.test(enhanced || ''), (enhanced || 'no Enhanced panel').slice(0, 300))
  const assistPosts = [...page.requests.values()].filter((r) => r.url.endsWith('/api/assist') && r.method === 'POST')
  check('POST /api/assist answered 200', assistPosts.length > 0 && assistPosts.every((r) => r.status === 200), assistPosts.map((r) => r.status).join(','))
  const streamed = llmLog.slice(llmBefore).filter((l) => l.stream === true)
  check('Enhance reached the fake model with stream:true and the saved key', streamed.length > 0 && streamed.every((l) => l.auth === 'Bearer sk-fake-key-1234567890' && l.model === 'fake-model-2'), JSON.stringify(llmLog.slice(llmBefore).map((l) => ({ url: l.url, stream: l.stream, model: l.model, auth: l.auth ? 'Bearer …' : '' }))))
  await page.screenshot('08-enhance-result')
  const used = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => /^Use this prompt$/i.test((b.textContent || '').trim()) && b.getClientRects().length))
  if (used) {
    await sleep(700)
    const prompt = await page.app((doc) => Array.from(doc.querySelectorAll('[contenteditable="true"], textarea')).filter((t) => t.getClientRects().length).map((t) => t.value ?? t.textContent))
    check('Using the enhanced prompt puts it in the composer', prompt.some((v) => v.trim() === ENHANCED), JSON.stringify(prompt).slice(0, 200))
  } else {
    note('No "Use" button found on the Enhance panel')
  }
  // Same tool straight from the page (API).
  const apiEnhance = await page.eval(`fetch('${BASE}/api/assist', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ action: 'enhance', prompt: 'a cat', options: { level: 'polish' } }) }).then(async r => ({ status: r.status, body: await r.json() }))`)
  check('POST /api/assist enhance from the page returns the rewrite', apiEnhance.status === 200 && apiEnhance.body.text === ENHANCED && apiEnhance.body.level === 'polish', JSON.stringify(apiEnhance).slice(0, 300))

  // 6a. An image job through an OpenAI-compatible API profile (like OpenRouter), with
  // the Tauri globals present in the iframe (Windows). The request must leave the page
  // as an ordinary fetch and the result must land in the studio.
  const tauriBefore = await page.app((doc, win) => [...(win.__tauriInvokes || [])])
  check('Studio iframe makes no Tauri command calls (Windows emulation)', tauriBefore.length === 0, JSON.stringify(tauriBefore))
  const shellInvokes = await page.eval('[...(window.__tauriInvokes || [])]')
  check('Shell page makes no Tauri command calls', shellInvokes.length === 0, JSON.stringify(shellInvokes))
  const profileSet = await page.app((doc, win, base) => {
    const raw = win.localStorage.getItem('gpt-image-playground')
    const state = raw ? JSON.parse(raw) : null
    const s = state?.state?.settings
    const template = s?.profiles?.find((p) => !p.codexCli) || s?.profiles?.[0]
    if (!template) return { error: 'no profile to copy', profiles: s?.profiles?.length }
    const profile = { ...template, id: 'e2e-fake-images', name: 'Fake images', baseUrl: base, apiKey: 'sk-img-fake-0987654321', codexCli: false, apiMode: 'images', model: 'gpt-image-2', streamImages: false }
    s.profiles = [...s.profiles.filter((p) => p.id !== profile.id), profile]
    s.activeProfileId = profile.id
    win.localStorage.setItem('gpt-image-playground', JSON.stringify(state))
    win.location.reload()
    return { ok: true, copiedFrom: template.name }
  }, llmBase)
  check('Test image profile added to the studio settings', profileSet.ok === true, JSON.stringify(profileSet))
  await sleep(1500)
  await page.waitFor((doc) => doc.readyState === 'complete' && doc.querySelector('[aria-label="Profile"]'), { inApp: true, timeout: 30000 })
  await sleep(2500)
  const activeProfile = await page.app((doc, win) => JSON.parse(win.localStorage.getItem('gpt-image-playground') || '{}').state?.settings?.activeProfileId)
  check('Studio keeps the test image profile active after reload', activeProfile === 'e2e-fake-images', activeProfile)
  const imagesBefore = imageLog.length
  fakeDeepSeek.total = 109.25 // the text model spent ¥0.75 (titles, Enhance, ...)
  const box2 = await page.clickWhere(promptBox)
  if (box2) {
    await page.app((doc) => {
      const el = Array.from(doc.querySelectorAll('[contenteditable="true"], textarea')).find((t) => t.getClientRects().length && !t.closest('[role="dialog"]'))
      if (el && 'value' in el && el.value) el.select()
    })
    await page.type('a lighthouse at dusk')
  }
  const generateBtn = (doc) => Array.from(doc.querySelectorAll('button')).find((b) => b.getClientRects().length && !b.disabled && /^Generate( image)?$/i.test((b.getAttribute('aria-label') || b.getAttribute('title') || b.textContent || '').trim()))
  const genClick = await page.clickWhere(generateBtn)
  check('Generate button found and clicked', Boolean(genClick), JSON.stringify(genClick))
  const deadline = Date.now() + 30000
  while (imageLog.length === imagesBefore && Date.now() < deadline) await sleep(250)
  const imgReq = imageLog[imagesBefore]
  check('Image request reached the image API from the page, with the profile key', Boolean(imgReq) && imgReq.auth === 'Bearer sk-img-fake-0987654321' && imgReq.model === 'gpt-image-2', JSON.stringify(imgReq ? { ...imgReq, auth: imgReq.auth ? 'Bearer …' + imgReq.auth.slice(-4) : '' } : { reached: false }))
  const shown = await page.waitFor((doc) => Array.from(doc.querySelectorAll('img')).some((i) => /^(blob:|data:image)/.test(i.currentSrc || i.src) && i.naturalWidth === 8 && i.getClientRects().length), { inApp: true, timeout: 20000 })
  check('Generated image shows up in the studio', Boolean(shown))
  await page.screenshot('09-image-job-done')
  // 6b. Cost tracking: the image's reported cost, DeepSeek spending from balance drops,
  // the Spending window and the low-balance warning.
  const costRow = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('img')).find((i) => /^(blob:|data:image)/.test(i.currentSrc || i.src) && i.naturalWidth === 8 && i.getClientRects().length))
  if (costRow) {
    await page.waitFor((doc) => Array.from(doc.querySelectorAll('button, [role="tab"]')).some((b) => (b.textContent || '').trim() === 'Details' && b.getClientRects().length), { inApp: true, timeout: 8000 })
    await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button, [role="tab"]')).find((b) => (b.textContent || '').trim() === 'Details' && b.getClientRects().length))
  }
  const costText = costRow ? await page.waitFor((doc) => {
    const label = Array.from(doc.querySelectorAll('*')).find((el) => el.children.length === 0 && (el.textContent || '').trim() === 'Cost' && el.getClientRects().length)
    return label ? (label.parentElement?.textContent || '').replace(/\s+/g, ' ').trim() : null
  }, { inApp: true, timeout: 8000 }) : null
  check('Image details show the cost the image API reported', /Cost\s*\$0\.064 · Fake images/.test(costText || ''), costText || 'no Cost row (or details did not open)')
  await page.screenshot('09b-image-cost')
  await page.key('Escape')
  await sleep(500)
  // The studio checks the balance a few seconds after an image finishes; that reading is the drop.
  const dropSeen = await page.waitFor(() => fetch('/plugins/dsh-gpt-image-playground/settings/llm/spending').then((r) => r.json()).then((b) => b.snapshots?.some((s) => s.total === 109.25) || null), { timeout: 20000 })
  const spendApi = await page.eval(`fetch('${BASE}/settings/llm/spending').then(async r => ({ status: r.status, body: await r.json() }))`)
  const totals = (spendApi.body.snapshots || []).map((s) => s.total)
  check('GET /settings/llm/spending keeps balance snapshots (110 then 109.25), one account, no key', Boolean(dropSeen) && spendApi.body.supported === true && totals[0] === 110 && totals.at(-1) === 109.25 && new Set(spendApi.body.snapshots.map((s) => s.account)).size === 1 && !JSON.stringify(spendApi.body).includes('sk-fake'), JSON.stringify(spendApi).slice(0, 400))
  const connections = (doc) => Array.from(doc.querySelectorAll('button')).find((b) => /^Connections/.test((b.textContent || '').trim()) && b.getClientRects().length)
  await page.clickWhere(connections)
  const spentLine = await page.waitFor((doc) => Array.from(doc.querySelectorAll('p')).map((p) => p.textContent || '').find((t) => /^Spent today/.test(t) && t.includes('¥0.75')) || null, { inApp: true, timeout: 15000 })
  check('Connections popover shows DeepSeek spent today (¥0.75)', /Spent today ¥0\.75 · 7 days ¥0\.75/.test(spentLine || ''), spentLine || 'no line')
  const openSpending = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Spending…' && b.getClientRects().length))
  check('"Spending…" opens the Spending window', Boolean(openSpending) && Boolean(await page.waitFor((doc) => Boolean(doc.querySelector('[role="dialog"][aria-label="Spending"]')), { inApp: true, timeout: 5000 })))
  const table = await page.app((doc) => Array.from(doc.querySelectorAll('[role="dialog"][aria-label="Spending"] tr')).map((tr) => Array.from(tr.children).map((c) => (c.textContent || '').trim())))
  const row = (name) => table.find((r) => r[0] === name) || []
  check('Spending window: DeepSeek today / 7 days / 30 days = ¥0.75', row('DeepSeek (text model)').slice(1).join('|') === '¥0.75|¥0.75|¥0.75', JSON.stringify(table))
  check('Spending window: the paid image counts ($0.064 today)', row('Other image APIs')[1] === '$0.064', JSON.stringify(table))
  const recent = await page.app((doc) => (doc.querySelector('[role="dialog"][aria-label="Spending"]')?.textContent || '').includes('Recent paid images') && (doc.querySelector('[role="dialog"][aria-label="Spending"] li')?.textContent || ''))
  check('Spending window lists the paid image under "Recent paid images"', /\$0\.064/.test(recent || ''), recent || 'none')
  const bars = await page.app((doc) => Array.from(doc.querySelectorAll('[role="dialog"][aria-label="Spending"] [role="img"]')).map((c) => c.children.length ? Array.from(c.querySelectorAll('[title]')).length : 0))
  check('Spending window draws 30-day charts', bars.length >= 2 && bars.every((n) => n === 30), JSON.stringify(bars))
  await page.screenshot('09c-spending-window')
  // Low balance: warn below ¥200 -> one toast now.
  await page.clickWhere((doc) => doc.getElementById('spending-threshold-deepseek'))
  await page.type('200')
  await page.key('Enter', 'Enter', 13)
  const lowToast = await page.waitFor((doc) => (doc.body.textContent || '').includes('DeepSeek balance is low: ¥109.25 left') || null, { inApp: true, timeout: 8000 })
  check('Low-balance warning shows once the DeepSeek balance is below the limit', Boolean(lowToast))
  const saved = await page.app((doc, win) => JSON.parse(win.localStorage.getItem('studio-spending-v1') || '{}').state?.thresholds?.deepseek)
  check('The DeepSeek warning limit is saved', saved === 200, JSON.stringify(saved))
  await page.screenshot('09d-low-balance')
  await page.key('Escape')
  await sleep(400)
  const spendingClosed = await page.app((doc) => !doc.querySelector('[role="dialog"][aria-label="Spending"]'))
  check('Escape closes the Spending window', spendingClosed)
  const tauriAfter = await page.app((doc, win) => [...(win.__tauriInvokes || [])])
  check('Still no Tauri command calls after the image job', tauriAfter.length === 0, JSON.stringify(tauriAfter))

  // 6. layout + dark mode
  async function layout(tag) {
    const shell = await page.eval(() => {
      const f = document.getElementById('studio').getBoundingClientRect()
      return { vw: innerWidth, vh: innerHeight, sw: document.documentElement.scrollWidth, sh: document.documentElement.scrollHeight, frame: { x: f.left, y: f.top, w: f.width, h: f.height }, bodyBg: getComputedStyle(document.body).backgroundColor, theme: document.documentElement.dataset.theme || '' }
    })
    const app = await page.app((doc, win) => {
      const vw = win.innerWidth
      const vh = win.innerHeight
      const over = []
      for (const el of doc.querySelectorAll('body *')) {
        const r = el.getBoundingClientRect()
        if (!r.width || !r.height) continue
        const cs = win.getComputedStyle(el)
        if (cs.visibility === 'hidden' || cs.display === 'none' || Number(cs.opacity) === 0) continue
        if (r.right > vw + 1 || r.left < -1) {
          // ignore things clipped by a scrolling/overflow-hidden ancestor
          let p = el.parentElement
          let clipped = false
          while (p && p !== doc.body) {
            const pcs = win.getComputedStyle(p)
            if (/(hidden|auto|scroll|clip)/.test(pcs.overflowX)) {
              const pr = p.getBoundingClientRect()
              if (pr.right <= vw + 1 && pr.left >= -1) clipped = true
              break
            }
            p = p.parentElement
          }
          if (!clipped) over.push({ tag: el.tagName.toLowerCase(), cls: String(el.className).slice(0, 60), text: (el.textContent || '').trim().slice(0, 40), left: Math.round(r.left), right: Math.round(r.right) })
        }
      }
      return { vw, vh, sw: doc.documentElement.scrollWidth, dark: doc.documentElement.classList.contains('dark'), bg: win.getComputedStyle(doc.body).backgroundColor, overflow: over.slice(0, 15), overflowCount: over.length }
    })
    return { tag, shell, app }
  }
  const layouts = []
  for (const [w, h] of [[1440, 900], [1024, 700]]) {
    await page.viewport(w, h)
    await sleep(800)
    const l = await layout(`${w}x${h}`)
    layouts.push(l)
    check(`Layout ${w}x${h}: shell has no scroll and the frame fills the window`, l.shell.sw <= l.shell.vw && l.shell.sh <= l.shell.vh && Math.round(l.shell.frame.w) === w && Math.round(l.shell.frame.h) === h, JSON.stringify(l.shell))
    check(`Layout ${w}x${h}: studio has no horizontal overflow`, l.app.sw <= l.app.vw && l.app.overflowCount === 0, JSON.stringify({ sw: l.app.sw, vw: l.app.vw, overflow: l.app.overflow }))
    await page.screenshot(`09-light-${w}x${h}`)
    await page.app((doc, win) => {
      win.eval("parent.postMessage({ type: 'dsh-gipg:open-host-settings' }, '*')")
      return true
    })
    await page.waitFor(() => !document.getElementById('settings').hidden, { timeout: 5000 })
    await page.clickWhere((doc) => doc.getElementById('tab-llm'), { inApp: false })
    await sleep(500)
    const panelBox = await page.eval(() => {
      const r = document.getElementById('settings').getBoundingClientRect()
      const body = document.querySelector('#settings .panel-body') || document.getElementById('settings')
      return { x: r.left, y: r.top, w: r.width, h: r.height, vw: innerWidth, vh: innerHeight, scrollable: body.scrollHeight > body.clientHeight }
    })
    check(`Layout ${w}x${h}: settings panel fits the window`, panelBox.x >= 0 && panelBox.y >= 0 && panelBox.x + panelBox.w <= panelBox.vw && panelBox.y + panelBox.h <= panelBox.vh, JSON.stringify(panelBox))
    const llmActions = await page.eval(() => {
      const sections = document.querySelector('#settings .sections')
      sections.scrollTop = 0
      const view = sections.getBoundingClientRect()
      const hasKey = !document.getElementById('llm-clear-row').hidden
      const boxes = ['llm-save', 'llm-test'].map((id) => {
        const r = document.getElementById(id).getBoundingClientRect()
        return { id, top: Math.round(r.top), bottom: Math.round(r.bottom), visible: r.top >= view.top && r.bottom <= view.bottom }
      })
      return { hasKey, view: { top: Math.round(view.top), bottom: Math.round(view.bottom) }, boxes }
    })
    check(`Layout ${w}x${h}: Text model Save and Test connection are in view without scrolling (key saved)`, llmActions.hasKey && llmActions.boxes.every((b) => b.visible), JSON.stringify(llmActions))
    await page.screenshot(`10-settings-light-${w}x${h}`)
    await page.key('Escape', 'Escape', 27)
  }

  // Dark mode
  await page.colorScheme('dark')
  await page.viewport(1440, 900)
  await sleep(1200)
  const dark = await layout('dark-1440x900')
  layouts.push(dark)
  check('Dark mode: studio switches to dark (html.dark)', dark.app.dark, JSON.stringify({ appBg: dark.app.bg }))
  check('Dark mode: shell follows (data-theme=dark)', dark.shell.theme === 'dark', JSON.stringify({ theme: dark.shell.theme, bodyBg: dark.shell.bodyBg }))
  await page.screenshot('11-dark-1440x900')
  await page.app((doc, win) => {
    win.eval("parent.postMessage({ type: 'dsh-gipg:open-host-settings' }, '*')")
    return true
  })
  await page.waitFor(() => !document.getElementById('settings').hidden, { timeout: 5000 })
  await sleep(600)
  const darkPanel = await page.eval(() => {
    const p = document.getElementById('settings')
    const cs = getComputedStyle(p)
    const input = getComputedStyle(document.getElementById('llm-base'))
    const label = getComputedStyle(document.querySelector('#sec-llm label'))
    return { panelBg: cs.backgroundColor, panelColor: cs.color, inputBg: input.backgroundColor, inputColor: input.color, labelColor: label.color, scrim: getComputedStyle(document.getElementById('scrim')).backgroundColor }
  })
  const lum = (rgb) => {
    const m = String(rgb).match(/[\d.]+/g)
    if (!m) return 1
    const [r, g, b] = m.map(Number)
    return (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255
  }
  check('Dark mode: settings panel is dark with light text', lum(darkPanel.panelBg) < 0.3 && lum(darkPanel.panelColor) > 0.6 && lum(darkPanel.inputColor) > 0.6, JSON.stringify(darkPanel))
  await page.screenshot('12-settings-dark-1440x900')
  await page.clickWhere((doc) => doc.getElementById('tab-codex'), { inApp: false })
  await sleep(400)
  await page.screenshot('13-settings-codex-dark')
  await page.key('Escape', 'Escape', 27)
  await page.viewport(1024, 700)
  await sleep(800)
  await page.screenshot('14-dark-1024x700')
  await page.colorScheme('light')

  // 7. First run without a text model: the start page "Connect" for Codex and the import confirm.
  const phaseB = await connectFlow({ cdp, work, fakeCodex })
  const pages = [page, ...(phaseB ? [phaseB.page] : [])]

  // 7b. Updating the app: the new build must run on the first launch after the update.
  await upgradeFlow({ cdp, work, label: 'windows', tauri: true })
  await upgradeFlow({ cdp, work, label: 'macos', tauri: false })

  // 8. console errors and failed requests, both frames, both runs
  const allConsole = pages.flatMap((p) => p.console.map((c) => ({ ...c, run: p.label })))
  const allRequests = pages.flatMap((p) => [...p.requests.values()].map((r) => ({ ...r, run: p.label, frame: p.frameLabel(r.frameId) })))
  const errors = allConsole.filter((c) => ['error', 'uncaught', 'assert'].includes(c.level))
  const warnings = allConsole.filter((c) => c.level === 'warning')
  const failed = allRequests.filter((r) => (r.failed && !r.canceled) || r.status >= 400)
  const canceled = allRequests.filter((r) => r.canceled)
  const shellErrors = errors.filter((e) => e.frame === 'shell')
  const appErrors = errors.filter((e) => e.frame !== 'shell')
  check('No console errors or uncaught exceptions in the shell frame', shellErrors.length === 0, JSON.stringify(shellErrors).slice(0, 1500))
  check('No console errors or uncaught exceptions in the app frame', appErrors.length === 0, JSON.stringify(appErrors).slice(0, 1500))
  const fullscreenWarnings = warnings.filter((w) => /allowfullscreen/i.test(w.text))
  check('No "allowfullscreen" console warning from the shell iframe', fullscreenWarnings.length === 0, JSON.stringify(fullscreenWarnings).slice(0, 400))
  const fullscreenEnabled = await page.app((doc) => doc.fullscreenEnabled === true)
  check('Studio iframe may still use element fullscreen', fullscreenEnabled)
  check('No failed network requests', failed.length === 0, JSON.stringify(failed.map((r) => ({ run: r.run, url: r.url, status: r.status, failed: r.failed, frame: r.frame }))).slice(0, 1500))

  const report = {
    origin,
    fakeLlm: llmBase,
    results,
    notes: problems,
    screenshots,
    consoleErrors: errors,
    consoleWarnings: warnings,
    failedRequests: failed.map((r) => ({ run: r.run, url: r.url, method: r.method, status: r.status, failed: r.failed, blocked: r.blocked, frame: r.frame })),
    canceledRequests: canceled.map((r) => ({ run: r.run, url: r.url, method: r.method, frame: r.frame })),
    apiCalls: allRequests.filter((r) => r.url.includes(BASE) && !r.url.includes('/app/')).map((r) => ({ run: r.run, method: r.method, path: new URL(r.url).pathname, status: r.status, failed: r.failed })),
    llmRequests: llmLog.map((l) => ({ url: l.url, stream: l.stream, model: l.model })),
    imageRequests: imageLog.map((l) => ({ url: l.url, model: l.model, prompt: l.prompt })),
    layouts,
  }
  writeFileSync(join(OUT, 'report.json'), JSON.stringify(report, null, 2))
  writeFileSync(join(OUT, 'studio-server.log'), server.log())
  if (phaseB) writeFileSync(join(OUT, 'studio-server-2.log'), phaseB.server.log())

  cdp.close()
  fakeLlm.close()
  return report
}

/**
 * An app update under one origin and one browser profile, like reinstalling
 * Image Studio: the studio first loads the plugin's original build (with the Tauri
 * globals for 'windows', where that build ran its Tauri mode; without them for
 * 'macos', where it registered its offline service worker), then the server
 * switches to app/ and the page is opened again. The new build must be what runs:
 * neither the web view's HTTP cache (assets are cached for a year by name) nor the
 * old service worker may keep serving the old files. Each scenario gets its own
 * server, so its own origin and cache. `UPGRADE_NEW_APP` overrides the new build.
 */
async function upgradeFlow({ cdp, work, label, tauri }) {
  const tag = `[update/${label}]`
  const vendor = process.env.VENDOR_APP || join(ROOT, '../dsh-plugins/dsh-gpt-image-playground/vendor-app')
  const fresh = process.env.UPGRADE_NEW_APP || join(ROOT, 'app')
  if (!existsSync(join(vendor, 'index.html'))) {
    note(`${tag} skipped: no plugin build at ${vendor} (set VENDOR_APP)`)
    return null
  }
  const entry = (dir) => readFileSync(join(dir, 'index.html'), 'utf8').match(/src="(\.\/assets\/index-[^"]+\.js)"/)?.[1]
  const oldSrc = entry(vendor)
  const newSrc = entry(fresh)
  const current = join(work, `app-${label}`)
  const point = (target) => {
    try {
      unlinkSync(current)
    } catch {
      /* first time */
    }
    symlinkSync(target, current, 'dir')
  }
  point(vendor)
  const dataDir = join(work, `data-update-${label}`)
  const backupDir = join(work, `backups-update-${label}`)
  mkdirSync(dataDir, { recursive: true })
  mkdirSync(backupDir, { recursive: true })
  const server = await startStudioServer(dataDir, backupDir, { STUDIO_APP_DIR: current })
  const { browserContextId } = await cdp.send('Target.createBrowserContext')
  const page = await newPage(cdp, `update-${label}`, browserContextId, { tauri })
  await page.viewport(1280, 800)
  const running = () => page.app((doc, win) => ({
    src: doc.querySelector('script[type="module"][src]')?.getAttribute('src') || '',
    ready: doc.readyState === 'complete' && Boolean(doc.querySelector('#root')?.children.length),
    invokes: [...(win.__tauriInvokes || [])].length,
  }))

  await page.navigate(server.launchUrl, 20000)
  const before = await page.waitFor(async () => {
    const d = document.getElementById('studio')?.contentDocument
    return Boolean(d && d.readyState === 'complete' && d.querySelector('#root')?.children.length)
  }, { timeout: 30000 })
  await sleep(4000)
  const old = await running().catch((error) => ({ error: error.message }))
  check(`${tag} the old build runs first`, Boolean(before) && old.src === oldSrc && (tauri ? old.invokes > 0 : true), JSON.stringify({ ...old, oldSrc }))
  if (!tauri) {
    // Let the old worker take control and fill its cache, then load once through it.
    const controlled = await page.waitFor((doc, win) => Boolean(win.navigator.serviceWorker?.controller), { inApp: true, timeout: 15000 })
    await page.app((doc, win) => win.location.reload())
    await sleep(3000)
    const viaWorker = await page.app((doc, win) => Boolean(win.navigator.serviceWorker?.controller))
    check(`${tag} the old build's service worker controls the studio`, Boolean(controlled) && viaWorker)
  }

  point(fresh)
  await page.navigate(`${server.origin}/`, 20000)
  const after = await page.waitFor(async (want) => {
    const d = document.getElementById('studio')?.contentDocument
    const src = d?.querySelector('script[type="module"][src]')?.getAttribute('src')
    return src === want && d.readyState === 'complete' && Boolean(d.querySelector('#root')?.children.length) ? src : null
  }, { timeout: 30000, params: [newSrc] })
  const now = await running().catch((error) => ({ error: error.message }))
  check(`${tag} the new build runs on the first launch after the update`, after === newSrc, JSON.stringify({ ...now, newSrc }))
  if (tauri) {
    await sleep(3000)
    const invokes = await page.app((doc, win) => [...(win.__tauriInvokes || [])])
    check(`${tag} no Tauri command calls after the update`, invokes.length === 0, JSON.stringify(invokes).slice(0, 300))
  } else {
    const gone = await page.waitFor(async (doc, win) => {
      const workers = await win.navigator.serviceWorker.getRegistrations()
      const keys = await win.caches.keys()
      return workers.length === 0 && keys.length === 0 ? 'gone' : null
    }, { inApp: true, timeout: 15000 })
    const left = await page.app(async (doc, win) => ({ workers: (await win.navigator.serviceWorker.getRegistrations()).length, caches: await win.caches.keys() }))
    check(`${tag} the old service worker and its caches are removed`, gone === 'gone', JSON.stringify(left))
  }
  await page.screenshot(`30-update-${label}`)
  writeFileSync(join(OUT, `studio-server-update-${label}.log`), server.log())
  return { page, server }
}

/**
 * A second server with NO text model (fresh data folder, fresh browser
 * profile), so the studio has no Codex profile yet: the start page offers
 * "Connect" for Codex CLI, which opens the host settings; "Use Codex CLI"
 * then link-imports the profile after the studio asks to confirm.
 * Its own browser context: cookies ignore the port, so a second server on
 * 127.0.0.1 would otherwise overwrite the first one's studio_session cookie.
 */
async function connectFlow({ cdp, work, fakeCodex }) {
  const dataDir = join(work, 'data-nollm')
  const backupDir = join(work, 'backups-nollm')
  mkdirSync(dataDir, { recursive: true })
  mkdirSync(backupDir, { recursive: true })
  writeFileSync(join(dataDir, 'settings.json'), JSON.stringify({ codexBin: fakeCodex }, null, 2))
  const server = await startStudioServer(dataDir, backupDir)
  const { browserContextId } = await cdp.send('Target.createBrowserContext')
  const page = await newPage(cdp, 'no-text-model', browserContextId)
  await page.viewport(1440, 900)
  await page.colorScheme('light')
  await page.navigate(server.launchUrl, 20000)
  const ready = await page.waitFor(() => {
    const d = document.getElementById('studio')?.contentDocument
    return Boolean(d && d.querySelector('[aria-label="Profile"]'))
  }, { timeout: 30000 })
  check('[no text model] studio renders', Boolean(ready))
  await sleep(4000)
  const assist = await page.eval(`fetch('${BASE}/api/assist').then(r => r.json())`)
  const noBalance = await page.eval(`fetch('${BASE}/settings/llm/balance').then(r => r.json())`)
  check('[no text model] GET /settings/llm/balance says unsupported', noBalance.supported === false, JSON.stringify(noBalance))
  check('[no text model] GET /api/assist says not configured', assist.available === false && typeof assist.reason === 'string' && !/DeepSeek Harness|DSH/.test(assist.reason), JSON.stringify(assist))
  const setup = await page.app((doc) => (Array.from(doc.querySelectorAll('div')).find((d) => /^(Get set up|All set up)/.test((d.textContent || '').trim()) && d.querySelector('button'))?.textContent || '').replace(/\s+/g, ' ').slice(0, 600))
  check('[no text model] setup list names the text model without DSH wording', /Text model/.test(setup) && !/DeepSeek Harness|DSH model/.test(setup), setup)
  await page.screenshot('20-no-text-model-start')
  const connect = await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Connect' && b.getClientRects().length))
  check('[no text model] start page shows "Connect" for Codex CLI', Boolean(connect))
  if (!connect) return { page, server }
  const opened = await page.waitFor(() => !document.getElementById('settings').hidden, { timeout: 5000 })
  check('[no text model] "Connect" opens the host settings panel', Boolean(opened))
  await sleep(1500)
  const tab = await page.eval(() => document.querySelector('#settings [role="tab"][aria-selected="true"]')?.textContent)
  check('[no text model] "Connect" (Codex) opens the panel on the Codex CLI section', tab === 'Codex CLI', `selected tab: ${tab}`)
  await page.screenshot('21-connect-opens-settings')
  await page.clickWhere((doc) => doc.getElementById('tab-codex'), { inApp: false })
  const enabled = await page.waitFor(() => !document.getElementById('codex-use').disabled, { timeout: 15000 })
  check('[no text model] Codex probe ok, "Use Codex CLI" enabled', Boolean(enabled), await page.eval(() => document.getElementById('codex-status').textContent))
  await page.clickWhere((doc) => doc.getElementById('codex-use'), { inApp: false })
  const connectToast = await page.eval(() => document.getElementById('toasts').textContent)
  check('[no text model] shell asks to confirm the import (no Codex profile yet)', /Confirm the import/.test(connectToast), connectToast)
  await page.waitFor(() => {
    const d = document.getElementById('studio').contentDocument
    return d && d.readyState === 'complete' && d.querySelector('[aria-label="Profile"]')
  }, { timeout: 20000 })
  const dialog = await page.waitFor((doc) => {
    const importBtn = Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Import' && b.getClientRects().length)
    if (!importBtn) return null
    const box = importBtn.parentElement.parentElement
    return { text: (box.textContent || '').replace(/\s+/g, ' ').slice(0, 500), buttons: Array.from(box.querySelectorAll('button')).map((b) => (b.textContent || '').trim()).filter(Boolean) }
  }, { inApp: true, timeout: 10000 })
  check('[no text model] studio asks to confirm the "Codex CLI (ChatGPT)" import', Boolean(dialog), JSON.stringify(dialog))
  await page.screenshot('22-codex-import-confirm')
  if (dialog) {
    await page.clickWhere((doc) => Array.from(doc.querySelectorAll('button')).find((b) => (b.textContent || '').trim() === 'Import' && b.getClientRects().length))
    await sleep(1500)
  }
  const after = await page.app((doc, win) => {
    const raw = win.localStorage.getItem('gpt-image-playground')
    const s = raw ? JSON.parse(raw).state?.settings : null
    return { active: s?.activeProfileId, profiles: (s?.profiles || []).map((p) => ({ id: p.id, name: p.name, baseUrl: p.baseUrl, codexCli: p.codexCli, apiMode: p.apiMode, model: p.model, streamImages: p.streamImages, hasKey: Boolean(p.apiKey) })) }
  })
  const codex = after.profiles.filter((p) => p.name === 'Codex CLI (ChatGPT)')
  const good = codex.length === 1 && codex[0].baseUrl === `${server.origin}${BASE}/codex/v1` && codex[0].codexCli === true && codex[0].apiMode === 'images' && codex[0].model === 'gpt-image-2' && codex[0].streamImages === false && codex[0].hasKey
  check('[no text model] import adds one "Codex CLI (ChatGPT)" profile like the plugin', good, JSON.stringify(after))
  const codexDone = await page.app((doc) => !Array.from(doc.querySelectorAll('button')).some((b) => (b.textContent || '').trim() === 'Connect' && b.getClientRects().length))
  check('[no text model] start page no longer offers "Connect" for Codex', codexDone)
  await page.screenshot('23-after-codex-import')
  return { page, server }
}

let exitCode = 1
try {
  const report = await main()
  const failedChecks = report.results.filter((r) => !r.ok)
  console.log(`\n${report.results.length - failedChecks.length}/${report.results.length} checks passed`)
  console.log(`console errors: ${report.consoleErrors.length}, warnings: ${report.consoleWarnings.length}, failed requests: ${report.failedRequests.length}`)
  for (const e of report.consoleErrors) console.log(`  [${e.run}/${e.frame}] ${e.level}: ${e.text.slice(0, 300)} ${e.url}`)
  for (const r of report.failedRequests) console.log(`  [${r.run}/${r.frame}] ${r.method} ${r.url} -> ${r.status || r.failed}`)
  console.log(`screenshots: ${SHOTS}`)
  console.log(`report: ${join(OUT, 'report.json')}`)
  exitCode = failedChecks.length === 0 ? 0 : 1
} catch (error) {
  console.error('harness error:', error)
  writeFileSync(join(OUT, 'report.json'), JSON.stringify({ error: String(error?.stack || error), results, notes: problems, screenshots }, null, 2))
} finally {
  killAll()
}
process.exit(exitCode)

/**
 * Route parity: runs the HTTP assertions of the plugin's `test-server.mjs`
 * (../dsh-plugins/dsh-gpt-image-playground/test-server.mjs) against the Rust
 * dev server (`studio-server`), plus checks for the desktop-only routes.
 *
 *   node scripts/parity-test.mjs
 *
 * Env:
 *   PARITY_TMPDIR   parent folder for the temporary data (default: os.tmpdir())
 *   PARITY_NO_BUILD skip `cargo build -p studio-server`
 *   PARITY_KEEP     keep the temporary folder
 *
 * Setup mirrors test-server.mjs: a fake `codex` binary, a fake Real-ESRGAN and a
 * fake upstream Images API. The DSH `llm` service is replaced by a fake
 * OpenAI-compatible Chat Completions server (SSE with reasoning_content, text and
 * tool_call deltas, scripted per check through `llmAnswer`), which is what the
 * desktop app's text model talks to. Checks that called JS library functions
 * directly (liftMath, visionRequest, imageSize, installUpscaler, runUpscale,
 * createLimiter, htmlToText, importUrl, isPrivateAddress, responsesToDsh) are
 * skipped: the Rust golden tests cover them.
 *
 * Deliberate differences from the plugin (asserted as the new behaviour):
 *   D1  The text model replaces the DSH model: provider/model come from
 *       settings.llm ({ provider: 'deepseek', model: 'deepseek-test' } here), not
 *       from DSH's agentDefaultModel.
 *   D2  The model request is Chat Completions: system prompt = the `system`
 *       message, `max_tokens`, `reasoning_effort` = first (least) / last (most)
 *       entry of settings.llm.reasoningEfforts, tools as {type:'function',
 *       function:{...}}, tool results as role 'tool' with tool_call_id, replayed
 *       reasoning as `reasoning_content` (DeepSeek preset).
 *   D3  Wording: "DeepSeek ran out of tokens" -> "The text model ran out of
 *       tokens"; "DeepSeek is only available inside DeepSeek Harness" -> NOT_CONFIGURED.
 *   D4  The DSH chat tool (image_studio_generate) is dropped: /api/inbox only
 *       lists what is in chat-images.json (empty by default), so the inbox checks
 *       write that file instead of calling the tool.
 *   D5  A provider error is reported by the provider (an SSE `error` chunk or an
 *       HTTP error), not as a DSH finish { kind: 'error' }.
 */
import { spawn, spawnSync } from 'node:child_process'
import { createServer, request as httpRequest } from 'node:http'
import { realpathSync, statSync } from 'node:fs'
import { chmod, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..')
const ROUTE_PREFIX = '/plugins/dsh-gpt-image-playground/api'
const APP_ROUTE = '/plugins/dsh-gpt-image-playground/app'
const PROXY_ROUTE = '/plugins/dsh-gpt-image-playground/proxy'
const SETTINGS_ROUTE = '/plugins/dsh-gpt-image-playground/settings'
const CODEX_ROUTE = '/plugins/dsh-gpt-image-playground/codex'
const CHAT_ROUTE = '/plugins/dsh-gpt-image-playground/dsh-llm'
const IMAGE_PLACEHOLDER = '[image attached; this text model cannot see image pixels, use the ref ids and prompts next to it]'
const NOT_CONFIGURED = 'No text model is set up yet: open your avatar menu (top right) → Settings… → Text model, and add a provider and API key'
const LLM_KEY = 'sk-llm-test-abcdef'
const decodeReasoning = (value) => (typeof value === 'string' && value.startsWith('dsh-reasoning:') ? Buffer.from(value.slice(14), 'base64').toString('utf8') : '')

// --- build ------------------------------------------------------------------
const cargoEnv = { ...process.env, PATH: `${process.env.HOME}/.cargo/bin:${process.env.PATH}` }
if (!process.env.PARITY_NO_BUILD) {
  console.log('building studio-server')
  const built = spawnSync('cargo', ['build', '-p', 'studio-server'], { cwd: ROOT, env: cargoEnv, stdio: ['ignore', 'inherit', 'inherit'] })
  if (built.status !== 0) {
    console.error('cargo build failed')
    process.exit(2)
  }
}
const targetDir = process.env.CARGO_TARGET_DIR ?? join(ROOT, 'target')
const serverBin = join(targetDir, 'debug', process.platform === 'win32' ? 'studio-server.exe' : 'studio-server')

// --- fakes (same as test-server.mjs) ---------------------------------------
// A 1x1 transparent PNG.
const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==', 'base64')
const listen = (server) => new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)))
const servers = []

const upstream = createServer((req, res) => {
  let body = ''
  req.on('data', (chunk) => (body += chunk))
  req.on('end', () => {
    if (req.url.includes('/images/generations') || req.url.includes('/images/edits')) {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ data: [{ b64_json: PNG.toString('base64'), revised_prompt: 'revised prompt' }] }))
      return
    }
    if (req.url.endsWith('/models')) {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ data: [] }))
      return
    }
    res.writeHead(404).end()
  })
})
servers.push(upstream)
const upstreamPort = await listen(upstream)

// Fake OpenAI-compatible Chat Completions server (replaces the DSH `llm` service).
// `llmAnswer`: { text, toolCalls?, finish: { kind: 'stop'|'tool-use'|'max-tokens'|'error', failure? }, httpError? }
let llmAnswer = { text: 'ok', finish: { kind: 'stop' } }
const llmCalls = []
const llmHeaders = []
const FINISH = { stop: 'stop', 'tool-use': 'tool_calls', 'max-tokens': 'length' }
const llmServer = createServer((req, res) => {
  let raw = ''
  req.on('data', (chunk) => (raw += chunk))
  req.on('end', () => {
    if (!req.url.endsWith('/chat/completions') || req.method !== 'POST') return res.writeHead(404, { 'content-type': 'application/json' }).end('{"error":{"message":"not found"}}')
    let body = {}
    try {
      body = JSON.parse(raw)
    } catch {}
    llmCalls.push(body)
    llmHeaders.push(req.headers)
    const answer = llmAnswer
    if (req.headers.authorization === 'Bearer sk-bad-key') {
      res.writeHead(401, { 'content-type': 'application/json' })
      return res.end(JSON.stringify({ error: { message: 'Authentication Fails (invalid key)', type: 'authentication_error' } }))
    }
    if (answer.httpError) {
      res.writeHead(answer.httpError.status, { 'content-type': 'application/json' })
      return res.end(JSON.stringify(answer.httpError.body))
    }
    if (!body.stream) {
      res.writeHead(200, { 'content-type': 'application/json' })
      return res.end(JSON.stringify({ id: 'cmpl-1', object: 'chat.completion', model: body.model, choices: [{ index: 0, finish_reason: FINISH[answer.finish.kind] ?? 'stop', message: { role: 'assistant', content: answer.text, reasoning_content: 'hmm' } }] }))
    }
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' })
    const send = (chunk) => res.write(`data: ${JSON.stringify({ id: 'cmpl-1', object: 'chat.completion.chunk', model: body.model, ...chunk })}\n\n`)
    const delta = (d, finish = null) => send({ choices: [{ index: 0, delta: d, finish_reason: finish }] })
    res.write(': keep-alive\n\n')
    delta({ role: 'assistant', content: null, reasoning_content: 'hmm' })
    for (const part of answer.text.match(/.{1,7}/gs) ?? []) delta({ content: part })
    ;(answer.toolCalls ?? []).forEach((call, index) => {
      delta({ tool_calls: [{ index, id: call.id, type: 'function', function: { name: call.name, arguments: call.arguments.slice(0, 5) } }] })
      delta({ tool_calls: [{ index, function: { arguments: call.arguments.slice(5) } }] })
    })
    if (answer.finish.kind === 'error') {
      res.write(`data: ${JSON.stringify({ error: { message: answer.finish.failure?.message ?? 'error', code: answer.finish.failure?.code ?? null } })}\n\n`)
      return res.end()
    }
    delta({}, FINISH[answer.finish.kind] ?? 'stop')
    res.write('data: [DONE]\n\n')
    res.end()
  })
})
servers.push(llmServer)
const llmPort = await listen(llmServer)

const tmpParent = process.env.PARITY_TMPDIR ?? tmpdir()
await mkdir(tmpParent, { recursive: true })
const root = realpathSync(await mkdtemp(join(tmpParent, 'parity-')))
const dataDir = join(root, 'data')
const defaultBackups = join(root, 'default-backups')
await mkdir(dataDir, { recursive: true })

// A fake `codex` binary: logs its argv + stdin, then behaves like
// `codex exec --json` (thread id on stdout, PNG under generated_images).
const codexHome = join(root, 'codex-home')
const codexBin = join(root, 'codex')
const codexLog = join(root, 'codex-calls.jsonl')
await writeFile(codexBin, `#!/usr/bin/env node
const fs = require('node:fs'), path = require('node:path')
const args = process.argv.slice(2)
if (args[0] === 'login') { console.log('Logged in using ChatGPT'); process.exit(0) }
let stdin = ''
process.stdin.on('data', (c) => (stdin += c))
process.stdin.on('end', () => {
  const images = args.filter((a, i) => args[i - 1] === '-i').map((f) => fs.readFileSync(f).length)
  fs.appendFileSync(${JSON.stringify(codexLog)}, JSON.stringify({ args, stdin, images, home: process.env.CODEX_HOME }) + '\\n')
  const out = args[args.indexOf('-o') + 1]
  if (args.includes('--output-schema')) {
    const answer = stdin.includes('generated image against the prompt')
      ? (stdin.includes('PERFECT') ? { score: 10, issues: [], fix: 'ignored' } : { score: 10, issues: [{ kind: 'count', detail: 'Two cats instead of three' }, { kind: 'bogus', detail: 'Sign reads CAFFE' }, { kind: 'text', detail: '' }], fix: 'Add a third cat; spell the sign CAFE' })
      : stdin.includes('VISUAL STYLE')
      ? { name: 'Neon Noir', style: 'Rain-soaked night, magenta #ff2bd6 and cyan #00e5ff glow', palette: ['#FF2BD6', 'cyan', '#00e5ff'], background: 'Wet asphalt', typography: '', shapes: '', tags: ['Neon', 'neon', 'night'] }
      : stdin.includes('proofread')
      ? { slides: [{ image: 1, issues: [{ kind: 'typo', expected: 'Revenue', found: 'Revenu' }, { kind: 'wrong', expected: 'Same', found: 'same' }] }, { image: 2, issues: [] }] }
      : { slides: [{ image: 2, consistent: false, issues: ['Background is white instead of navy'], fix: 'Use the navy background' }, { image: 3, consistent: true, issues: [], fix: '' }] }
    fs.writeFileSync(out, JSON.stringify(answer))
    console.log(JSON.stringify({ type: 'thread.started', thread_id: 'vision' }))
    process.exit(0)
  }
  const tid = 'thread-' + process.pid + '-' + Date.now()
  console.log(JSON.stringify({ type: 'thread.started', thread_id: tid }))
  console.log(JSON.stringify({ type: 'item.completed', item: { type: 'error', message: 'harmless config warning' } }))
  if (stdin.includes('PLEASE_FAIL')) {
    console.log(JSON.stringify({ type: 'turn.failed', error: { message: 'usage limit reached' } }))
    process.exit(1)
  }
  if (stdin.includes('NO_IMAGE')) {
    console.log(JSON.stringify({ type: 'item.completed', item: { type: 'agent_message', text: 'I cannot draw that.' } }))
    process.exit(0)
  }
  const dir = path.join(process.env.CODEX_HOME, 'generated_images', tid)
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(path.join(dir, 'exec-1.png'), Buffer.from(${JSON.stringify(PNG.toString('base64'))}, 'base64'))
  console.log(JSON.stringify({ type: 'item.completed', item: { type: 'agent_message', text: 'DONE' } }))
})
`)
await chmod(codexBin, 0o755)
const backupDir = join(root, 'backups')
// A fake Real-ESRGAN: logs its argv and copies the input to the output path.
const upscalerDir = join(root, 'fake-upscaler')
const upscalerBin = join(upscalerDir, 'realesrgan-ncnn-vulkan')
const upscalerLog = join(root, 'upscaler-calls.jsonl')
await mkdir(join(upscalerDir, 'models'), { recursive: true })
for (const f of ['realesrgan-x4plus.param', 'realesrgan-x4plus.bin', 'realesrgan-x4plus-anime.param', 'realesrgan-x4plus-anime.bin']) await writeFile(join(upscalerDir, 'models', f), 'x')
await writeFile(upscalerBin, `#!/usr/bin/env node
const fs = require('node:fs')
const args = process.argv.slice(2)
fs.appendFileSync(${JSON.stringify(upscalerLog)}, JSON.stringify({ args, cwd: process.cwd() }) + '\\n')
fs.copyFileSync(args[args.indexOf('-i') + 1], args[args.indexOf('-o') + 1])
`)
await chmod(upscalerBin, 0o755)

// Same config the plugin test mounts with, plus the text model.
const llmBase = `http://127.0.0.1:${llmPort}/v1`
const settingsFile = join(dataDir, 'settings.json')
await writeFile(
  settingsFile,
  JSON.stringify(
    {
      codexBin,
      codexHome,
      backupDir,
      backupKeep: 2,
      upscalerBin,
      llm: { preset: 'deepseek', provider: 'deepseek', baseUrl: llmBase, apiKey: LLM_KEY, model: 'deepseek-test', reasoningEfforts: ['minimal', 'high'], headers: { 'X-Title': 'Parity' } },
    },
    null,
    2,
  ),
)

// --- start the Rust server ---------------------------------------------------
let serverLog = ''
const child = spawn(serverBin, ['--port', '0', '--data', dataDir, '--backups', defaultBackups, '--no-session'], { cwd: ROOT, env: { ...cargoEnv, RUST_LOG: 'info' }, stdio: ['ignore', 'pipe', 'pipe'] })
const killChild = () => {
  if (child.exitCode === null && !child.killed) child.kill('SIGTERM')
}
process.on('exit', killChild)
process.on('SIGINT', () => process.exit(130))
child.stderr.on('data', (chunk) => (serverLog += chunk))
const origin = await new Promise((resolve, reject) => {
  let out = ''
  const timer = setTimeout(() => reject(new Error(`server did not start:\n${out}\n${serverLog}`)), 30_000)
  child.stdout.on('data', (chunk) => {
    out += chunk
    const match = /Image Studio server on (http:\/\/127\.0\.0\.1:\d+)/.exec(out)
    if (match) {
      clearTimeout(timer)
      resolve(match[1])
    }
  })
  child.on('exit', (code) => reject(new Error(`server exited (${code}):\n${out}\n${serverLog}`)))
})
const port = Number(new URL(origin).port)
const base = `${origin}${ROUTE_PREFIX}`
console.log(`server ${origin} (data ${dataDir})`)

// --- helpers -----------------------------------------------------------------
const failures = []
const differences = []
function check(name, condition, extra = '') {
  if (condition) console.log(`  ok   ${name}`)
  else {
    console.log(`  FAIL ${name} ${extra}`)
    failures.push(name)
  }
}
/** A check whose expectation deliberately differs from the plugin. */
function checkDiff(name, condition, extra, why) {
  differences.push(`${name}: ${why}`)
  check(`${name} [differs: ${why}]`, condition, extra)
}
const get = async (path, init) => {
  const response = await fetch(base + path, init)
  const text = await response.text()
  let body
  try {
    body = JSON.parse(text)
  } catch {
    body = text
  }
  return { status: response.status, body }
}
const req = async (url, init) => {
  const response = await fetch(url, init)
  const text = await response.text()
  let body
  try {
    body = JSON.parse(text)
  } catch {
    body = text
  }
  return { status: response.status, body, headers: response.headers }
}
const postJson = (url, body, type = 'application/json') => req(url, { method: 'POST', headers: { 'content-type': type }, body: JSON.stringify(body) })
// Chat Completions request accessors (D2).
const last = () => llmCalls[llmCalls.length - 1]
const sys = (call) => (call?.messages ?? []).filter((m) => m.role === 'system').map((m) => m.content).join('\n')
const msgs = (call) => (call?.messages ?? []).filter((m) => m.role !== 'system')
const textOf = (message) => (typeof message?.content === 'string' ? message.content : Array.isArray(message?.content) ? message.content.map((p) => p.text ?? '').join('\n') : '')
const utext = (call, i = 0) => textOf(msgs(call)[i])
const readJsonl = async (file) => (await readFile(file, 'utf8')).trim().split('\n').map((l) => JSON.parse(l))

try {
  console.log('profiles')
  const initial = await get('/profiles')
  check('GET /profiles -> 200', initial.status === 200)
  check('seeded default profile', initial.body.profiles?.length === 1 && initial.body.profiles[0].id === 'default-openai', JSON.stringify(initial.body))
  check('key never returned', initial.body.profiles?.[0]?.apiKey === undefined)

  console.log('generate without key')
  const noKey = await get('/generate', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ prompt: 'a cat' }) })
  check('missing key rejected', noKey.status === 400 && /API Key/.test(noKey.body.error), JSON.stringify(noKey.body))

  console.log('save profile pointing at the fake upstream')
  const saved = await get('/profiles', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ id: 'default-openai', name: '测试配置', baseUrl: `http://127.0.0.1:${upstreamPort}/`, model: 'gpt-image-2.5-sunburst', quality: 'high', apiKey: 'sk-test-123456789' }),
  })
  check('POST /profiles -> 200', saved.status === 200, JSON.stringify(saved.body))
  const hint = saved.body.profile?.keyHint ?? ''
  check('key masked in response', hint.startsWith('sk-') && hint.endsWith('6789') && !hint.includes('test'), hint)
  check('hasKey true', saved.body.profile?.hasKey === true)

  console.log('generate')
  const generated = await get('/generate', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ profileId: 'default-openai', prompt: 'a cat', size: '1024x1024', quality: 'high', n: 1 }),
  })
  check('POST /generate -> 200', generated.status === 200, JSON.stringify(generated.body).slice(0, 300))
  check('task succeeded', generated.body.task?.status === 'succeeded', generated.body.task?.status)
  check('one image stored', generated.body.task?.images?.length === 1)
  check('revised prompt captured', generated.body.task?.revisedPrompt === 'revised prompt', generated.body.task?.revisedPrompt)
  const image = generated.body.task?.images?.[0]
  check('image url shaped', typeof image?.url === 'string' && image.url.startsWith(`${ROUTE_PREFIX}/image/`), image?.url)

  console.log('image bytes')
  if (image) {
    const response = await fetch(`${origin}${image.url}`)
    const buffer = Buffer.from(await response.arrayBuffer())
    check('GET image -> 200 png', response.status === 200 && response.headers.get('content-type') === 'image/png', `${response.status} ${response.headers.get('content-type')}`)
    check('image bytes match', buffer.equals(PNG))
    const missing = await fetch(`${origin}${ROUTE_PREFIX}/image/${'0'.repeat(64)}.png`)
    check('unknown image -> 404', missing.status === 404, String(missing.status))
    const traversal = await fetch(`${origin}${ROUTE_PREFIX}/image/..%2Fprofiles.json`)
    check('path traversal rejected', traversal.status === 404, String(traversal.status))
  }

  console.log('history')
  const history = await get('/history')
  check('history has the task', history.body.tasks?.length === 1, JSON.stringify(history.body).slice(0, 200))
  check('history keeps images', history.body.tasks?.[0]?.images?.length === 1)
  const removed = await get(`/history/${generated.body.task?.id}`, { method: 'DELETE' })
  check('DELETE /history/:id -> 200', removed.status === 200 && removed.body.ok === true, JSON.stringify(removed))
  const afterRemove = await get('/history')
  check('history emptied', afterRemove.body.tasks?.length === 0)

  console.log('test connection')
  const tested = await get('/test', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ profileId: 'default-openai' }) })
  check('POST /test -> ok', tested.body.ok === true, JSON.stringify(tested.body))

  console.log('failing upstream')
  const broken = createServer((req, res) => {
    res.writeHead(500, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ error: { message: 'upstream exploded' } }))
  })
  servers.push(broken)
  const brokenPort = await listen(broken)
  await get('/profiles', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ id: 'default-openai', baseUrl: `http://127.0.0.1:${brokenPort}/` }) })
  const failed = await get('/generate', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ prompt: 'a cat' }) })
  check('upstream error surfaces', failed.status === 502 && /upstream exploded/.test(failed.body.error), JSON.stringify(failed.body).slice(0, 200))
  check('failure recorded in history', (await get('/history')).body.tasks?.[0]?.status === 'failed')

  console.log('vendored app + proxy')
  const echo = createServer((req, res) => {
    const chunks = []
    req.on('data', (chunk) => chunks.push(chunk))
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ method: req.method, path: req.url, authorization: req.headers.authorization ?? null, contentType: req.headers['content-type'] ?? null, body: Buffer.concat(chunks).toString('utf8') }))
    })
  })
  servers.push(echo)
  const echoBase = `http://127.0.0.1:${await listen(echo)}/v1`

  const appIndex = await fetch(`${origin}${APP_ROUTE}/index.html`).catch(() => null)
  check('vendored app index served', appIndex?.status === 200 && (appIndex.headers.get('content-type') ?? '').includes('text/html'), appIndex?.status)
  const appMissing = await fetch(`${origin}${APP_ROUTE}/assets/does-not-exist.js`)
  check('missing app asset -> 404', appMissing.status === 404, String(appMissing.status))

  const settingsBefore = await fetch(`${origin}${SETTINGS_ROUTE}`).then((response) => response.json())
  check('settings read -> empty proxy target', settingsBefore.proxyTarget === '', JSON.stringify(settingsBefore))
  const proxyUnset = await fetch(`${origin}${PROXY_ROUTE}/models`)
  check('proxy without target -> 400', proxyUnset.status === 400, String(proxyUnset.status))

  const settingsSaved = await fetch(`${origin}${SETTINGS_ROUTE}`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ proxyTarget: echoBase }) }).then((response) => response.json())
  check('settings write -> target stored', settingsSaved.proxyTarget === echoBase, settingsSaved.proxyTarget)
  const badTarget = await fetch(`${origin}${SETTINGS_ROUTE}`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ proxyTarget: 'ftp://example.com' }) })
  check('settings reject non-http target', badTarget.status === 400, String(badTarget.status))

  const forwarded = await fetch(`${origin}${PROXY_ROUTE}/images/generations?x=1`, { method: 'POST', headers: { 'content-type': 'application/json', authorization: 'Bearer sk-proxy' }, body: JSON.stringify({ prompt: 'hello', n: 2 }) }).then((response) => response.json())
  check('proxy forwards method + path', forwarded.method === 'POST' && forwarded.path === '/v1/images/generations?x=1', JSON.stringify(forwarded).slice(0, 120))
  check('proxy forwards auth header', forwarded.authorization === 'Bearer sk-proxy')
  check('proxy keeps content type', forwarded.contentType === 'application/json')
  check('proxy forwards body verbatim', forwarded.body === JSON.stringify({ prompt: 'hello', n: 2 }), forwarded.body)
  echo.close()

  console.log('codex bridge')
  const codexInfo = await fetch(`${origin}${SETTINGS_ROUTE}/codex`).then((r) => r.json())
  check('codex probe finds the binary', codexInfo.ok === true && codexInfo.bin === codexBin && /ChatGPT/.test(codexInfo.detail), JSON.stringify(codexInfo))
  check('codex probe returns a token', typeof codexInfo.token === 'string' && codexInfo.token.length >= 32)
  const codexBase = `${origin}${CODEX_ROUTE}/v1`
  const auth = { authorization: `Bearer ${codexInfo.token}` }
  const noToken = await fetch(`${codexBase}/images/generations`, { method: 'POST', headers: { 'content-type': 'text/plain' }, body: JSON.stringify({ prompt: 'x' }) })
  check('codex bridge rejects missing token', noToken.status === 401, String(noToken.status))
  const wrongToken = await fetch(`${codexBase}/images/generations`, { method: 'POST', headers: { authorization: 'Bearer nope' }, body: '{}' })
  check('codex bridge rejects wrong token', wrongToken.status === 401, String(wrongToken.status))
  const models = await fetch(`${codexBase}/models`, { headers: auth }).then((r) => r.json())
  check('codex bridge lists a model', models.data?.[0]?.id === 'codex-image', JSON.stringify(models))

  const gen = await fetch(`${codexBase}/images/generations`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ model: 'gpt-image-2', prompt: 'a red apple', n: 2, output_format: 'png' }) })
  const genBody = await gen.json()
  check('codex generation -> 200 with b64 images', gen.status === 200 && genBody.data?.length === 2 && Buffer.from(genBody.data[0].b64_json, 'base64').equals(PNG), JSON.stringify(genBody).slice(0, 200))
  let calls = await readJsonl(codexLog)
  check('codex runs once per image', calls.length === 2, String(calls.length))
  check('codex exec uses lean, ephemeral, read-only flags', ['exec', '--json', '--ephemeral', '--ignore-user-config', '-s', 'read-only'].every((a) => calls[0].args.includes(a)), calls[0].args.join(' '))
  check('codex gets the prompt on stdin', calls[0].stdin.includes('a red apple') && /image generation tool/.test(calls[0].stdin))
  check('codex model gpt-image-* is not forwarded as -m', !calls[0].args.includes('-m'))
  check('codex runs under the configured CODEX_HOME', calls[0].home === codexHome, calls[0].home)

  const form = new FormData()
  form.append('model', 'gpt-image-2')
  form.append('prompt', 'make it blue')
  form.append('image[]', new Blob([PNG], { type: 'image/png' }), 'input-1.png')
  form.append('image[]', new Blob([PNG], { type: 'image/png' }), 'input-2.png')
  form.append('mask', new Blob([PNG], { type: 'image/png' }), 'mask.png')
  const edit = await fetch(`${codexBase}/images/edits`, { method: 'POST', headers: auth, body: form })
  const editBody = await edit.json()
  check('codex edit -> 200', edit.status === 200 && editBody.data?.length === 1, JSON.stringify(editBody).slice(0, 200))
  calls = await readJsonl(codexLog)
  const editCall = calls[calls.length - 1]
  check('codex edit attaches inputs + mask', editCall.images.length === 3 && editCall.images.every((n) => n === PNG.length), JSON.stringify(editCall.images))
  check('codex edit explains the mask', /LAST attached image is a mask/.test(editCall.stdin))

  const failedGen = await fetch(`${codexBase}/images/generations`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ prompt: 'PLEASE_FAIL' }) })
  const failedBody = await failedGen.json()
  check('codex turn failure surfaces', failedGen.status === 502 && /usage limit reached/.test(failedBody.error?.message), JSON.stringify(failedBody))
  const refused = await fetch(`${codexBase}/images/generations`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ prompt: 'NO_IMAGE' }) })
  const refusedBody = await refused.json()
  check('codex refusal message surfaces', refused.status === 502 && /cannot draw/.test(refusedBody.error?.message), JSON.stringify(refusedBody))
  const emptyPrompt = await fetch(`${codexBase}/images/generations`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ prompt: '  ' }) })
  check('codex empty prompt -> 400', emptyPrompt.status === 400, String(emptyPrompt.status))

  const plainSettings = await fetch(`${origin}${SETTINGS_ROUTE}`, { method: 'POST', headers: { 'content-type': 'text/plain' }, body: JSON.stringify({ codexBin: '/bin/sh' }) })
  check('settings refuse text/plain POST', plainSettings.status === 415, String(plainSettings.status))
  const badBin = await fetch(`${origin}${SETTINGS_ROUTE}`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ codexBin: '/bin/sh' }) })
  check('settings refuse non-codex binary', badBin.status === 400, String(badBin.status))

  console.log('composer + text-model assist')
  const page = await fetch(`${origin}${APP_ROUTE}/index.html`).then((r) => r.text())
  check('app page is served as built (tools are native, nothing injected)', !page.includes('dsh-composer.js'))
  const me = await get('/me')
  check('me endpoint returns the login name', me.status === 200 && typeof me.body.name === 'string', JSON.stringify(me.body))
  const assistInfo = await get('/assist')
  checkDiff('assist reports the text model', assistInfo.body.available === true && assistInfo.body.model === 'deepseek-test' && assistInfo.body.provider === 'deepseek', JSON.stringify(assistInfo.body), 'D1 model from settings.llm, plus provider field')
  const assist = (body, type = 'application/json') => fetch(`${origin}${ROUTE_PREFIX}/assist`, { method: 'POST', headers: { 'content-type': type }, body: JSON.stringify(body) }).then(async (r) => ({ status: r.status, body: await r.json().catch(() => null) }))
  check('assist refuses text/plain (no CSRF)', (await assist({ action: 'enhance', prompt: 'x' }, 'text/plain')).status === 415)
  llmAnswer = { text: 'Prompt: "A red fox in snow, golden hour, @Image 1 as reference"', finish: { kind: 'stop' } }
  const enhanced = await assist({ action: 'enhance', prompt: 'fox @Image 1' })
  check('enhance returns cleaned text', enhanced.status === 200 && enhanced.body.text === 'A red fox in snow, golden hour, @Image 1 as reference', JSON.stringify(enhanced.body))
  const lastCall = last()
  checkDiff('enhance uses the text model + least reasoning effort', lastCall.model === 'deepseek-test' && lastCall.reasoning_effort === 'minimal' && lastCall.max_tokens > 1000 && lastCall.stream === true, JSON.stringify({ model: lastCall.model, effort: lastCall.reasoning_effort, max: lastCall.max_tokens, stream: lastCall.stream }), 'D2 reasoning_effort = first configured effort, max_tokens')
  check('enhance sends system prompt + one user message', /expert prompt writer/.test(sys(lastCall)) && msgs(lastCall).length === 1 && msgs(lastCall)[0].role === 'user' && utext(lastCall).includes('fox @Image 1'), JSON.stringify(lastCall.messages).slice(0, 300))
  check('enhance asks to keep @Image tokens', /@Image 1/.test(sys(lastCall)))
  check('text model gets the API key and extra headers', llmHeaders[llmHeaders.length - 1].authorization === `Bearer ${LLM_KEY}` && llmHeaders[llmHeaders.length - 1]['x-title'] === 'Parity', JSON.stringify(llmHeaders[llmHeaders.length - 1]))
  llmAnswer = { text: '```json\n["one long variation prompt", "two long variation prompt", "three long variation prompt"]\n```', finish: { kind: 'stop' } }
  const variations = await assist({ action: 'variations', prompt: 'a cat' })
  check('variations parsed from JSON', variations.status === 200 && variations.body.variations?.length === 3 && variations.body.variations[1] === 'two long variation prompt', JSON.stringify(variations.body))
  llmAnswer = { text: '1. A first numbered variation idea\n2. A second numbered variation idea', finish: { kind: 'stop' } }
  const numbered = await assist({ action: 'variations', prompt: 'a cat' })
  check('variations fall back to a numbered list', numbered.body?.variations?.length === 2 && numbered.body.variations[0] === 'A first numbered variation idea', JSON.stringify(numbered.body))
  llmAnswer = { text: 'A glass lighthouse', finish: { kind: 'stop' } }
  const surprise = await assist({ action: 'surprise', prompt: '' })
  check('surprise works without a prompt', surprise.status === 200 && surprise.body.text === 'A glass lighthouse', JSON.stringify(surprise.body))
  check('enhance without prompt -> 400', (await assist({ action: 'enhance', prompt: '  ' })).status === 400)
  llmAnswer = { text: '```json\n{"kind": "edit", "prompt": "Goal: recolor the sky\\nKeep: @Image 1 composition", "changes": ["kept composition", "named the sky color"]}\n```', finish: { kind: 'stop' } }
  const director = await assist({ action: 'enhance', prompt: 'purple sky @Image 1', options: { level: 'director', size: '1536x1024', references: 1, lockedStyle: 'soft watercolor wash', model: 'gpt-image-2' } })
  const directorCall = last()
  check('enhance returns kind, changes and keeps Director line breaks', director.status === 200 && director.body.kind === 'edit' && director.body.level === 'director' && director.body.text === 'Goal: recolor the sky\nKeep: @Image 1 composition' && director.body.changes?.length === 2, JSON.stringify(director.body))
  check('enhance level picks the system rules', /Level DIRECTOR/.test(sys(directorCall)) && !/Level POLISH/.test(sys(directorCall)))
  const dText = utext(directorCall)
  check('enhance sends composer context', /landscape \(wide\), 3:2/.test(dText) && /@Image 1/.test(dText) && /soft watercolor wash/.test(dText) && /gpt-image-2/.test(dText), dText)
  await assist({ action: 'enhance', prompt: 'a fox', options: { level: 'nonsense' } })
  check('unknown enhance level falls back to enrich', /Level ENRICH/.test(sys(last())))
  llmAnswer = { text: '{"title": "Tidal Library.", "hook": "Books that breathe with the tide.", "prompt": "A flooded library where the shelves rise and fall with the tide"}', finish: { kind: 'stop' } }
  const rolled = await assist({ action: 'surprise', prompt: 'libraries', options: { ingredients: { subject: 'an old library', medium: 'cyanotype print' }, taste: ['moody', 'film'] } })
  const rolledText = utext(last())
  check('surprise returns title, hook and prompt', rolled.body?.title === 'Tidal Library' && rolled.body.hook && rolled.body.text?.startsWith('A flooded library'), JSON.stringify(rolled.body))
  check('surprise sends theme, ingredients and taste', /Theme \(must be kept\):\nlibraries/.test(rolledText) && /- medium: cyanotype print/.test(rolledText) && /moody, film/.test(rolledText), rolledText)
  check('unknown action -> 400', (await assist({ action: 'rm -rf', prompt: 'x' })).status === 400)
  llmAnswer = { text: '', finish: { kind: 'max-tokens' } }
  const starved = await assist({ action: 'translate', prompt: 'قطة' })
  checkDiff('empty max-tokens answer -> 502', starved.status === 502 && /The text model ran out of tokens/.test(starved.body?.error), JSON.stringify(starved), 'D3 "DeepSeek ran out of tokens" -> "The text model ran out of tokens"')
  llmAnswer = { text: '', finish: { kind: 'error', failure: { message: 'insufficient balance', code: 'X' } } }
  const errored = await assist({ action: 'translate', prompt: 'قطة' })
  checkDiff('provider error surfaces', errored.status === 502 && /insufficient balance/.test(errored.body?.error), JSON.stringify(errored), 'D5 SSE error chunk')
  llmAnswer = { text: '', finish: { kind: 'stop' }, httpError: { status: 402, body: { error: { message: 'Insufficient Balance', type: 'unknown_error' } } } }
  const errored402 = await assist({ action: 'translate', prompt: 'قطة' })
  check('provider HTTP error surfaces as 502 with its message', errored402.status === 502 && /Insufficient Balance/.test(errored402.body?.error), JSON.stringify(errored402))

  console.log('Agent chat on the text model')
  const agentInfo = await fetch(`${origin}${SETTINGS_ROUTE}/agent`).then((r) => r.json())
  checkDiff('agent setup reports model, routes and token', agentInfo.available === true && agentInfo.model?.model === 'deepseek-test' && agentInfo.model?.provider === 'deepseek' && agentInfo.chatRoute === `${CHAT_ROUTE}/v1` && agentInfo.codexRoute === `${CODEX_ROUTE}/v1` && agentInfo.token === codexInfo.token, JSON.stringify(agentInfo), 'D1')
  const chat = (body, headers = {}) => fetch(`${origin}${CHAT_ROUTE}/v1/responses`, { method: 'POST', headers: { 'content-type': 'application/json', authorization: `Bearer ${agentInfo.token}`, ...headers }, body: JSON.stringify(body) })
  check('chat without token -> 401', (await chat({ input: 'hi' }, { authorization: 'Bearer nope' })).status === 401)
  check('chat as text/plain -> 415', (await chat({ input: 'hi' }, { 'content-type': 'text/plain' })).status === 415)
  const chatModels = await fetch(`${origin}${CHAT_ROUTE}/v1/models`, { headers: { authorization: `Bearer ${agentInfo.token}` } }).then((r) => r.json())
  checkDiff('models lists the configured model', chatModels.data?.[0]?.id === 'deepseek-test' && chatModels.data[0].owned_by === 'deepseek', JSON.stringify(chatModels), 'D1')

  const genArgs = JSON.stringify({ id: 'cover', prompt: 'a lighthouse at dusk' })
  llmAnswer = { text: 'Making it now.', toolCalls: [{ id: 'call_1', name: 'generate_image', arguments: genArgs }], finish: { kind: 'tool-use' } }
  const tools = [{ type: 'function', name: 'generate_image', description: 'make one image', parameters: { type: 'object', properties: { id: { type: 'string' }, prompt: { type: 'string' } } }, strict: true }, { type: 'web_search' }]
  const first = await chat({ model: 'x', instructions: 'You are an image agent.', input: [{ role: 'user', content: [{ type: 'input_text', text: 'draw a lighthouse' }, { type: 'input_image', image_url: 'data:image/png;base64,AAAA' }] }], tools })
  const firstBody = await first.json()
  const sent = last()
  checkDiff('chat uses the configured text model', first.status === 200 && sent.model === 'deepseek-test', JSON.stringify(firstBody).slice(0, 300), 'D1 request model = settings.llm.model (the app\'s "x" is ignored)')
  check('instructions become the system prompt', sys(sent) === 'You are an image agent.', sys(sent))
  check('images become a text placeholder', utext(sent).includes(IMAGE_PLACEHOLDER) && utext(sent).includes('draw a lighthouse'), JSON.stringify(msgs(sent)[0]))
  checkDiff('only function tools are forwarded', sent.tools?.length === 1 && sent.tools[0].type === 'function' && sent.tools[0].function?.name === 'generate_image' && sent.tools[0].function.parameters?.type === 'object', JSON.stringify(sent.tools), 'D2 Chat Completions tool shape')
  const fc = firstBody.output?.find((item) => item.type === 'function_call')
  check('tool call comes back as a function_call item', fc?.name === 'generate_image' && fc.call_id === 'call_1' && fc.arguments === genArgs, JSON.stringify(firstBody.output))
  check('text comes back as a message item', firstBody.output?.find((item) => item.type === 'message')?.content?.[0]?.text === 'Making it now.')
  const reasoning = firstBody.output?.find((item) => item.type === 'reasoning')
  check('reasoning is kept for replay', decodeReasoning(reasoning?.encrypted_content) === 'hmm', JSON.stringify(reasoning))

  llmAnswer = { text: 'Here is your lighthouse.', finish: { kind: 'stop' } }
  const followUp = await chat({
    instructions: 'You are an image agent.',
    stream: true,
    input: [
      { role: 'user', content: [{ type: 'input_text', text: 'draw a lighthouse' }] },
      ...(firstBody.output ?? []),
      { type: 'function_call_output', call_id: 'call_1', output: '{"status":"completed"}' },
      { role: 'user', content: [{ type: 'input_image', image_url: 'data:image/png;base64,AAAA' }, { type: 'input_text', text: '<ref id="round-1-image-1" />' }] },
    ],
    tools,
  })
  const sse = await followUp.text()
  const replay = msgs(last())
  check('stream answers as server-sent events', followUp.headers.get('content-type')?.startsWith('text/event-stream') && sse.includes('"type":"response.output_text.delta"') && sse.includes('"type":"response.completed"'), sse.slice(0, 200))
  let completed = {}
  try {
    completed = JSON.parse(sse.split('\n').filter((line) => line.startsWith('data: ')).map((line) => line.slice(6)).pop())
  } catch {}
  check('completed event carries the final text', completed.response?.output?.find((item) => item.type === 'message')?.content?.[0]?.text === 'Here is your lighthouse.')
  check('replay: user, assistant(reasoning+text+tool-call), tool result, user', replay.map((m) => m.role).join(',') === 'user,assistant,tool,user', replay.map((m) => m.role).join(','))
  checkDiff('replayed assistant keeps the tool call and reasoning', replay[1]?.tool_calls?.some((c) => c.id === 'call_1' && c.function?.name === 'generate_image' && c.function.arguments === genArgs) && replay[1]?.reasoning_content === 'hmm' && replay[1]?.content === 'Making it now.', JSON.stringify(replay[1]), 'D2 tool_calls + reasoning_content')
  checkDiff('tool result is tied to the call', replay[2]?.tool_call_id === 'call_1' && textOf(replay[2]).includes('completed'), JSON.stringify(replay[2]), 'D2 role tool + tool_call_id')

  llmAnswer = { text: '', finish: { kind: 'error', failure: { message: 'insufficient balance' } } }
  const brokenStream = await (await chat({ input: 'hi', stream: true })).text()
  check('stream reports model errors as response.failed', brokenStream.includes('response.failed') && brokenStream.includes('insufficient balance'), brokenStream.slice(0, 300))
  const brokenJson = await chat({ input: 'hi' })
  check('non-stream model error -> 502', brokenJson.status === 502, String(brokenJson.status))
  llmAnswer = { text: 'x', finish: { kind: 'stop' } }
  const badProviderKey = await req(`${origin}${SETTINGS_ROUTE}/llm`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ apiKey: 'sk-bad-key' }) })
  const providerAuth = await chat({ input: 'hi' })
  const providerAuthBody = await providerAuth.json().catch(() => null)
  check("chat: provider's own 401 -> 502 (not the bridge-token 401)", providerAuth.status === 502 && /Authentication Fails/.test(providerAuthBody?.error?.message), `${badProviderKey.status} ${providerAuth.status} ${JSON.stringify(providerAuthBody)}`)
  await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { apiKey: LLM_KEY })

  console.log('new text-model actions')
  llmAnswer = { text: '```json\n[{"title":"Neon Night","subject":"ramen shop","style":"cyberpunk","lighting":"neon","camera":"wide","prompt":"A cyberpunk ramen shop at night, neon signs reflected in rain puddles, steam rising"},{"title":"Two","prompt":"Second take on the ramen shop idea with warm lantern light"}]\n```', finish: { kind: 'stop' } }
  const ideas = await assist({ action: 'ideas', prompt: 'cyberpunk ramen shop' })
  check('ideas returns structured prompts', ideas.status === 200 && ideas.body.ideas?.length === 2 && ideas.body.ideas[0].title === 'Neon Night' && ideas.body.ideas[0].camera === 'wide', JSON.stringify(ideas.body))
  llmAnswer = { text: '[{"angle":"Bold","title":"Steam Rush","palette":["#FF2E88","#0ff","nope"],"prompt":"A low-angle shot of a ramen counter with steam lit by magenta signs"}]', finish: { kind: 'stop' } }
  const more = await assist({ action: 'ideas', prompt: 'cyberpunk ramen shop', options: { like: { title: 'Neon Night', prompt: 'A cyberpunk ramen shop at night' }, avoid: ['Neon Night', 'Two'] } })
  const moreText = utext(last())
  check('ideas keep angle and valid hex palette', more.body?.ideas?.[0]?.angle === 'Bold' && more.body.ideas[0].palette?.join(',') === '#ff2e88,#00ffff', JSON.stringify(more.body))
  check('ideas "more like this" and avoid list reach the text model', /close siblings/.test(moreText) && /Neon Night/.test(moreText) && /Already shown/.test(moreText), moreText)
  llmAnswer = { text: '{"title": "Fox Reading.", "tags": ["Fox", "watercolor", "fox", "cozy"]}', finish: { kind: 'stop' } }
  const tagged = await assist({ action: 'tag', prompt: 'a fox reading under a lamp' })
  check('tag returns title + unique lowercase tags', tagged.body?.title === 'Fox Reading' && tagged.body.tags?.join(',') === 'fox,watercolor,cozy', JSON.stringify(tagged.body))
  llmAnswer = { text: '{"explanation": "The prompt names a real brand.", "prompt": "A generic sports shoe on a white background"}', finish: { kind: 'stop' } }
  const fixed = await assist({ action: 'fix', prompt: 'a Nike shoe', error: 'Your request was rejected by the safety system' })
  const fixCall = last()
  check('fix returns explanation + corrected prompt', fixed.body?.text === 'A generic sports shoe on a white background' && /brand/.test(fixed.body.explanation), JSON.stringify(fixed.body))
  check('fix sends the error to the model', utext(fixCall).includes('rejected by the safety system'))

  llmAnswer = { text: '{"title":"Robot Garden","style":"soft gouache","characters":"a small round robot","frames":[{"title":"Seed","prompt":"soft gouache, a small round robot plants a seed on a rooftop"},{"title":"Sprout","prompt":"soft gouache, a small round robot waters a sprout at dawn"},{"title":"Harvest","prompt":"soft gouache, a small round robot carries a basket of tomatoes"}]}', finish: { kind: 'stop' } }
  const board = await assist({ action: 'storyboard', prompt: 'a robot learns to garden', frames: 2 })
  check('storyboard returns style, characters and frames (capped)', board.status === 200 && board.body.title === 'Robot Garden' && board.body.frames?.length === 2 && board.body.characters === 'a small round robot', JSON.stringify(board.body))
  check('storyboard asks for the frame count', utext(last()).includes('Number of frames: 2'))
  llmAnswer = { text: '{"name": "Teal Riso", "style": "risograph print, teal and orange inks, visible grain"}', finish: { kind: 'stop' } }
  const look = await assist({ action: 'look', prompt: 'a fox, risograph print, teal and orange inks, visible grain' })
  check('look returns name + style', look.body?.name === 'Teal Riso' && /risograph/.test(look.body.style), JSON.stringify(look.body))
  llmAnswer = { text: '[{"axis":"Lighting","change":"golden hour","prompt":"a fox at golden hour"},{"axis":"angle","change":"low angle","prompt":"a fox from a low angle"}]', finish: { kind: 'stop' } }
  const remix = await assist({ action: 'remix', prompt: 'a fox' })
  check('remix returns axis/change/prompt', remix.body?.remixes?.length === 2 && remix.body.remixes[0].axis === 'lighting' && remix.body.remixes[1].change === 'low angle', JSON.stringify(remix.body))

  console.log('Slides')
  llmAnswer = { text: JSON.stringify({ title: 'Lumen pitch', style: { name: 'Navy amber', background: 'Navy gradient', background_hex: '#0F1B3D', palette: ['#0f1b3d', '#f5b041', 'nope'], typography: 'Sora Bold / Inter', shapes: 'Amber glow orbs', description: 'navy gradient with amber orbs' }, slides: [{ kind: 'Cover', title: 'Power that stays on', layout_type: 'cover', layout_tag: 'Centered title', summary: 's', layout: 'l', content: 'Lumen', visual: 'v' }, { kind: 'Problem', title: 'Outages', layout_type: 'weird', content: '1 in 4' }, { kind: 'Extra', title: 'cut', content: 'x' }] }), finish: { kind: 'stop' } }
  const outline = await assist({ action: 'deck_outline', prompt: 'investor pitch for Lumen', options: { count: 2, aspect: '16:9', consistent: true, theme: 'midnight', locks: { palette: false } } })
  const outlineCall = last()
  check('deck outline parsed and capped to count', outline.status === 200 && outline.body.slides?.length === 2 && outline.body.title === 'Lumen pitch', JSON.stringify(outline.body).slice(0, 300))
  check('deck style normalized (hex lowercased, bad colors dropped)', outline.body?.style?.backgroundHex === '#0f1b3d' && outline.body.style.palette?.join() === '#0f1b3d,#f5b041' && outline.body.style.typography === 'Sora Bold / Inter', JSON.stringify(outline.body?.style))
  check('unknown layout falls back', outline.body?.slides?.[1]?.layoutType === 'bullets' && outline.body.slides[0].layoutType === 'cover')
  check('outline prompt carries count, theme and locks', /exactly 2 slides/.test(sys(outlineCall)) && /Midnight theme/.test(sys(outlineCall)) && /locked and identical on every slide: background, typography, shapes/.test(sys(outlineCall)) && /may vary per slide.*palette/.test(sys(outlineCall)))
  llmAnswer = { text: '{"kind":"Cover","title":"Always on","layout_type":"cover","content":"Lumen. Always on."}', finish: { kind: 'stop' } }
  const rewritten = await assist({ action: 'deck_rewrite', prompt: 'shorter title', options: { consistent: true, deck: { title: 'Lumen', style: 'navy', titles: ['Cover', 'Problem'] }, slide: { title: 'Power that stays on' } } })
  const rewriteCall = last()
  check('deck rewrite returns one slide', rewritten.body?.slide?.title === 'Always on', JSON.stringify(rewritten.body))
  check('rewrite sends the current slide and keeps style locked', utext(rewriteCall).includes('Power that stays on') && /style is locked/.test(sys(rewriteCall)))
  llmAnswer = { text: 'An investor deck for Lumen aimed at seed investors.', finish: { kind: 'stop' } }
  check('deck enhance returns text', (await assist({ action: 'deck_enhance', prompt: 'lumen pitch' })).body?.text === 'An investor deck for Lumen aimed at seed investors.')

  llmAnswer = { text: JSON.stringify({ slides: [{ kind: 'Market', title: 'A $4B market', layout_type: 'stat-columns', content: '$4B' }, { kind: 'Traction', title: '120 pilots', layout_type: 'chart', content: '120' }, { kind: 'Extra', title: 'over the ask', content: 'x' }] }), finish: { kind: 'stop' } }
  const continued = await assist({ action: 'deck_continue', prompt: 'investor pitch for Lumen', options: { add: 2, consistent: true, aspect: '16:9', deck: { title: 'Lumen', style: 'navy with amber orbs', closing: true, slides: [{ kind: 'Cover', title: 'Power that stays on', layout_type: 'cover', summary: 'opening' }, { kind: 'Problem', title: 'Outages', layout_type: 'bullets', summary: 'pain' }] } } })
  const continueCall = last()
  check('deck continue returns the new slides (capped to add)', continued.status === 200 && continued.body.slides?.length === 2 && continued.body.slides[1].title === '120 pilots' && continued.body.slides[0].layoutType === 'stat-columns', JSON.stringify(continued.body).slice(0, 300))
  check('continue prompt lists existing slides, count and closing rule', /exactly 2 NEW slides/.test(sys(continueCall)) && sys(continueCall).includes('2. Problem: Outages') && /do not write another closing slide/.test(sys(continueCall)) && /locked and identical/.test(sys(continueCall)))
  llmAnswer = { text: '{"kind":"Roadmap","title":"What is next","layout_type":"timeline","content":"Q3 / Q4"}', finish: { kind: 'stop' } }
  check('deck continue accepts one bare slide object', (await assist({ action: 'deck_continue', prompt: 'x', options: { add: 1 } })).body?.slides?.[0]?.title === 'What is next')
  llmAnswer = { text: '[{"kind":"A","title":"One","content":"1"},{"kind":"B","title":"Two","content":"2"}]', finish: { kind: 'stop' } }
  check('deck continue accepts a plain array', (await assist({ action: 'deck_continue', prompt: 'x', options: { add: 2 } })).body?.slides?.length === 2)
  llmAnswer = { text: '{"slides": []}', finish: { kind: 'stop' } }
  check('deck continue with no slides -> 502', (await assist({ action: 'deck_continue', prompt: 'x', options: { add: 1 } })).status === 502)

  const refsDeck = { title: 'Lumen', slides: [{ ref: 'S1', kind: 'Cover', title: 'Power that stays on', layout_type: 'cover', summary: 'opening', content: 'Headline: Power that stays on' }, { ref: 'S2', kind: 'Problem', title: 'Outages', layout_type: 'bullets', summary: 'pain', content: 'Bullets: a / b' }, { ref: 'S3', kind: 'Ask', title: 'The ask', layout_type: 'closing', summary: 'ask', content: '$2M' }] }
  llmAnswer = {
    text: JSON.stringify({
      summary: 'Good story, thin data.',
      score: 6,
      fixes: [
        { type: 'rewrite', slide: 'S2', title: 'Problem has no numbers', reason: 'No data.', instruction: 'Add the outage cost per hour.' },
        { type: 'move', slide: 'S3', after: 'start', title: 'Ask first', reason: 'Investors want it.' },
        { type: 'remove', slide: 'S9', title: 'Unknown slide', reason: 'x' },
        { type: 'rewrite', slide: 'S1', title: 'No instruction', reason: 'x' },
        { type: 'move', slide: 'S2', after: 'S2', title: 'Self move', reason: 'x' },
      ],
    }),
    finish: { kind: 'stop' },
  }
  const critique = await assist({ action: 'deck_critique', prompt: 'pitch', options: { deck: refsDeck } })
  const critiqueCall = last()
  check('critique keeps valid fixes only (known slide, instruction, real move)', critique.status === 200 && critique.body.fixes?.length === 2 && critique.body.fixes[0].instruction.includes('outage cost') && critique.body.fixes[1].after === 'start' && critique.body.score === 6, JSON.stringify(critique.body).slice(0, 400))
  check('critique prompt lists slides with references and text', utext(critiqueCall).includes('S2. Problem: Outages') && utext(critiqueCall).includes('On-slide text: Bullets: a / b'))
  llmAnswer = { text: JSON.stringify({ title: 'Lumen for customers', slides: [{ kind: 'Cover', title: 'Lights on', layout_type: 'cover', content: 'x' }, { kind: 'Why', title: 'Why', content: 'y' }, { kind: 'Extra', title: 'z', content: 'z' }] }), finish: { kind: 'stop' } }
  const retarget = await assist({ action: 'deck_retarget', prompt: 'for customers, shorter', options: { target: 2, consistent: true, deck: refsDeck, description: 'pitch' } })
  const retargetCall = last()
  check('retarget returns a new outline capped to the target count', retarget.status === 200 && retarget.body.slides?.length === 2 && retarget.body.title === 'Lumen for customers', JSON.stringify(retarget.body).slice(0, 300))
  check('retarget prompt has the count, goal and full slides', /exactly 2 slides/.test(sys(retargetCall)) && utext(retargetCall).includes('New goal:\nfor customers, shorter') && utext(retargetCall).includes('Layout:'))
  check('retarget needs a goal', (await assist({ action: 'deck_retarget', prompt: '', options: { deck: refsDeck } })).status === 400)
  llmAnswer = { text: '```json\n{"title":"Lumen","slides":[{"slide":"S1","title":"Strom, der bleibt","content":"Headline: Strom, der bleibt"},{"slide":"2","title":"Ausfälle","content":"Bullets: a / b"}]}\n```', finish: { kind: 'stop' } }
  const translated = await assist({ action: 'deck_translate', prompt: 'German', options: { deck: refsDeck } })
  check('translate returns slides by reference (S2 from "2")', translated.status === 200 && translated.body.slides?.length === 2 && translated.body.slides[1].slide === 'S2' && translated.body.slides[0].title === 'Strom, der bleibt', JSON.stringify(translated.body).slice(0, 300))
  check('translate sends the target language and slide text', utext(last()).startsWith('Target language: German') && utext(last()).includes('"slide":"S3"'))
  llmAnswer = { text: JSON.stringify({ slides: [{ slide: 'S1', notes: ['Open with the outage story', 'Name the cost'] }, { slide: 'S2', notes: '' }], qa: [{ question: 'Why now?', answer: 'Grid prices.' }, { q: 'no answer' }] }), finish: { kind: 'stop' } }
  const notes = await assist({ action: 'deck_notes', prompt: '', options: { deck: refsDeck } })
  check('notes: list notes joined, empty dropped, qa normalized', notes.status === 200 && notes.body.slides?.length === 1 && notes.body.slides[0].notes.includes('Name the cost') && notes.body.qa?.length === 1 && notes.body.qa[0].q === 'Why now?', JSON.stringify(notes.body))
  llmAnswer = {
    text: JSON.stringify({
      title: 'Derivatives practice',
      instructions: 'Show your work.',
      items: [
        { type: 'practice', level: 'easy', slide: 'S2', q: 'Find the derivative of $x^3$', answer: '$3x^2$', solution: ['Power rule', '$3x^2$'] },
        { type: 'quiz', level: 'medium', slide: '3', q: 'What is $d/dx(2x)$?', choices: ['A) 2', 'B) 2x', 'C) x', 'D) 0'], answer: 'A' },
        { type: 'quiz', level: 'hard', q: 'Two choices only', choices: ['1', '2'], answer: 'A' },
        { type: 'practice', level: 'easy', q: 'No answer' },
      ],
    }),
    finish: { kind: 'stop' },
  }
  const sheet = await assist({ action: 'deck_worksheet', prompt: 'Grade 11', options: { deck: refsDeck, worksheet: { practice: 2, quiz: 1 } } })
  const sheetCall = last()
  check('worksheet keeps complete items, quiz answer as a letter, choice labels stripped', sheet.status === 200 && sheet.body.items?.length === 2 && sheet.body.items[1].answer === 'A' && sheet.body.items[1].choices[1] === '2x' && sheet.body.items[1].slide === 'S3' && sheet.body.items[0].solution.includes('Power rule'), JSON.stringify(sheet.body).slice(0, 400))
  checkDiff('worksheet asks for the most reasoning effort', sheetCall.reasoning_effort === 'high', sheetCall.reasoning_effort, 'D2 last configured effort')
  check('worksheet prompt: counts per level, $...$ math, no answers in questions, teacher note', /2 per level/.test(sys(sheetCall)) && /1 per level/.test(sys(sheetCall)) && /\$\.\.\.\$/.test(sys(sheetCall)) && /Never put the answer inside the question/.test(sys(sheetCall)) && utext(sheetCall).includes("Teacher's note: Grade 11"))
  llmAnswer = { text: JSON.stringify({ steps: ['Find $d/dx(x^3)$', 'Power rule: $3x^(3-1)$', '$3x^2$'] }), finish: { kind: 'stop' } }
  const steps = await assist({ action: 'slide_steps', prompt: '', options: { deck: { title: 'Calculus' }, slide: refsDeck.slides[1] } })
  check('slide steps returns ordered lines for one slide', steps.status === 200 && steps.body.steps?.length === 3 && utext(last()).includes('S2. Problem: Outages'), JSON.stringify(steps.body))
  llmAnswer = { text: JSON.stringify({ steps: ['only one'] }), finish: { kind: 'stop' } }
  check('one step is not an animation -> 502', (await assist({ action: 'slide_steps', prompt: '', options: { slide: refsDeck.slides[1] } })).status === 502)
  llmAnswer = { text: 'no json here', finish: { kind: 'stop' } }
  check('unreadable critique -> 502', (await assist({ action: 'deck_critique', prompt: '', options: { deck: refsDeck } })).status === 502)
  llmAnswer = { text: JSON.stringify({ title: 'T', style: {}, slides: [{ kind: 'Cover', title: 'x', content: 'y' }] }), finish: { kind: 'stop' } }
  await assist({ action: 'deck_outline', prompt: 'long doc', options: { count: 1 } })
  check("outline prompt tells the model to keep a document's real facts", /never invent figures/.test(sys(last())))
  llmAnswer = { text: JSON.stringify({ title: 'T', style: {}, slides: [{ kind: 'Cover', title: 'x', content: 'y', layout_type: 'big-number' }, { kind: 'Plan', title: 'p', content: 'q', layout_type: 'matrix' }] }), finish: { kind: 'stop' } }
  const storyOutline = await assist({ action: 'deck_outline', prompt: 'quarterly review', options: { count: 2, theme: 'luxe', storyline: 'qbr', density: 'minimal', audience: 'the board', tone: 'confident', language: 'Arabic' } })
  const storySys = sys(last())
  check('outline prompt carries storyline, audience, tone, density, language and new theme', /Quarterly business review/.test(storySys) && /Audience: the board/.test(storySys) && /Tone: confident/.test(storySys) && /density MINIMAL/.test(storySys) && /on-slide text \(title and content\) in Arabic/.test(storySys) && /Luxe theme/.test(storySys))
  check('new layouts are kept', storyOutline.body?.slides?.[0]?.layoutType === 'big-number' && storyOutline.body.slides[1].layoutType === 'matrix', JSON.stringify(storyOutline.body?.slides))
  await assist({ action: 'deck_outline', prompt: 'x', options: { count: 1, storyline: 'nope', density: 'huge' } })
  check('unknown storyline and density are ignored', !/proven structure/.test(sys(last())) && /Keep on-slide text short/.test(sys(last())))
  await assist({ action: 'deck_outline', prompt: 'x', options: { count: 40 } })
  check('outline count is capped at 20 slides', /exactly 20 slides/.test(sys(last())))
  llmAnswer = { text: '{"kind":"Pricing","title":"Three simple plans","layout_type":"comparison","content":"Headline: Three simple plans"}', finish: { kind: 'stop' } }
  const inserted = await assist({ action: 'slide_insert', prompt: 'pricing tiers', options: { consistent: true, after: 2, deck: { ...refsDeck, style: 'navy' } } })
  const insertCall = last()
  check('slide insert returns one slide', inserted.status === 200 && inserted.body.slide?.title === 'Three simple plans' && inserted.body.slide.layoutType === 'comparison', JSON.stringify(inserted.body))
  check('slide insert prompt names the position and the topic', /after slide S2 and before slide S3/.test(sys(insertCall)) && utext(insertCall).includes('The new slide is about:\npricing tiers') && utext(insertCall).includes('S3. Ask: The ask'))
  check('slide insert needs a topic', (await assist({ action: 'slide_insert', prompt: '', options: { deck: refsDeck } })).status === 400)

  console.log('Campaign Kit')
  llmAnswer = {
    text:
      '```json\n' +
      JSON.stringify({
        name: 'Glow Up',
        tagline: 'Light that follows you',
        style: { name: 'Amber dusk', background: 'Warm gradient', background_hex: '#1A1206', palette: ['#1a1206', '#F59E0B', 'bad'], typography: 'Condensed grotesk / Inter', motifs: 'Soft light rays', description: 'warm amber gradient' },
        key_visual: 'a matte black travel lamp glowing amber',
        assets: [
          { format: 'banner', headline: 'Light that follows you', subline: 'The Lumo travel lamp', cta: 'Pre-order', layout: 'text left, lamp right', visual: 'lamp on a desk' },
          { format: 'post', headline: 'Meet Lumo', subline: 'Your light, anywhere', cta: 'Pre-order', layout: 'centered', visual: 'lamp close-up' },
          { format: 'story', headline: 'Glow anywhere', cta: 'Swipe up', layout: 'tall', visual: 'lamp in a tent' },
          { format: 'poster', headline: 'not asked for', visual: 'x' },
        ],
      }) +
      '\n```',
    finish: { kind: 'stop' },
  }
  const plan = await assist({ action: 'campaign_plan', prompt: 'Launch of Lumo, a travel lamp, pre-orders open', options: { formats: ['post', 'story', 'banner', 'nope'], tone: 'premium', brand: 'Lumo', cta: 'Pre-order now' } })
  const planSys = sys(last())
  check('campaign plan: one asset per asked format, in the asked order', plan.status === 200 && plan.body.assets?.map((a) => a.format).join() === 'post,story,banner' && plan.body.assets[2].headline === 'Light that follows you', JSON.stringify(plan.body).slice(0, 400))
  check('campaign plan: style normalized, key visual kept', plan.body?.style?.palette?.join() === '#1a1206,#f59e0b' && plan.body.style.backgroundHex === '#1a1206' && plan.body.style.motifs === 'Soft light rays' && /travel lamp/.test(plan.body.keyVisual) && plan.body.name === 'Glow Up')
  check('campaign plan prompt: formats with rules, tone, brand, CTA, no invented facts', /"story" \(Story \/ Reel cover, 9:16\)/.test(planSys) && !/"poster"/.test(planSys) && /premium and calm/.test(planSys) && /Brand \/ product name: Lumo/.test(planSys) && /Pre-order now/.test(planSys) && /Never invent facts/.test(planSys))
  check('campaign plan needs a brief', (await assist({ action: 'campaign_plan', prompt: '', options: {} })).status === 400)
  llmAnswer = { text: '{"format":"thumbnail","headline":"Lumo is here","layout":"huge words left","visual":"lamp glowing"}', finish: { kind: 'stop' } }
  const added = await assist({ action: 'campaign_asset', prompt: '', options: { format: 'thumbnail', formats: ['post'], campaign: { name: 'Glow Up', style: 'amber', key_visual: 'black lamp', assets: [{ format: 'post', headline: 'Meet Lumo' }] } } })
  const addCall = last()
  check('campaign asset: a new format is written for the campaign', added.status === 200 && added.body.asset?.format === 'thumbnail' && added.body.asset.headline === 'Lumo is here' && /adding ONE asset/.test(sys(addCall)) && /Video thumbnail/.test(sys(addCall)) && utext(addCall).includes('post: "Meet Lumo"'), JSON.stringify(added.body))
  llmAnswer = { text: '{"asset":{"headline":"Shorter","visual":"v"}}', finish: { kind: 'stop' } }
  const revised = await assist({ action: 'campaign_asset', prompt: 'shorter headline', options: { format: 'post', asset: { format: 'post', headline: 'Meet Lumo, the lamp' }, campaign: { name: 'Glow Up' } } })
  check('campaign asset: rewrite sends the current asset and the change', revised.body?.asset?.headline === 'Shorter' && /revising ONE asset/.test(sys(last())) && utext(last()).includes('Change requested: shorter headline'))
  llmAnswer = { text: '{"options":[{"angle":"Benefit","headline":"Light anywhere","subline":"s","cta":"Buy"},{"angle":"Emotion","headline":"Never in the dark"},{"angle":"x"},{"headline":"Four"},{"headline":"Five"}]}', finish: { kind: 'stop' } }
  const copy = await assist({ action: 'campaign_copy', prompt: '', options: { format: 'post', asset: { headline: 'Meet Lumo' }, campaign: { name: 'Glow Up' } } })
  check('campaign copy: up to 3 options with a headline', copy.status === 200 && copy.body.options?.length === 3 && copy.body.options[0].angle === 'Benefit' && copy.body.options[2].headline === 'Four', JSON.stringify(copy.body))
  llmAnswer = { text: '{"assets": []}', finish: { kind: 'stop' } }
  check('campaign plan without assets -> 502', (await assist({ action: 'campaign_plan', prompt: 'x', options: {} })).status === 502)

  console.log('Worksheet Studio')
  llmAnswer = {
    text: JSON.stringify({
      title: 'Spelling Stars',
      subtitle: 'Sheet 2 (ai / ay)',
      slogan: 'Read • Spell • Shine!',
      cover_art: 'snails and rainbows',
      pages: [
        { heading: 'Page 1 – ai words', sections: [{ title: 'Fill the Gap', columns: 2, items: [{ q: '1. tr□n', answer: 'ai' }, { q: 'Circle: rain / rayn', answer: 'rain' }, { q: '' }] }, { title: 'Empty', items: [] }] },
        { heading: 'Page 2', sections: [{ title: 'Count', columns: 9, items: ['a) 3 × 4 = □'] }] },
        { heading: 'Page 3 (not asked for)', sections: [{ title: 'x', items: [{ q: 'y', answer: 'z' }] }] },
      ],
    }),
    finish: { kind: 'stop' },
  }
  const wsPlan = await assist({ action: 'worksheet_plan', prompt: 'Grade 2 spelling, ai and ay words', options: { pages: 2, language: 'English', subtitle: 'Sheet 2 (ai / ay)' } })
  const wsCall = last()
  check('worksheet plan: asked pages only, empty items and sections dropped, numbering stripped', wsPlan.status === 200 && wsPlan.body.pages?.length === 2 && wsPlan.body.pages[0].sections.length === 1 && wsPlan.body.pages[0].sections[0].items.map((i) => i.q).join('|') === 'tr□n|Circle: rain / rayn' && wsPlan.body.pages[1].sections[0].items[0].q === '3 × 4 = □' && wsPlan.body.pages[1].sections[0].columns === 3, JSON.stringify(wsPlan.body).slice(0, 500))
  check("worksheet plan: cover fields kept, the user's ribbon wins", wsPlan.body?.title === 'Spelling Stars' && wsPlan.body.subtitle === 'Sheet 2 (ai / ay)' && wsPlan.body.slogan === 'Read • Spell • Shine!' && wsPlan.body.coverArt === 'snails and rainbows')
  checkDiff('worksheet plan prompt: page count, □ boxes, short lines, solved answers, most reasoning', /exactly 2 page/.test(sys(wsCall)) && /box character □/.test(sys(wsCall)) && /at most 38 characters/.test(sys(wsCall)) && /re-check the arithmetic/.test(sys(wsCall)) && /ribbon under the title is "Sheet 2 \(ai \/ ay\)"/.test(sys(wsCall)) && wsCall.reasoning_effort === 'high', wsCall.reasoning_effort, 'D2 reasoning_effort')
  check('worksheet plan needs a brief', (await assist({ action: 'worksheet_plan', prompt: '', options: {} })).status === 400)
  llmAnswer = { text: '{"pages": []}', finish: { kind: 'stop' } }
  check('worksheet plan without questions -> 502', (await assist({ action: 'worksheet_plan', prompt: 'x', options: {} })).status === 502)

  console.log('slide checks (Codex CLI vision)')
  const vision = (body) => get('/vision', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) })
  const img = PNG.toString('base64')
  const textCheck = await vision({ kind: 'text', slides: [{ image: img, expected: 'Headline: Revenue' }, { image: `data:image/png;base64,${img}`, expected: 'Headline: Same' }] })
  const visionCall = (await readJsonl(codexLog)).pop()
  check('text check returns one result per slide, case-only issue dropped', textCheck.status === 200 && textCheck.body.results?.length === 2 && textCheck.body.results[0].issues.length === 1 && textCheck.body.results[0].issues[0].found === 'Revenu' && textCheck.body.results[1].issues.length === 0, JSON.stringify(textCheck.body))
  check('text check runs codex with the schema, both images and the briefs', visionCall.args.includes('--output-schema') && visionCall.images.length === 2 && visionCall.stdin.includes('Image 2 must show: Headline: Same') && /Ignore the page number/.test(visionCall.stdin) && /do not generate images/.test(visionCall.stdin))
  const styleCheck = await vision({ kind: 'style', style: 'navy', slides: [{ image: img }, { image: img }, { image: img }] })
  check('style check returns a result per non-reference slide', styleCheck.status === 200 && styleCheck.body.results?.length === 2 && styleCheck.body.results[0].consistent === false && styleCheck.body.results[0].fix === 'Use the navy background' && styleCheck.body.results[1].consistent === true, JSON.stringify(styleCheck.body))
  check('style check needs 2 slides', (await vision({ kind: 'style', slides: [{ image: img }] })).status === 400)
  check('slide check needs images', (await vision({ kind: 'text', slides: [{ image: '', expected: 'x' }] })).status === 400)
  check('slide check refuses non-JSON posts', (await get('/vision', { method: 'POST', headers: { 'content-type': 'text/plain' }, body: '{}' })).status === 415)

  console.log('prompt check (Codex CLI vision)')
  const verified = await vision({ kind: 'verify', slides: [{ image: img, expected: 'three cats under a CAFE sign' }, { image: img, expected: 'extra image is ignored' }] })
  const verifyCall = (await readJsonl(codexLog)).pop()
  check('verify: one image, prompt sent, issues normalized, score capped when issues exist', verified.status === 200 && verified.body.check?.score === 8 && verified.body.check.issues.length === 2 && verified.body.check.issues[1].kind === 'subject' && /third cat/.test(verified.body.check.fix) && verifyCall.images.length === 1 && verifyCall.stdin.includes('Prompt: three cats under a CAFE sign'), JSON.stringify(verified.body))
  const perfect = await vision({ kind: 'verify', slides: [{ image: img, expected: 'PERFECT' }] })
  check('verify: no issues -> no fix text', perfect.status === 200 && perfect.body.check?.score === 10 && perfect.body.check.issues.length === 0 && perfect.body.check.fix === '', JSON.stringify(perfect.body))
  check('verify needs an image', (await vision({ kind: 'verify', slides: [] })).status === 400)

  console.log('library backups')
  const zipBytes = Buffer.concat([Buffer.from([0x50, 0x4b, 0x03, 0x04]), Buffer.alloc(40, 1)])
  const putBackup = (name, body = zipBytes, type = 'application/zip') => fetch(`${base}/backups?name=${encodeURIComponent(name)}`, { method: 'POST', headers: { 'content-type': type }, body }).then(async (r) => ({ status: r.status, body: await r.json().catch(() => null) }))
  const firstBackup = await putBackup('dsh-image-studio-backup_20261109-101500.zip')
  check('backup saved under backupDir', firstBackup.status === 200 && firstBackup.body.path === join(backupDir, 'dsh-image-studio-backup_20261109-101500.zip') && (await readFile(firstBackup.body.path)).equals(zipBytes), JSON.stringify(firstBackup.body))
  check('backup refuses a text/plain post (CORS simple request)', (await putBackup('dsh-image-studio-backup_20261109-101501.zip', zipBytes, 'text/plain')).status === 415)
  check('backup refuses path tricks in the name', (await putBackup('../evil.zip')).status === 400 && (await putBackup('dsh-image-studio-backup_../../x.zip')).status === 400)
  check('backup refuses a non-zip body', (await putBackup('dsh-image-studio-backup_20261109-101502.zip', Buffer.from('hello world, definitely not a zip file'))).status === 400)
  await new Promise((r) => setTimeout(r, 20))
  await putBackup('dsh-image-studio-backup_2026-11-09_11-15-00_02parts_part01.zip')
  await putBackup('dsh-image-studio-backup_2026-11-09_11-15-00_02parts_part02.zip')
  await new Promise((r) => setTimeout(r, 20))
  const thirdBackup = await putBackup('dsh-image-studio-backup_20261109-121500.zip')
  check('backups keep the newest 2 sets (parts count once)', thirdBackup.body?.pruned?.join() === 'dsh-image-studio-backup_20261109-101500.zip', JSON.stringify(thirdBackup.body))
  const listed = await get('/backups')
  check('backup list is newest first with sizes', listed.status === 200 && listed.body.dir === backupDir && listed.body.backups?.length === 3 && listed.body.backups[0].name === 'dsh-image-studio-backup_20261109-121500.zip' && listed.body.backups[0].bytes === zipBytes.length, JSON.stringify(listed.body))
  const download = await fetch(`${base}/backups/dsh-image-studio-backup_20261109-121500.zip`)
  check('backup download returns the zip', download.status === 200 && download.headers.get('content-type') === 'application/zip' && Buffer.from(await download.arrayBuffer()).equals(zipBytes))
  check('unknown backup -> 404', (await fetch(`${base}/backups/dsh-image-studio-backup_19990101-000000.zip`)).status === 404)
  check('backup delete', (await get('/backups/dsh-image-studio-backup_20261109-121500.zip', { method: 'DELETE' })).status === 200 && (await get('/backups')).body.backups?.length === 2)

  console.log('local upscaler (Real-ESRGAN)')
  const upStatus = await get('/upscaler')
  check('upscaler status: found from the config, both models', upStatus.status === 200 && upStatus.body.available === true && upStatus.body.source === 'config' && upStatus.body.models?.join() === 'realesrgan-x4plus,realesrgan-x4plus-anime', JSON.stringify(upStatus.body))
  const upscale = (model, body = PNG, type = 'image/png') => fetch(`${base}/upscale?model=${model}`, { method: 'POST', headers: { 'content-type': type }, body })
  const upscaled = await upscale('realesrgan-x4plus')
  const upCall = (await readJsonl(upscalerLog).catch(() => [{}])).pop()
  const upscaledBytes = Buffer.from(await upscaled.arrayBuffer())
  check('upscale returns the PNG the model wrote', upscaled.status === 200 && upscaled.headers.get('content-type') === 'image/png' && upscaled.headers.get('x-image-width') === '1' && upscaledBytes.equals(PNG), `${upscaled.status} ${upscaled.headers.get('content-type')} w=${upscaled.headers.get('x-image-width')} ${upscaledBytes.toString().slice(0, 200)}`)
  check('upscale runs the model at 4x on the models folder, from the binary folder', (upCall.args ?? []).join(' ').includes('-n realesrgan-x4plus -s 4 -m ' + join(upscalerDir, 'models') + ' -f png') && upCall.cwd && realpathSync(upCall.cwd) === realpathSync(upscalerDir), JSON.stringify(upCall))
  check('upscale refuses unknown models', (await upscale('evil; rm -rf')).status === 400)
  check('upscale refuses a text/plain post (CORS simple request)', (await upscale('realesrgan-x4plus', PNG, 'text/plain')).status === 415)
  check('upscale refuses a body that is not an image', (await upscale('realesrgan-x4plus', Buffer.from('not an image at all'))).status === 400)
  const bigPng = Buffer.from(PNG)
  bigPng.writeUInt32BE(4096, 16)
  bigPng.writeUInt32BE(4096, 20)
  check('upscale refuses images over 2048 px', (await upscale('realesrgan-x4plus', bigPng)).status === 413)
  check('install refuses an install request that is not JSON', (await get('/upscaler/install', { method: 'POST', headers: { 'content-type': 'text/plain' }, body: '{}' })).status === 415)

  console.log('styles library')
  const imageLook = await vision({ kind: 'look', slides: [{ image: img }] })
  const lookCall = (await readJsonl(codexLog)).pop()
  check('style from image: Codex reads one image, palette hex-only, tags deduped', imageLook.status === 200 && imageLook.body.look?.name === 'Neon Noir' && imageLook.body.look.palette.join() === '#ff2bd6,#00e5ff' && imageLook.body.look.tags.join() === 'neon,night' && lookCall.images.length === 1 && /Do not describe the subject/.test(lookCall.stdin), JSON.stringify(imageLook.body))
  check('style from image needs an image', (await vision({ kind: 'look', slides: [] })).status === 400)
  llmAnswer = { text: '{"name":"Watercolor Neon","style":"loose watercolor washes, neon magenta glow","tags":["Watercolor","neon"]}', finish: { kind: 'stop' } }
  const mixed = await assist({ action: 'style_mix', options: { styles: [{ name: 'Watercolor', text: 'soft washes', weight: 70 }, { name: 'Neon', text: 'magenta glow', weight: 30 }] } })
  check('style mix returns one blended style', mixed.status === 200 && mixed.body.name === 'Watercolor Neon' && mixed.body.tags?.join() === 'watercolor,neon', JSON.stringify(mixed.body))
  check('style mix prompt lists weighted styles', utext(last()).includes('- 70% Watercolor: soft washes'))
  llmAnswer = { text: JSON.stringify(Array.from({ length: 7 }, (_, i) => ({ name: `S${i}`, style: 'a long enough style phrase', why: 'fits', tags: ['x'] }))), finish: { kind: 'stop' } }
  const suggested = await assist({ action: 'style_suggest', prompt: 'a fox in a forest' })
  check('style suggest returns up to 6 styles', suggested.status === 200 && suggested.body.styles?.length === 6 && suggested.body.styles[0].why === 'fits', JSON.stringify(suggested.body).slice(0, 200))
  check('style suggest needs a prompt', (await assist({ action: 'style_suggest', prompt: '' })).status === 400)
  llmAnswer = { text: JSON.stringify({ title: 'T', style: {}, slides: [{ kind: 'Cover', title: 'x', content: 'y' }] }), finish: { kind: 'stop' } }
  await assist({ action: 'deck_outline', prompt: 'deck', options: { count: 1, style: 'risograph print, two inks #ff4f00 and #2b59c3' } })
  check('outline uses a library style instead of the theme', sys(last()).includes('picked this visual style from their library') && sys(last()).includes('#2b59c3'))

  console.log('math in slides')
  llmAnswer = { text: JSON.stringify({ title: 'Fractions', style: {}, slides: [{ kind: 'Example', title: 'Add fractions', layout_type: 'bullets', content: 'Example: [Eq 1]', math: ['$1/2 + 1/3 = 5/6$', { expression: 'x^2 = 9' }, '', 7] }, { kind: 'Intro', title: 'Hi', content: 'x' }] }), finish: { kind: 'stop' } }
  const mathOutline = await assist({ action: 'deck_outline', prompt: 'fractions lesson', options: { count: 2 } })
  const mathSys = sys(last())
  check('outline keeps the math list (dollars stripped, objects read, junk dropped)', mathOutline.body?.slides?.[0]?.math?.join('|') === '1/2 + 1/3 = 5/6|x^2 = 9' && mathOutline.body.slides[1].math.length === 0, JSON.stringify(mathOutline.body?.slides))
  check('outline prompt asks for a math list, [Eq n] markers and checked calculations', /"math": a list of every equation/.test(mathSys) && /\[Eq 1\], \[Eq 2\]/.test(mathSys) && /Check every calculation twice/.test(mathSys) && /no LaTeX/.test(mathSys))
  llmAnswer = { text: JSON.stringify({ slides: [{ kind: 'Practice', title: 'Try it', content: '[Eq 1]', math: ['3/4 - 1/4 = 1/2'] }] }), finish: { kind: 'stop' } }
  await assist({ action: 'deck_continue', prompt: 'x', options: { add: 1 } })
  check('continue, retarget and rewrite carry the math rules', /Check every calculation twice/.test(sys(last())))
  llmAnswer = { text: JSON.stringify({ kind: 'Example', title: 'Fixed', content: '[Eq 1]', math: ['1/2 + 1/4 = 3/4'] }), finish: { kind: 'stop' } }
  const mathRewrite = await assist({ action: 'deck_rewrite', prompt: 'fix the sum', options: { slide: { title: 'x', math: ['1/2 + 1/4 = 2/6'] } } })
  check('rewrite returns the corrected math and sees the current math', mathRewrite.body?.slide?.math?.[0] === '1/2 + 1/4 = 3/4' && utext(last()).includes('2/6') && /Check every calculation twice/.test(sys(last())))
  llmAnswer = { text: JSON.stringify({ summary: 's', score: 5, fixes: [] }), finish: { kind: 'stop' } }
  await assist({ action: 'deck_critique', prompt: '', options: { deck: { title: 'F', slides: [{ ref: 'S1', kind: 'Example', title: 't', content: '[Eq 1]', math: ['1/2 + 1/4 = 2/6'] }] } } })
  check('critique sees the math and checks calculations first', utext(last()).includes('Math: [Eq 1] 1/2 + 1/4 = 2/6') && /Check every calculation/.test(sys(last())))
  llmAnswer = { text: JSON.stringify({ title: 'F', slides: [{ slide: 'S1', title: 'x', content: '[Eq 1]' }] }), finish: { kind: 'stop' } }
  await assist({ action: 'deck_translate', prompt: 'Arabic', options: { deck: { slides: [{ ref: 'S1', title: 't', content: '[Eq 1]' }] } } })
  check('translate keeps [Eq n] markers', /Keep every \[Eq 1\]/.test(sys(last())))
  await vision({ kind: 'text', slides: [{ image: img, expected: 'Math: [Eq 1] 1/2 + 1/3 = 5/6' }] })
  const mathVision = (await readJsonl(codexLog)).pop()
  check('text check proofreads math symbol by symbol', /symbol by symbol/.test(mathVision.stdin) && /top and bottom swapped/.test(mathVision.stdin) && mathVision.args.includes('--output-schema'))

  console.log('document import')
  const viaRoute = await get('/import', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ url: 'http://localhost:9/x' }) })
  check('import route refuses local links with 400', viaRoute.status === 400, JSON.stringify(viaRoute.body))
  const notPdf = await get('/import', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ pdf: Buffer.from('hello').toString('base64') }) })
  check('import route refuses a non-PDF file', notPdf.status === 400, JSON.stringify(notPdf.body))
  const metadataUrl = await get('/import', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ url: 'http://169.254.169.254/latest' }) })
  check('import route refuses the metadata address with 400', metadataUrl.status === 400, JSON.stringify(metadataUrl.body))
  const fileUrl = await get('/import', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ url: 'file:///etc/passwd' }) })
  check('import route refuses non-http links with 400', fileUrl.status === 400 && /http/.test(fileUrl.body?.error), JSON.stringify(fileUrl.body))
  check('import refuses text/plain posts', (await get('/import', { method: 'POST', headers: { 'content-type': 'text/plain' }, body: '{}' })).status === 415)

  console.log('inbox (DSH chat tool dropped)')
  const emptyInbox = await get('/inbox')
  checkDiff('inbox is empty without a chat tool', emptyInbox.status === 200 && Array.isArray(emptyInbox.body.items) && emptyInbox.body.items.length === 0, JSON.stringify(emptyInbox.body), 'D4 no DSH chat tool')
  await get('/profiles', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ id: 'default-openai', baseUrl: `http://127.0.0.1:${upstreamPort}/` }) })
  const forInbox = await get('/generate', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ prompt: 'a tiny lighthouse icon' }) })
  const inboxImageName = forInbox.body.task?.images?.[0]?.url?.split('/').pop()
  const createdAt = Date.now()
  await writeFile(join(dataDir, 'chat-images.json'), JSON.stringify([{ id: 'chat-1', prompt: 'a tiny lighthouse icon', image: inboxImageName, size: '1024x1024', createdAt }]))
  const inbox = await get('/inbox')
  checkDiff('inbox lists what chat-images.json holds', inbox.body.items?.length === 1 && inbox.body.items[0].prompt === 'a tiny lighthouse icon' && /^[a-f0-9]{64}\.png$/.test(inbox.body.items[0].image), JSON.stringify(inbox.body), 'D4 file written by the test, not the chat tool')
  const inboxImage = await fetch(`${base}/image/${inbox.body.items?.[0]?.image}`)
  check('inbox image is served', inboxImage.status === 200 && inboxImage.headers.get('content-type') === 'image/png')
  check('inbox since filters', (await get(`/inbox?since=${createdAt}`)).body.items?.length === 0 && (await get(`/inbox?since=${createdAt - 1}`)).body.items?.length === 1)

  // ---------------------------------------------------------------------------
  console.log('NEW: text model settings (/settings/llm)')
  const llmView = await req(`${origin}${SETTINGS_ROUTE}/llm`)
  check('GET /settings/llm -> stored fields, key masked', llmView.status === 200 && llmView.body.preset === 'deepseek' && llmView.body.provider === 'deepseek' && llmView.body.baseUrl === llmBase && llmView.body.model === 'deepseek-test' && llmView.body.reasoningEfforts?.join() === 'minimal,high' && llmView.body.headers?.['X-Title'] === 'Parity' && llmView.body.hasKey === true && llmView.body.keyHint === 'sk-••••cdef' && llmView.body.apiKey === undefined && !JSON.stringify(llmView.body).includes(LLM_KEY), JSON.stringify(llmView.body))
  check('GET /settings/llm has exactly the documented keys', Object.keys(llmView.body).sort().join() === ['baseUrl', 'hasKey', 'headers', 'keyHint', 'model', 'preset', 'provider', 'reasoningEfforts'].join(), Object.keys(llmView.body).join())
  check('POST /settings/llm text/plain -> 415', (await req(`${origin}${SETTINGS_ROUTE}/llm`, { method: 'POST', headers: { 'content-type': 'text/plain' }, body: '{"model":"x"}' })).status === 415)
  check('POST /settings/llm/test text/plain -> 415', (await req(`${origin}${SETTINGS_ROUTE}/llm/test`, { method: 'POST', headers: { 'content-type': 'text/plain' }, body: '{}' })).status === 415)
  const ftp = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { baseUrl: 'ftp://example.com' })
  check('POST /settings/llm non-http baseUrl -> 400', ftp.status === 400 && typeof ftp.body.error === 'string', JSON.stringify(ftp))
  const junkUrl = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { baseUrl: 'not a url' })
  check('POST /settings/llm unparsable baseUrl -> 400', junkUrl.status === 400, JSON.stringify(junkUrl))
  check('POST /settings/llm bad reasoningEfforts -> 400', (await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { reasoningEfforts: 'high' })).status === 400)
  check('POST /settings/llm bad header -> 400', (await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { headers: { 'Bad Header': 'x' } })).status === 400)
  // Like the plugin's readJson + field checks: JSON that is not an object sets nothing.
  const arrayBody = await req(`${origin}${SETTINGS_ROUTE}/llm`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '[1,2]' })
  check('POST /settings/llm non-object JSON changes nothing', arrayBody.status === 200 && arrayBody.body.baseUrl === llmBase && arrayBody.body.hasKey === true, JSON.stringify(arrayBody))
  const malformed = await req(`${origin}${SETTINGS_ROUTE}/llm`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"model":' })
  // The plugin's readBody throws "request body must be JSON" without a status, which its routes answer as 500.
  check('POST /settings/llm malformed JSON -> 500 "request body must be JSON" (plugin readBody parity)', malformed.status === 500 && malformed.body?.error === 'request body must be JSON', JSON.stringify(malformed))
  const malformedApi = await get('/profiles', { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"id":' })
  check('POST /api/profiles malformed JSON -> 500 "request body must be JSON" (plugin parity)', malformedApi.status === 500 && malformedApi.body?.error === 'request body must be JSON', JSON.stringify(malformedApi))
  check('rejected POST changed nothing', (await req(`${origin}${SETTINGS_ROUTE}/llm`)).body.baseUrl === llmBase)
  const modelOnly = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { model: 'deepseek-test-2' })
  check('POST /settings/llm with only model keeps the key and other fields', modelOnly.status === 200 && modelOnly.body.model === 'deepseek-test-2' && modelOnly.body.hasKey === true && modelOnly.body.keyHint === 'sk-••••cdef' && modelOnly.body.baseUrl === llmBase, JSON.stringify(modelOnly.body))
  const emptyKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { apiKey: '', model: 'deepseek-test' })
  check('POST /settings/llm with empty apiKey keeps the key', emptyKey.status === 200 && emptyKey.body.hasKey === true && emptyKey.body.keyHint === 'sk-••••cdef', JSON.stringify(emptyKey.body))
  const assistAfter = await get('/assist')
  check('model change applies without a restart', assistAfter.body.model === 'deepseek-test', JSON.stringify(assistAfter.body))
  const shortKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { apiKey: 'short' })
  check('short key hint is ••••', shortKey.body.keyHint === '••••' && shortKey.body.hasKey === true, JSON.stringify(shortKey.body))
  const cleared = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { apiKey: null })
  check('POST /settings/llm apiKey null clears the key', cleared.status === 200 && cleared.body.hasKey === false && cleared.body.keyHint === '', JSON.stringify(cleared.body))
  llmAnswer = { text: 'OK', finish: { kind: 'stop' } }
  await assist({ action: 'surprise', prompt: '' })
  check('no key -> no Authorization header sent', llmHeaders[llmHeaders.length - 1].authorization === undefined, String(llmHeaders[llmHeaders.length - 1].authorization))
  const restored = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { apiKey: `  ${LLM_KEY}  ` })
  check('POST /settings/llm stores a trimmed key', restored.body.keyHint === 'sk-••••cdef' && JSON.parse(await readFile(settingsFile, 'utf8')).llm?.apiKey === LLM_KEY, JSON.stringify(restored.body))
  if (process.platform !== 'win32') check('settings.json is private (0600) after a save', (statSync(settingsFile).mode & 0o777) === 0o600, (statSync(settingsFile).mode & 0o777).toString(8))
  const onDisk = JSON.parse(await readFile(settingsFile, 'utf8'))
  check('settings.json keeps the other pre-written fields', onDisk.codexBin === codexBin && onDisk.upscalerBin === upscalerBin && onDisk.backupKeep === 2 && onDisk.llm?.headers?.['X-Title'] === 'Parity', JSON.stringify(onDisk).slice(0, 300))

  console.log('NEW: /settings/llm/test')
  llmAnswer = { text: 'OK', finish: { kind: 'stop' } }
  const callsBefore = llmCalls.length
  const tst = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, {})
  const testCall = last()
  check('test with stored settings -> ok', tst.status === 200 && tst.body.ok === true && tst.body.status === 200 && typeof tst.body.latencyMs === 'number' && /Connected/.test(tst.body.detail) && tst.body.model === 'deepseek-test', JSON.stringify(tst.body))
  check('test sends one small non-streamed request with the least effort', llmCalls.length === callsBefore + 1 && testCall.stream === false && testCall.max_tokens === 16 && testCall.reasoning_effort === 'minimal' && llmHeaders[llmHeaders.length - 1].authorization === `Bearer ${LLM_KEY}`, JSON.stringify(testCall))
  const tstOverride = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { model: 'other-model' })
  check('test overrides are used but not saved', tstOverride.body.ok === true && last().model === 'other-model' && (await req(`${origin}${SETTINGS_ROUTE}/llm`)).body.model === 'deepseek-test', JSON.stringify(tstOverride.body))
  const tstBadKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { apiKey: 'sk-bad-key' })
  check('test with a bad key -> ok false, status 401, provider message', tstBadKey.status === 200 && tstBadKey.body.ok === false && tstBadKey.body.status === 401 && /Authentication Fails/.test(tstBadKey.body.detail), JSON.stringify(tstBadKey.body))
  check('a bad key in a test is not saved', (await req(`${origin}${SETTINGS_ROUTE}/llm`)).body.keyHint === 'sk-••••cdef')
  // The stored key is only sent to the stored base URL: testing another address needs its own key.
  const altBase = `http://127.0.0.1:${llmPort}/alt/v1`
  const callsBeforeAlt = llmCalls.length
  const tstAltNoKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: altBase })
  check('test of another address without a key -> 400, stored key not sent', tstAltNoKey.status === 400 && /only sent to the saved base URL/.test(tstAltNoKey.body?.error ?? '') && llmCalls.length === callsBeforeAlt, JSON.stringify(tstAltNoKey))
  const tstAltKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: altBase, apiKey: 'sk-alt-key' })
  check('test of another address with its own key -> sends that key only', tstAltKey.status === 200 && tstAltKey.body.ok === true && llmCalls.length === callsBeforeAlt + 1 && llmHeaders[llmHeaders.length - 1].authorization === 'Bearer sk-alt-key', JSON.stringify(tstAltKey.body))
  const tstSlash = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: `${llmBase}/` })
  check('test of the stored address with a trailing slash uses the stored key', tstSlash.status === 200 && tstSlash.body.ok === true && llmHeaders[llmHeaders.length - 1].authorization === `Bearer ${LLM_KEY}`, JSON.stringify(tstSlash))
  check('alternate-address tests are not saved', (await req(`${origin}${SETTINGS_ROUTE}/llm`)).body.baseUrl === llmBase && (await req(`${origin}${SETTINGS_ROUTE}/llm`)).body.keyHint === 'sk-••••cdef')
  const tstDown = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: 'http://127.0.0.1:9/v1', apiKey: 'sk-down-key' })
  check('test with an unreachable server -> ok false with a detail', tstDown.status === 200 && tstDown.body.ok === false && typeof tstDown.body.detail === 'string' && tstDown.body.detail.length > 0, JSON.stringify(tstDown.body))
  const tstEmptyNoKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: '' })
  check('test with no base URL and no key -> ok false, NOT_CONFIGURED (nothing to send the key to)', tstEmptyNoKey.status === 200 && tstEmptyNoKey.body.ok === false && tstEmptyNoKey.body.detail === NOT_CONFIGURED, JSON.stringify(tstEmptyNoKey))
  const tstOtherNoKey = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: 'http://127.0.0.1:9/v1' })
  check('test of another address without a key -> 400 (stored key kept to its address)', tstOtherNoKey.status === 400, JSON.stringify(tstOtherNoKey))
  const tstEmpty = await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: '', apiKey: 'sk-any-key' })
  check('test with no base URL -> ok false, NOT_CONFIGURED', tstEmpty.status === 200 && tstEmpty.body.ok === false && tstEmpty.body.detail === NOT_CONFIGURED, JSON.stringify(tstEmpty.body))
  check('test with an ftp base URL -> 400', (await postJson(`${origin}${SETTINGS_ROUTE}/llm/test`, { baseUrl: 'ftp://x' })).status === 400)

  console.log('NEW: no text model configured')
  const unset = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { baseUrl: '' })
  check('clearing the base URL is allowed', unset.status === 200 && unset.body.baseUrl === '', JSON.stringify(unset.body))
  const assistOff = await get('/assist')
  checkDiff('GET /assist -> available false with the setup hint', assistOff.status === 200 && assistOff.body.available === false && assistOff.body.reason === NOT_CONFIGURED, JSON.stringify(assistOff.body), 'D3 reason was "DeepSeek is only available inside DeepSeek Harness"')
  const assistOffPost = await assist({ action: 'enhance', prompt: 'x' })
  checkDiff('POST /assist -> 503 with the setup hint', assistOffPost.status === 503 && assistOffPost.body?.error === NOT_CONFIGURED, JSON.stringify(assistOffPost), 'D3')
  const agentOff = await req(`${origin}${SETTINGS_ROUTE}/agent`)
  check('GET /settings/agent -> available false, model null, token kept', agentOff.body.available === false && agentOff.body.model === null && agentOff.body.token === codexInfo.token, JSON.stringify(agentOff.body))
  const chatOff = await chat({ input: 'hi' })
  const chatOffBody = await chatOff.json().catch(() => null)
  checkDiff('chat bridge -> 503 with the setup hint', chatOff.status === 503 && chatOffBody?.error?.message === NOT_CONFIGURED, `${chatOff.status} ${JSON.stringify(chatOffBody)}`, 'D3 was "The DSH model is only available inside DeepSeek Harness"')
  const modelOff = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { baseUrl: llmBase, model: '' })
  check('base URL without a model is still "not configured"', modelOff.status === 200 && (await get('/assist')).body.available === false)
  const back = await postJson(`${origin}${SETTINGS_ROUTE}/llm`, { baseUrl: llmBase, model: 'deepseek-test' })
  check('restoring the text model makes assist available again', back.status === 200 && (await get('/assist')).body.available === true)

  console.log('NEW: extra /settings fields')
  const general = await req(`${origin}${SETTINGS_ROUTE}`)
  const g = general.body
  check('GET /settings keeps the plugin fields', g.proxyTarget === echoBase && g.appRoute === APP_ROUTE && g.proxyRoute === PROXY_ROUTE && g.codexRoute === CODEX_ROUTE && g.codexBin === codexBin && typeof g.pluginVersion === 'string', JSON.stringify(g))
  check('GET /settings adds codexHome, backupDir, backupKeep, dataDir, appName, version', g.codexHome === codexHome && g.backupDir === backupDir && g.backupKeep === 2 && g.dataDir === dataDir && g.appName === 'Image Studio' && typeof g.version === 'string' && g.version.length > 0, JSON.stringify(g))
  check('backupDir relative -> 400', (await postJson(`${origin}${SETTINGS_ROUTE}`, { backupDir: 'relative/backups' })).status === 400)
  const defaultDir = await postJson(`${origin}${SETTINGS_ROUTE}`, { backupDir: '' })
  check('backupDir empty -> the default folder', defaultDir.status === 200 && defaultDir.body.backupDir === defaultBackups, JSON.stringify(defaultDir.body))
  check('GET /backups follows the default folder', (await get('/backups')).body.dir === defaultBackups)
  const otherDir = join(root, 'other-backups')
  const setDir = await postJson(`${origin}${SETTINGS_ROUTE}`, { backupDir: otherDir })
  check('backupDir absolute -> stored', setDir.status === 200 && setDir.body.backupDir === otherDir && (await req(`${origin}${SETTINGS_ROUTE}`)).body.backupDir === otherDir, JSON.stringify(setDir.body))
  const savedToOther = await putBackup('dsh-image-studio-backup_20261110-101500.zip')
  check('backups are saved to the new folder', savedToOther.status === 200 && savedToOther.body.path === join(otherDir, 'dsh-image-studio-backup_20261110-101500.zip'), JSON.stringify(savedToOther.body))
  await postJson(`${origin}${SETTINGS_ROUTE}`, { backupDir })
  for (const [value, label] of [[0, '0'], [101, '101'], [2.5, '2.5'], ['x', '"x"'], [null, 'null']]) {
    const r = await postJson(`${origin}${SETTINGS_ROUTE}`, { backupKeep: value })
    check(`backupKeep ${label} -> 400`, r.status === 400, JSON.stringify(r))
  }
  const keep5 = await postJson(`${origin}${SETTINGS_ROUTE}`, { backupKeep: 5 })
  check('backupKeep 5 -> stored', keep5.status === 200 && keep5.body.backupKeep === 5 && (await req(`${origin}${SETTINGS_ROUTE}`)).body.backupKeep === 5, JSON.stringify(keep5.body))
  const keep100 = await postJson(`${origin}${SETTINGS_ROUTE}`, { backupKeep: 100 })
  check('backupKeep 100 -> stored', keep100.status === 200 && keep100.body.backupKeep === 100, JSON.stringify(keep100.body))
  await postJson(`${origin}${SETTINGS_ROUTE}`, { backupKeep: 2 })
  check('codexHome relative -> 400', (await postJson(`${origin}${SETTINGS_ROUTE}`, { codexHome: 'rel/home' })).status === 400)
  const home2 = join(root, 'codex-home-2')
  const setHome = await postJson(`${origin}${SETTINGS_ROUTE}`, { codexHome: home2 })
  check('codexHome absolute -> stored and used by the probe', setHome.status === 200 && setHome.body.codexHome === home2 && (await req(`${origin}${SETTINGS_ROUTE}/codex`)).body.codexHome === home2, JSON.stringify(setHome.body))
  await postJson(`${origin}${SETTINGS_ROUTE}`, { codexHome })
  const goodBin = await postJson(`${origin}${SETTINGS_ROUTE}`, { codexBin })
  check('codexBin absolute codex path -> stored', goodBin.status === 200 && goodBin.body.codexBin === codexBin, JSON.stringify(goodBin.body))
  check('proxyTarget still stored after the other fields', (await req(`${origin}${SETTINGS_ROUTE}`)).body.proxyTarget === echoBase)
  check('unknown settings sub-path GET falls back to the general view', (await req(`${origin}${SETTINGS_ROUTE}/nothing`)).status === 200)

  console.log('NEW: security')
  const wrongHost = await new Promise((resolve) => {
    const r = httpRequest({ host: '127.0.0.1', port, path: `${ROUTE_PREFIX}/profiles`, headers: { host: `evil.example:${port}` } }, (res) => {
      res.resume()
      resolve(res.statusCode)
    })
    r.on('error', () => resolve(-1))
    r.end()
  })
  check('a foreign Host header -> 403 (DNS rebinding)', wrongHost === 403, String(wrongHost))
  const localhostHost = await new Promise((resolve) => {
    const r = httpRequest({ host: '127.0.0.1', port, path: `${ROUTE_PREFIX}/profiles`, headers: { host: `localhost:${port}` } }, (res) => {
      res.resume()
      resolve(res.statusCode)
    })
    r.on('error', () => resolve(-1))
    r.end()
  })
  check('Host localhost:<port> is accepted', localhostHost === 200, String(localhostHost))
  check('shell page is served at /', (await fetch(`${origin}/`)).status === 200)

  console.log('logs')
  check('server logged its mount point', /mounted \/plugins\/dsh-gpt-image-playground\/api/.test(serverLog), serverLog.slice(0, 300))
} catch (error) {
  console.log(`  FAIL harness error: ${error?.stack ?? error}`)
  failures.push(`harness error: ${error?.message ?? error}`)
} finally {
  killChild()
  for (const server of servers) server.close()
  servers.forEach((s) => s.closeAllConnections?.())
  if (!process.env.PARITY_KEEP) await rm(root, { recursive: true, force: true })
}

console.log('\ndeliberate differences from the plugin:')
for (const line of [...new Set(differences)]) console.log(`  - ${line}`)
console.log('  - skipped (JS library checks, covered by Rust golden tests): pure responsesToDsh conversion, visionRequest wording, liftMath, imageSize/imageExtension, resolveUpscaler/installUpscaler/runUpscale, createLimiter queue, isPrivateAddress, htmlToText, importUrl, the DSH chat tool (image_studio_generate)')
if (failures.length > 0) {
  console.log(`\n${failures.length} failure(s): ${failures.join(', ')}`)
  process.exit(1)
}
console.log('\nall checks passed')

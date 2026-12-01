#!/usr/bin/env node
/**
 * Refresh app/ from the DeepSeek Harness plugin's vendor-app build.
 *
 *   node scripts/sync-frontend.mjs [--from <vendor-app dir>] [--dry-run]
 *
 * 1. Copies the build into a temporary folder next to app/.
 * 2. Applies a short list of exact string rewrites to user-visible text that
 *    names DeepSeek Harness / DSH (see REWRITES). Identifiers, storage keys and
 *    profile ids (`dsh-agent-chat`, `dsh-codex-cli`, `dsh-gipg-*`, ...) are never
 *    touched: every rewrite is an exact string literal, usually with a little of
 *    the surrounding code so it cannot match anything else.
 * 3. Prints each rewrite's match count. A rewrite that matches nothing fails the
 *    run (the frontend changed and the list needs updating); app/ is then left
 *    exactly as it was.
 * 4. Gives every content-hashed asset whose bytes changed a new name, and
 *    updates every reference to it (see renameChanged). The server lets the web
 *    view cache `name-HASH.js` files for a year, so an edited file must never keep
 *    its old name: an updated app would otherwise keep running the cached old code.
 * 5. Replaces the studio's offline service worker with one that removes itself
 *    (see RETIRED_SERVICE_WORKER) and stops the app from registering it.
 * 6. Swaps the new folder in and regenerates shell/fonts.css, which points the
 *    shell page at the app's bundled Inter font (the file names carry build hashes).
 *
 * No dependencies beyond Node 18+.
 */

import { cpSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { dirname, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const DEFAULT_FROM = join(ROOT, '../dsh-plugins/dsh-gpt-image-playground/vendor-app')
const APP_DIR = join(ROOT, 'app')
const SHELL_FONTS = join(ROOT, 'shell', 'fonts.css')
/** Where the server mounts app/ (kept byte-for-byte from the plugin). */
const APP_ROUTE = '/plugins/dsh-gpt-image-playground/app'

/** Where the text model is configured in the desktop app (the avatar menu item is renamed below). */
const SETUP = 'your avatar menu (top right) → Settings… → Text model'

/**
 * Exact rewrites. `files` picks the targets: 'js' = every assets/*.js file,
 * 'html' = index.html. Each entry must match at least once.
 */
const REWRITES = [
  // Never run the upstream app's own Tauri desktop mode. Tauri defines a
  // non-configurable `window.isTauri = true` in the main frame, and on Windows
  // (WebView2) in every subframe too, so the studio iframe would believe it is the
  // upstream Tauri build and send its HTTP requests and `skill_info`/`proxy_get`/...
  // through Tauri commands this app does not have ("not allowed by ACL", requests
  // that never leave the window). `isTauri()` from @tauri-apps/api is the only
  // place the app reads the flag.
  { files: 'js', from: 'return!!(globalThis||window).isTauri}', to: 'return!1}' },
  // No offline service worker in the desktop app: it served the studio page and its
  // assets cache-first under a cache name that never changed, so an updated app kept
  // running the old code. sw.js itself is replaced by RETIRED_SERVICE_WORKER, which
  // removes the worker that earlier versions registered.
  {
    files: 'js',
    from: '"serviceWorker"in navigator&&window.addEventListener("load",()=>{navigator.serviceWorker.register("./sw.js")',
    to: '!1&&window.addEventListener("load",()=>{navigator.serviceWorker.register("./sw.js")',
  },
  // Host menu entry: the shell's settings panel now holds the text model too.
  { files: 'js', from: 'children:"Codex CLI & API proxy…"', to: 'children:"Settings…"' },
  { files: 'html', from: '<title>DSH Image Studio</title>', to: '<title>Image Studio</title>' },
  // The start page's Codex CLI "Connect" opens that section of the panel (the
  // plugin's host panel held only Codex and the proxy; this one starts on Text model).
  {
    files: 'js',
    from: '"Connect":void 0,onAction:()=>window.parent.postMessage({type:"dsh-gipg:open-host-settings"},"*")',
    to: '"Connect":void 0,onAction:()=>window.parent.postMessage({type:"dsh-gipg:open-host-settings",section:"codex"},"*")',
  },

  // "Only inside DeepSeek Harness" messages.
  {
    files: 'js',
    from: '"Prompt tools run on your DSH model, so they only work inside DeepSeek Harness"',
    to: `"Prompt tools need a text model: open ${SETUP}"`,
  },
  {
    files: 'js',
    from: 'or open the studio inside DeepSeek Harness to get the "Codex CLI (ChatGPT)" profile.',
    to: 'or set up Codex CLI in your avatar menu (top right) → Settings… to get the "Codex CLI (ChatGPT)" profile.',
  },
  {
    files: 'js',
    from: 'name:"DSH model (Agent chat)",description:"Agent chat runs on the model selected in DeepSeek Harness.',
    to: 'name:"Text model (Agent chat)",description:"Agent chat runs on the text model set in Settings… → Text model.',
  },
  {
    files: 'js',
    from: '"Open the studio inside DeepSeek Harness to use Assist and the Agent."',
    to: '"Set up a text model (avatar menu → Settings…) to use Assist and the Agent."',
  },
  // Start page setup row (its description also shows the text model's balance).
  { files: 'js', from: 'name:"DSH model",desc:', to: 'name:"Text model",desc:' },
  { files: 'js', from: '`Backups are only available inside DeepSeek Harness (${', to: '`Could not reach the backup service (${' },
  {
    files: 'js',
    from: '"Campaign planning uses the DSH model: open the studio inside DeepSeek Harness."',
    to: `"Campaign planning uses the text model: set one up in ${SETUP}."`,
  },
  {
    files: 'js',
    from: '"Briefs are written by the model selected in DeepSeek Harness. Change it in DSH."',
    to: '"Briefs are written by the text model. Change it in Settings… → Text model."',
  },
  {
    files: 'js',
    from: '"Slides need the DeepSeek model, which is only available inside DeepSeek Harness."',
    to: `"Slides need a text model: set one up in ${SETUP}."`,
  },
  {
    files: 'js',
    from: '"Writing questions from a brief uses the DSH model: open the studio inside DeepSeek Harness."',
    to: `"Writing questions from a brief uses the text model: set one up in ${SETUP}."`,
  },
  {
    files: 'js',
    from: '"The prompt check uses Codex CLI through the DSH app, so it is not available in this window."',
    to: '"The prompt check uses Codex CLI through the Image Studio app, so it is not available in this window."',
  },

  // "DSH model" as a label.
  { files: 'js', from: '?"DSH model":', to: '?"Text model":' },
  // Connections card row; minified names change between builds, so match around them.
  { files: 'js', from: '("DSH model",', to: '("Text model",' },
  { files: 'js', from: '?"Connected":"Not in DSH")', to: '?"Connected":"Not set up")' },
  { files: 'js', from: 'reason:"Checking the DSH model…"', to: 'reason:"Checking the text model…"' },
  { files: 'js', from: ':"Runs on your DSH model"', to: ':"Runs on your text model"' },
  { files: 'js', from: '??"DSH model"', to: '??"Text model"' },
  { files: 'js', from: '"Three alternative copy options from the DSH model"', to: '"Three alternative copy options from the text model"' },
  { files: 'js', from: 'title:"Ask the DSH model to change', to: 'title:"Ask the text model to change' },
  { files: 'js', from: '??"the DSH model"', to: '??"the text model"' },

  // The DSH chat tool is gone; the inbox stays.
  { files: 'js', from: '"Added an image from DSH chat"', to: '"Added an image from the inbox"' },
  { files: 'js', from: ' images from DSH chat`', to: ' images from the inbox`' },
  { files: 'js', from: 'apiProfileName:"DSH chat (Codex CLI)"', to: 'apiProfileName:"Inbox (Codex CLI)"' },

  // Product name in exported files.
  { files: 'js', from: '"# Made with DSH Image Studio LUT Studio"', to: '"# Made with Image Studio LUT Studio"' },
  { files: 'js', from: 'qt("DSH Slides")', to: 'qt("Image Studio Slides")' },
  { files: 'js', from: 'qt("DSH Notes")', to: 'qt("Image Studio Notes")' },
  { files: 'js', from: '<dc:creator>DSH Image Studio</dc:creator>', to: '<dc:creator>Image Studio</dc:creator>' },
  { files: 'js', from: '<Application>DSH Image Studio</Application>', to: '<Application>Image Studio</Application>' },
  { files: 'js', from: '<meta name="generator" content="DSH Image Studio">', to: '<meta name="generator" content="Image Studio">' },

  // "DeepSeek" meaning "the text model".
  {
    files: 'js',
    from: '"DeepSeek gives each new generation a short title and tags; search matches them too."',
    to: '"The text model gives each new generation a short title and tags; search matches them too."',
  },
  { files: 'js', from: '`DeepSeek request failed (${', to: '`Text model request failed (${' },
  { files: 'js', from: '"Why did this fail? Fix it with DeepSeek"', to: '"Why did this fail? Fix it with the text model"' },
  { files: 'js', from: '"DeepSeek is reading the error…"', to: '"The text model is reading the error…"' },
  { files: 'js', from: 'title:"DeepSeek plans 4 versions', to: 'title:"The text model plans 4 versions' },
  { files: 'js', from: 'message:"DeepSeek writes every brief again.', to: 'message:"The text model writes every brief again.' },
  { files: 'js', from: 'title:"DeepSeek writes a new slide that goes right after this one"', to: 'title:"The text model writes a new slide that goes right after this one"' },
  { files: 'js', from: 'DeepSeek writes the questions, every arithmetic answer', to: 'The text model writes the questions, every arithmetic answer' },
  { files: 'js', from: 'Error("DeepSeek returned no translated slides")', to: 'Error("The text model returned no translated slides")' },
]

/**
 * app/sw.js. Earlier versions registered the studio's own offline worker, which
 * keeps answering from its cache until the browser installs a new sw.js. This one
 * takes over at once, deletes every cache, unregisters itself and reloads the pages
 * it controlled, so they load the current build from the server. It has no fetch
 * handler: while it is briefly active, every request goes to the network.
 */
const RETIRED_SERVICE_WORKER = `// Generated by scripts/sync-frontend.mjs. Image Studio needs no offline service
// worker; this one removes the worker earlier versions registered, with its caches.
self.addEventListener('install', () => self.skipWaiting())
self.addEventListener('activate', (event) => {
  event.waitUntil(
    (async () => {
      for (const key of await caches.keys()) await caches.delete(key)
      await self.registration.unregister()
      const pages = await self.clients.matchAll({ type: 'window' })
      for (const page of pages) page.navigate(page.url).catch(() => {})
    })(),
  )
})
`

/** `name-HASH.ext` as Vite writes it (8-character hash); the server caches these forever. */
const HASHED_NAME = /^(.*)-([A-Za-z0-9_-]{8})\.([a-z0-9]+)$/
const TEXT_EXT = /\.(?:js|css|html|json|webmanifest|svg)$/

/**
 * Rename every content-hashed asset whose bytes differ from the build, plus every
 * hashed asset that refers to a renamed one (its bytes change too), and rewrite all
 * references in index.html, sw.js and the other assets. Vite chunks import each
 * other in cycles, so the new hashes come from one tag over all the changed files
 * rather than from each file's own bytes; the same build and rewrites always give
 * the same names. `files` maps changed paths to their new text and is updated in place.
 */
function renameChanged(dir, files) {
  const assets = join(dir, 'assets')
  const textFiles = [join(dir, 'index.html'), join(dir, 'sw.js'), join(dir, 'manifest.webmanifest'), ...readdirSync(assets).filter((name) => TEXT_EXT.test(name)).map((name) => join(assets, name))].filter((file) => existsSync(file))
  const textOf = (file) => files.get(file) ?? readFileSync(file, 'utf8')
  const hashedChanged = (file) => dirname(file) === assets && HASHED_NAME.test(relative(assets, file))
  const renamed = new Set([...files.keys()].filter(hashedChanged).map((file) => relative(assets, file)))
  for (let grew = true; grew; ) {
    grew = false
    for (const file of textFiles) {
      const name = relative(assets, file)
      if (dirname(file) !== assets || renamed.has(name) || !HASHED_NAME.test(name)) continue
      const text = textOf(file)
      if ([...renamed].some((other) => text.includes(other))) {
        renamed.add(name)
        grew = true
      }
    }
  }
  if (renamed.size === 0) return new Map()
  const tag = createHash('sha256')
  for (const name of [...renamed].sort()) tag.update(name).update('\0').update(textOf(join(assets, name))).update('\0')
  const tagHex = tag.digest('hex')
  const existing = new Set(readdirSync(assets))
  const names = new Map()
  for (const name of [...renamed].sort()) {
    const [, stem, hash, ext] = name.match(HASHED_NAME)
    const fresh = createHash('sha256').update(`${hash}:${tagHex}`).digest('base64url').replace(/[-_]/g, 'x').slice(0, 8)
    const next = `${stem}-${fresh}.${ext}`
    if (existing.has(next) || [...names.values()].includes(next)) throw new Error(`renamed asset ${next} already exists`)
    names.set(name, next)
  }
  // Longest first, so no name is replaced inside a longer one.
  const order = [...names.keys()].sort((a, b) => b.length - a.length)
  for (const file of textFiles) {
    let text = textOf(file)
    let touched = false
    for (const from of order) {
      if (!text.includes(from)) continue
      text = text.split(from).join(names.get(from))
      touched = true
    }
    if (touched) files.set(file, text)
  }
  for (const [from, to] of names) {
    const source = join(assets, from)
    const text = files.get(source)
    files.delete(source)
    if (text !== undefined) files.set(join(assets, to), text)
    else writeFileSync(join(assets, to), readFileSync(source))
    rmSync(source)
  }
  return names
}

function parseArgs(argv) {
  const options = { from: DEFAULT_FROM, dryRun: false }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    if (arg === '--from') {
      const value = argv[index + 1]
      if (!value) throw new Error('--from needs a path')
      options.from = resolve(value)
      index += 1
    } else if (arg.startsWith('--from=')) {
      options.from = resolve(arg.slice('--from='.length))
    } else if (arg === '--dry-run') {
      options.dryRun = true
    } else if (arg === '--help' || arg === '-h') {
      console.log('usage: node scripts/sync-frontend.mjs [--from <vendor-app dir>] [--dry-run]')
      process.exit(0)
    } else {
      throw new Error(`unknown argument: ${arg}`)
    }
  }
  return options
}

/** Occurrences of `needle` in `haystack` (non-overlapping). */
function countOf(haystack, needle) {
  let count = 0
  let at = haystack.indexOf(needle)
  while (at !== -1) {
    count += 1
    at = haystack.indexOf(needle, at + needle.length)
  }
  return count
}

function targetFiles(dir, kind) {
  if (kind === 'html') return [join(dir, 'index.html')]
  const assets = join(dir, 'assets')
  return readdirSync(assets)
    .filter((name) => name.endsWith('.js'))
    .sort()
    .map((name) => join(assets, name))
}

/**
 * Apply every rewrite to the files under `dir` in memory. Returns the changed
 * file contents and whether every rewrite matched.
 */
function applyRewrites(dir) {
  const contents = new Map()
  const read = (file) => {
    if (!contents.has(file)) contents.set(file, readFileSync(file, 'utf8'))
    return contents.get(file)
  }
  const changed = new Set()
  let ok = true
  const width = String(REWRITES.length).length
  REWRITES.forEach((rewrite, index) => {
    let total = 0
    const where = []
    for (const file of targetFiles(dir, rewrite.files)) {
      const text = read(file)
      const count = countOf(text, rewrite.from)
      if (count === 0) continue
      total += count
      where.push(relative(dir, file))
      contents.set(file, text.split(rewrite.from).join(rewrite.to))
      changed.add(file)
    }
    const label = `${String(index + 1).padStart(width)}. ${JSON.stringify(rewrite.from.slice(0, 70))}${rewrite.from.length > 70 ? '…' : ''}`
    if (total === 0) {
      ok = false
      console.log(`  FAIL ${label}: 0 matches`)
    } else {
      console.log(`  ok   ${label}: ${total} match${total === 1 ? '' : 'es'} (${where.join(', ')})`)
    }
  })
  return { ok, files: new Map([...changed].map((file) => [file, contents.get(file)])) }
}

/** Remaining DSH / DeepSeek mentions after the rewrites, for a human to review. */
function reportLeftovers(dir, files) {
  const pattern = /\bDSH\b|DeepSeek/g
  let found = 0
  for (const file of [...targetFiles(dir, 'js'), ...targetFiles(dir, 'html')]) {
    const text = files.get(file) ?? readFileSync(file, 'utf8')
    for (const match of text.matchAll(pattern)) {
      found += 1
      const start = Math.max(0, match.index - 50)
      console.log(`  note ${relative(dir, file)}: …${text.slice(start, match.index + match[0].length + 50).replace(/\s+/g, ' ')}…`)
    }
  }
  if (found === 0) console.log('  no DSH wording left in user-visible strings')
}

/** shell/fonts.css: the app's own "Inter Variable" @font-face rules, pointed at APP_ROUTE. */
function fontsCss(dir) {
  const assets = join(dir, 'assets')
  const rules = []
  for (const name of readdirSync(assets).filter((file) => file.endsWith('.css')).sort()) {
    const css = readFileSync(join(assets, name), 'utf8')
    for (const match of css.matchAll(/@font-face\{[^}]*font-family:\s*["']?Inter Variable["']?;[^}]*\}/g)) {
      rules.push(match[0].replace(/url\(\.\/([^)]+)\)/g, (_all, file) => `url(${APP_ROUTE}/assets/${file})`))
    }
  }
  const header = '/* Generated by scripts/sync-frontend.mjs: the app\'s bundled Inter font. Do not edit. */\n'
  if (rules.length === 0) {
    console.log('  warn no Inter @font-face rules found; the shell falls back to system-ui')
    return `${header}/* No Inter font in this build. */\n`
  }
  console.log(`  ok   ${rules.length} Inter @font-face rules`)
  return `${header}${rules.join('\n')}\n`
}

function main() {
  const options = parseArgs(process.argv.slice(2))
  if (!existsSync(join(options.from, 'index.html')) || !existsSync(join(options.from, 'assets'))) {
    throw new Error(`${options.from} does not look like a vendor-app build (index.html and assets/ expected)`)
  }
  if (resolve(options.from) === APP_DIR) throw new Error('--from must not be the app/ folder itself')

  const staging = `${APP_DIR}.sync-${process.pid}`
  rmSync(staging, { recursive: true, force: true })
  console.log(`copy ${options.from} → ${relative(ROOT, staging)}`)
  cpSync(options.from, staging, { recursive: true })

  try {
    console.log('rewrites:')
    const { ok, files } = applyRewrites(staging)
    console.log('leftovers:')
    reportLeftovers(staging, files)
    if (!ok) throw new Error('some rewrites matched nothing: update REWRITES in scripts/sync-frontend.mjs (app/ was not changed)')
    files.set(join(staging, 'sw.js'), RETIRED_SERVICE_WORKER)
    console.log('renames:')
    const names = renameChanged(staging, files)
    for (const [from, to] of names) console.log(`  ok   assets/${from} → assets/${to}`)
    if (names.size === 0) console.log('  no hashed asset changed')
    for (const [file, text] of files) writeFileSync(file, text)
    console.log('fonts:')
    const fonts = fontsCss(staging)

    if (options.dryRun) {
      console.log('dry run: app/ and shell/fonts.css were not changed')
      return
    }
    const previous = `${APP_DIR}.old-${process.pid}`
    if (existsSync(APP_DIR)) renameSync(APP_DIR, previous)
    renameSync(staging, APP_DIR)
    rmSync(previous, { recursive: true, force: true })
    mkdirSync(dirname(SHELL_FONTS), { recursive: true })
    writeFileSync(SHELL_FONTS, fonts)
    const size = readdirSync(join(APP_DIR, 'assets')).reduce((sum, name) => sum + statSync(join(APP_DIR, 'assets', name)).size, 0)
    console.log(`done: app/ updated (${(size / 1e6).toFixed(1)} MB of assets), shell/fonts.css written`)
  } finally {
    rmSync(staging, { recursive: true, force: true })
  }
}

try {
  main()
} catch (error) {
  console.error(`sync-frontend: ${error.message}`)
  process.exit(1)
}

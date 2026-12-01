/**
 * Image Studio host page.
 *
 * Replaces the DeepSeek Harness side of the plugin (lib/client.js): it frames
 * the studio, trims the studio's web-only chrome, answers the studio's
 * `{type: 'dsh-gipg:open-host-settings'}` message with the settings panel, and
 * shows download notices sent by the desktop host (window.studioHost).
 *
 * Plain browser JavaScript, no build step, no external requests: everything it
 * calls is on this origin (the local studio server).
 */
;(() => {
  'use strict'

  const BASE = '/plugins/dsh-gpt-image-playground'
  const APP_SRC = `${BASE}/app/index.html`
  const SETTINGS_PATH = `${BASE}/settings`
  const PROXY_PATH = `${BASE}/proxy`
  const CODEX_PATH = `${BASE}/codex`
  const OPEN_SETTINGS = 'dsh-gipg:open-host-settings'

  /** Text-model presets. `custom` keeps whatever the fields hold. */
  const PRESETS = {
    deepseek: {
      provider: 'DeepSeek',
      baseUrl: 'https://api.deepseek.com/v1',
      model: 'deepseek-chat',
      reasoningEfforts: [],
      headers: {},
    },
    openai: {
      provider: 'OpenAI',
      baseUrl: 'https://api.openai.com/v1',
      model: 'gpt-5-mini',
      reasoningEfforts: ['minimal', 'low', 'medium', 'high'],
      headers: {},
    },
    openrouter: {
      provider: 'OpenRouter',
      baseUrl: 'https://openrouter.ai/api/v1',
      model: 'deepseek/deepseek-chat',
      reasoningEfforts: [],
      headers: { 'X-Title': 'Image Studio' },
    },
  }

  /**
   * Studio header controls that only make sense on the public website (install
   * as PWA, desktop download, upstream guide, "new version" badge) plus the
   * settings "About" tab, marked by decorateFrame. Same list the plugin used.
   */
  const FRAME_TRIM = [
    'button[aria-label="Install as app"]',
    'a[aria-label="Download client"]',
    'button[aria-label="User guide"]',
    'button[aria-label="安装为应用"]',
    'a[aria-label="下载客户端"]',
    'button[aria-label="操作指南"]',
    'button[data-dsh-gipg-about="1"]',
    'header button[title^="New version"]',
    'header button[title^="新版本"]',
    'header h1 > button[class*="bg-red-500"]',
  ]
  const TRIM_STYLE_ID = 'dsh-gipg-trim'
  const ABOUT_LABELS = ['About', '关于']

  const $ = (id) => {
    const element = document.getElementById(id)
    if (!element) throw new Error(`shell: #${id} is missing`)
    return element
  }

  const frame = /** @type {HTMLIFrameElement} */ ($('studio'))
  const panel = $('settings')
  const scrim = $('scrim')

  /** Latest GET /settings payload (version, data folder, proxy target, ...). */
  let hostSettings = {}
  /** Latest GET /settings/llm payload. */
  let llmSaved = null
  /** Latest GET /settings/codex payload. */
  let codexProbe = null
  let lastFocus = null
  /** A text-model save the studio has not loaded yet (cleared when the studio reloads). */
  let llmReloadPending = false

  // ---------------------------------------------------------------- helpers

  /** JSON request on this origin. Throws an Error carrying the server's message. */
  async function api(path, { method = 'GET', body } = {}) {
    const init = { method, headers: { accept: 'application/json' } }
    if (body !== undefined) {
      init.headers['content-type'] = 'application/json'
      init.body = JSON.stringify(body)
    }
    const response = await fetch(path, init)
    const payload = await response.json().catch(() => ({}))
    if (!response.ok) {
      const message = payload && typeof payload.error === 'string' ? payload.error : `Request failed (${response.status})`
      throw new Error(message)
    }
    return payload
  }

  function setStatus(element, text, tone) {
    element.textContent = text || ''
    element.classList.toggle('ok', tone === 'ok')
    element.classList.toggle('err', tone === 'err')
  }

  async function copyText(text) {
    try {
      await navigator.clipboard.writeText(text)
      return true
    } catch {
      // Clipboard API refused (no user activation, permissions): fall back.
      const area = document.createElement('textarea')
      area.value = text
      area.setAttribute('readonly', '')
      area.style.position = 'fixed'
      area.style.opacity = '0'
      // Inside the dialog while it is open, or its focus trap would pull focus
      // (and the selection) away from the textarea before the copy.
      ;(isOpen() ? panel : document.body).appendChild(area)
      area.select()
      let ok = false
      try {
        ok = document.execCommand('copy')
      } catch {
        ok = false
      }
      area.remove()
      return ok
    }
  }

  function isHttpUrl(value) {
    try {
      const url = new URL(value)
      return url.protocol === 'http:' || url.protocol === 'https:'
    } catch {
      return false
    }
  }

  /**
   * Disable `button` while `work` runs. A disabled button loses focus (Chrome
   * moves it to <body>), so focus goes back to the button afterwards when
   * nothing else took it in the meantime; otherwise Escape and Tab would
   * land outside the dialog.
   */
  async function withBusy(button, work) {
    const previous = button.disabled
    button.disabled = true
    try {
      return await work()
    } finally {
      button.disabled = previous
      const active = document.activeElement
      const lost = !active || active === document.body || active === document.documentElement
      if (lost && isOpen() && !button.disabled && panel.contains(button) && button.getClientRects().length > 0) {
        button.focus()
      }
    }
  }

  // ---------------------------------------------------------- theme mirror

  /** Follow the studio's own light/dark choice when it is readable (same origin). */
  function mirrorTheme() {
    try {
      const root = frame.contentDocument && frame.contentDocument.documentElement
      if (!root) return
      const apply = () => {
        document.documentElement.dataset.theme = root.classList.contains('dark') ? 'dark' : 'light'
      }
      apply()
      if (frame.__themeObserver) frame.__themeObserver.disconnect()
      const observer = new MutationObserver(apply)
      observer.observe(root, { attributes: true, attributeFilter: ['class'] })
      frame.__themeObserver = observer
    } catch {
      /* not readable: prefers-color-scheme decides */
    }
  }

  // ------------------------------------------------------- frame decoration

  /**
   * Hide the studio's web-only controls, de-link its title and show this app's
   * version in its settings badge. Re-applied on mutations because the studio
   * re-renders these nodes. Port of decorateFrame in the plugin's lib/client.js.
   */
  function decorateFrame() {
    try {
      const doc = frame.contentDocument
      const win = frame.contentWindow
      if (!doc || !doc.head || !doc.body || !win) return
      if (!doc.getElementById(TRIM_STYLE_ID)) {
        const style = doc.createElement('style')
        style.id = TRIM_STYLE_ID
        style.textContent = [
          `${FRAME_TRIM.join(',')}{display:none!important}`,
          'header h1 a[data-dsh-gipg-nolink]{pointer-events:none;cursor:default;text-decoration:none}',
        ].join('\n')
        doc.head.appendChild(style)
      }
      const label = hostSettings.version ? `v${hostSettings.version}` : undefined
      const apply = () => {
        for (const button of doc.querySelectorAll('button')) {
          if (ABOUT_LABELS.includes((button.textContent || '').trim())) button.setAttribute('data-dsh-gipg-about', '1')
        }
        for (const anchor of doc.querySelectorAll('header h1 a')) {
          if (!/github\.com/.test(anchor.getAttribute('href') || '')) continue
          anchor.removeAttribute('href')
          anchor.removeAttribute('target')
          anchor.removeAttribute('rel')
          anchor.setAttribute('data-dsh-gipg-nolink', '1')
        }
        if (!label) return
        for (const span of doc.querySelectorAll('span')) {
          const text = (span.textContent || '').trim()
          if (!/^v\d+\.\d+\.\d+$/.test(text)) continue
          if (!String(span.className || '').includes('font-mono')) continue
          if (text !== label) span.textContent = label
          if (span.hasAttribute('title')) span.removeAttribute('title')
        }
      }
      apply()
      if (frame.__decorObserver) frame.__decorObserver.disconnect()
      let scheduled = false
      const observer = new win.MutationObserver(() => {
        if (scheduled) return
        scheduled = true
        win.requestAnimationFrame(() => {
          scheduled = false
          apply()
        })
      })
      observer.observe(doc.body, { childList: true, subtree: true, characterData: true })
      frame.__decorObserver = observer
    } catch {
      /* not ready yet: the next load event retries */
    }
  }

  frame.addEventListener('load', () => {
    // The studio has now read the current settings.
    llmReloadPending = false
    decorateFrame()
    mirrorTheme()
  })
  // This script is deferred: with a warm cache the studio can finish loading
  // before it runs, and that load event is gone. Catch up once.
  try {
    const loaded = frame.contentDocument
    if (loaded && loaded.readyState === 'complete' && loaded.location.href !== 'about:blank') {
      decorateFrame()
      mirrorTheme()
    }
  } catch {
    /* not readable yet: the load event above handles it */
  }

  // ------------------------------------------------------------- settings

  async function loadHostSettings() {
    try {
      hostSettings = await api(SETTINGS_PATH)
    } catch {
      hostSettings = hostSettings || {}
    }
    return hostSettings
  }

  // Tabs ---------------------------------------------------------------

  const tabs = Array.from(panel.querySelectorAll('[role="tab"]'))

  function selectTab(tab, focus) {
    for (const other of tabs) {
      const selected = other === tab
      other.setAttribute('aria-selected', String(selected))
      other.tabIndex = selected ? 0 : -1
      const section = document.getElementById(other.getAttribute('aria-controls') || '')
      if (section) section.hidden = !selected
    }
    if (focus) tab.focus()
    try {
      sessionStorage.setItem('studio-shell-tab', tab.id)
    } catch {
      /* storage unavailable */
    }
  }

  for (const tab of tabs) {
    tab.addEventListener('click', () => selectTab(tab, true))
    tab.addEventListener('keydown', (event) => {
      const index = tabs.indexOf(tab)
      let next = null
      if (event.key === 'ArrowDown' || event.key === 'ArrowRight') next = tabs[(index + 1) % tabs.length]
      else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') next = tabs[(index - 1 + tabs.length) % tabs.length]
      else if (event.key === 'Home') next = tabs[0]
      else if (event.key === 'End') next = tabs[tabs.length - 1]
      if (!next) return
      event.preventDefault()
      selectTab(next, true)
    })
  }

  // Open / close, focus trap -------------------------------------------------

  const FOCUSABLE = 'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex]:not([tabindex="-1"])'

  function focusables() {
    return Array.from(panel.querySelectorAll(FOCUSABLE)).filter(
      (element) => !element.closest('[hidden]') && element.getClientRects().length > 0,
    )
  }

  function isOpen() {
    return !panel.hidden
  }

  /** Sections the studio may ask for: `{type: OPEN_SETTINGS, section: 'codex'}`. */
  const SECTION_TABS = { llm: 'tab-llm', codex: 'tab-codex', proxy: 'tab-proxy', backups: 'tab-backups', about: 'tab-about' }

  function tabForSection(section) {
    if (typeof section !== 'string' || !Object.prototype.hasOwnProperty.call(SECTION_TABS, section)) return null
    return tabs.find((tab) => tab.id === SECTION_TABS[section]) || null
  }

  /** Forget the result lines of an earlier visit, so a reopened panel starts clean. */
  function clearStatuses() {
    for (const id of ['llm-status', 'codex-path-status', 'proxy-status', 'backup-status', 'about-status']) setStatus($(id), '')
    llm.reloadRow.hidden = !llmReloadPending
  }

  /** `section` (optional) picks the tab to show, e.g. 'codex' from the studio's Codex "Connect". */
  async function openSettings(section) {
    const requested = tabForSection(section)
    if (isOpen()) {
      if (requested) selectTab(requested, true)
      return
    }
    lastFocus = document.activeElement
    clearStatuses()
    panel.hidden = false
    scrim.hidden = false
    frame.setAttribute('inert', '')
    frame.setAttribute('aria-hidden', 'true')

    let start = requested || tabs[0]
    if (!requested) {
      try {
        const remembered = sessionStorage.getItem('studio-shell-tab')
        start = tabs.find((tab) => tab.id === remembered) || start
      } catch {
        /* storage unavailable */
      }
    }
    selectTab(start, true)

    await Promise.all([
      loadHostSettings().then(fillHostForms),
      loadLlm().then(() => {
        // With no text model yet, that is the first thing to set up, unless the
        // user already moved to another tab while the settings were loading.
        // A section the studio asked for is kept.
        const untouched = start.getAttribute('aria-selected') === 'true' && document.activeElement === start
        if (!requested && isOpen() && untouched && start !== tabs[0] && llmSaved && !(llmSaved.baseUrl && llmSaved.model)) {
          selectTab(tabs[0], true)
        }
      }),
      probeCodex(),
    ])
  }

  function closeSettings() {
    if (!isOpen()) return
    panel.hidden = true
    scrim.hidden = true
    frame.removeAttribute('inert')
    frame.removeAttribute('aria-hidden')
    const target = lastFocus && lastFocus !== document.body && document.contains(lastFocus) ? lastFocus : frame
    target.focus()
  }

  // On the document, not the panel: focus can sit on <body> while the dialog is
  // open (a button that was disabled while it worked, a click on blank panel
  // space in WKWebView), and Escape and Tab must still work then.
  document.addEventListener('keydown', (event) => {
    if (!isOpen() || event.defaultPrevented) return
    if (event.key === 'Escape') {
      event.preventDefault()
      closeSettings()
      return
    }
    if (event.key !== 'Tab') return
    const items = focusables()
    if (items.length === 0) return
    const first = items[0]
    const last = items[items.length - 1]
    const active = document.activeElement
    if (!active || !panel.contains(active)) {
      event.preventDefault()
      ;(event.shiftKey ? last : first).focus()
    } else if (event.shiftKey && active === first) {
      event.preventDefault()
      last.focus()
    } else if (!event.shiftKey && active === last) {
      event.preventDefault()
      first.focus()
    }
  })
  // Focus that escapes the dialog (e.g. a click on the scrim) is pulled back in.
  document.addEventListener('focusin', (event) => {
    if (isOpen() && !panel.contains(event.target)) {
      const items = focusables()
      if (items[0]) items[0].focus()
    }
  })
  scrim.addEventListener('click', closeSettings)
  $('settings-close').addEventListener('click', closeSettings)

  // The studio asks for this panel from its avatar menu and setup checklist.
  window.addEventListener('message', (event) => {
    if (event.origin !== window.location.origin) return
    if (event.source !== frame.contentWindow) return
    if (event.data && event.data.type === OPEN_SETTINGS) void openSettings(event.data.section)
  })

  // Text model -------------------------------------------------------------

  const llm = {
    form: $('llm-form'),
    preset: /** @type {HTMLSelectElement} */ ($('llm-preset')),
    providerField: $('llm-provider-field'),
    provider: /** @type {HTMLInputElement} */ ($('llm-provider')),
    base: /** @type {HTMLInputElement} */ ($('llm-base')),
    model: /** @type {HTMLInputElement} */ ($('llm-model')),
    key: /** @type {HTMLInputElement} */ ($('llm-key')),
    keyHint: $('llm-key-hint'),
    clearRow: $('llm-clear-row'),
    clear: /** @type {HTMLInputElement} */ ($('llm-clear')),
    efforts: /** @type {HTMLInputElement} */ ($('llm-efforts')),
    headers: /** @type {HTMLTextAreaElement} */ ($('llm-headers')),
    save: /** @type {HTMLButtonElement} */ ($('llm-save')),
    test: /** @type {HTMLButtonElement} */ ($('llm-test')),
    status: $('llm-status'),
    reloadRow: $('llm-reload-row'),
  }

  function presetOf(value) {
    return Object.prototype.hasOwnProperty.call(PRESETS, value) ? value : 'custom'
  }

  function renderKeyHint() {
    const saved = llmSaved || {}
    const presetChanged = saved.hasKey && saved.preset && presetOf(saved.preset) !== llm.preset.value
    if (!saved.hasKey) {
      llm.keyHint.textContent = 'No key saved.'
      llm.key.placeholder = 'Paste your API key'
    } else if (presetChanged) {
      llm.keyHint.textContent = `The saved key (${saved.keyHint}) is for ${saved.provider || 'another provider'}. Paste the key for this provider.`
      llm.key.placeholder = 'Paste your API key'
    } else {
      llm.keyHint.textContent = `A key is saved (${saved.keyHint}). Leave this empty to keep it.`
      llm.key.placeholder = 'Saved key kept'
    }
    llm.clearRow.hidden = !saved.hasKey
  }

  function fillLlm(saved) {
    llmSaved = saved
    llm.preset.value = presetOf(saved.preset || (saved.baseUrl ? 'custom' : 'deepseek'))
    if (!saved.baseUrl && llm.preset.value !== 'custom') {
      applyPreset(llm.preset.value)
    } else {
      llm.provider.value = saved.provider || ''
      llm.base.value = saved.baseUrl || ''
      llm.model.value = saved.model || ''
      llm.efforts.value = Array.isArray(saved.reasoningEfforts) ? saved.reasoningEfforts.join(', ') : ''
      llm.headers.value = saved.headers && Object.keys(saved.headers).length > 0 ? JSON.stringify(saved.headers, null, 2) : ''
    }
    llm.providerField.hidden = llm.preset.value !== 'custom'
    llm.key.value = ''
    llm.clear.checked = false
    renderKeyHint()
  }

  function applyPreset(name) {
    const preset = PRESETS[name]
    llm.providerField.hidden = name !== 'custom'
    if (!preset) {
      if (!llm.provider.value) llm.provider.value = 'Custom'
      return
    }
    llm.provider.value = preset.provider
    llm.base.value = preset.baseUrl
    llm.model.value = preset.model
    llm.efforts.value = preset.reasoningEfforts.join(', ')
    llm.headers.value = Object.keys(preset.headers).length > 0 ? JSON.stringify(preset.headers, null, 2) : ''
  }

  llm.preset.addEventListener('change', () => {
    applyPreset(llm.preset.value)
    renderKeyHint()
    setStatus(llm.status, '')
  })

  async function loadLlm() {
    try {
      fillLlm(await api(`${SETTINGS_PATH}/llm`))
    } catch (error) {
      setStatus(llm.status, `Could not read the text model settings: ${error.message}`, 'err')
    }
  }

  /** The form as a settings/llm body, or an error message. */
  function llmBody() {
    for (const input of [llm.base, llm.model, llm.headers]) input.removeAttribute('aria-invalid')
    const baseUrl = llm.base.value.trim()
    const model = llm.model.value.trim()
    if (!isHttpUrl(baseUrl)) {
      llm.base.setAttribute('aria-invalid', 'true')
      return { error: 'Base URL must be an http(s) address, e.g. https://api.deepseek.com/v1', field: llm.base }
    }
    if (!model) {
      llm.model.setAttribute('aria-invalid', 'true')
      return { error: 'Enter a model id.', field: llm.model }
    }
    let headers = {}
    const rawHeaders = llm.headers.value.trim()
    if (rawHeaders) {
      try {
        headers = JSON.parse(rawHeaders)
      } catch {
        headers = null
      }
      const valid =
        headers && typeof headers === 'object' && !Array.isArray(headers) && Object.values(headers).every((value) => typeof value === 'string')
      if (!valid) {
        llm.headers.setAttribute('aria-invalid', 'true')
        return { error: 'Extra headers must be a JSON object of strings, e.g. {"X-Title": "Image Studio"}', field: llm.headers }
      }
    }
    const preset = llm.preset.value
    const body = {
      preset,
      provider: (preset === 'custom' ? llm.provider.value.trim() : PRESETS[preset].provider) || 'Custom',
      baseUrl,
      model,
      reasoningEfforts: llm.efforts.value
        .split(',')
        .map((value) => value.trim())
        .filter(Boolean),
      headers,
    }
    const key = llm.key.value.trim()
    if (key) body.apiKey = key
    else if (llm.clear.checked) body.apiKey = null
    return { body }
  }

  llm.form.addEventListener('submit', (event) => {
    event.preventDefault()
    const { body, error, field } = llmBody()
    if (!body) {
      setStatus(llm.status, error, 'err')
      if (field) field.focus()
      return
    }
    void withBusy(llm.save, async () => {
      setStatus(llm.status, 'Saving…')
      try {
        const wasConfigured = Boolean(llmSaved && llmSaved.baseUrl && llmSaved.model)
        fillLlm(await api(`${SETTINGS_PATH}/llm`, { method: 'POST', body }))
        setStatus(llm.status, 'Saved.', 'ok')
        llmReloadPending = true
        llm.reloadRow.hidden = false
        if (!wasConfigured) setStatus(llm.status, 'Saved. Reload the studio to start using it.', 'ok')
      } catch (error_) {
        setStatus(llm.status, error_.message, 'err')
      }
    })
  })

  llm.test.addEventListener('click', () => {
    const { body, error, field } = llmBody()
    if (!body) {
      setStatus(llm.status, error, 'err')
      if (field) field.focus()
      return
    }
    // Testing never clears the stored key: "remove" only applies on Save.
    if (body.apiKey === null) delete body.apiKey
    void withBusy(llm.test, async () => {
      setStatus(llm.status, 'Testing…')
      try {
        const result = await api(`${SETTINGS_PATH}/llm/test`, { method: 'POST', body })
        const detail = result.detail ? ` ${result.detail}` : ''
        if (result.ok) {
          const model = result.model ? ` · ${result.model}` : ''
          setStatus(llm.status, `Connected in ${Math.round(Number(result.latencyMs) || 0)} ms${model}.${detail}`, 'ok')
        } else {
          const status = result.status ? ` (HTTP ${result.status})` : ''
          setStatus(llm.status, `Not working${status}.${detail}`, 'err')
        }
      } catch (error_) {
        setStatus(llm.status, error_.message, 'err')
      }
    })
  })

  $('llm-reload').addEventListener('click', () => {
    reloadStudio()
    closeSettings()
  })

  // Codex CLI ------------------------------------------------------------------

  const codex = {
    status: $('codex-status'),
    use: /** @type {HTMLButtonElement} */ ($('codex-use')),
    recheck: /** @type {HTMLButtonElement} */ ($('codex-recheck')),
    form: $('codex-form'),
    bin: /** @type {HTMLInputElement} */ ($('codex-bin')),
    save: /** @type {HTMLButtonElement} */ ($('codex-save')),
    pathStatus: $('codex-path-status'),
  }

  function renderCodex() {
    codex.status.classList.add('box')
    if (codexProbe === null) {
      setStatus(codex.status, 'Checking Codex CLI…')
    } else if (codexProbe.ok) {
      setStatus(codex.status, `✓ ${codexProbe.detail} (${codexProbe.bin})`, 'ok')
    } else {
      setStatus(codex.status, `✗ ${codexProbe.detail}. Install Codex CLI and run "codex login".`, 'err')
    }
    codex.use.disabled = !(codexProbe && codexProbe.ok && codexProbe.token)
  }

  async function probeCodex() {
    codexProbe = null
    renderCodex()
    try {
      codexProbe = await api(`${SETTINGS_PATH}/codex`)
    } catch (error) {
      codexProbe = { ok: false, detail: String((error && error.message) || error) }
    }
    renderCodex()
  }

  codex.recheck.addEventListener('click', () => void withBusy(codex.recheck, probeCodex))

  /**
   * True when the studio already has a profile equal to this link import. The
   * studio then switches to it without asking (it compares URL, key, mode,
   * model and flags; see `mp` in the app bundle), so there is nothing to confirm.
   * The studio's settings live in this origin's localStorage, which the shell shares.
   */
  function studioHasCodexProfile(apiUrl, token) {
    try {
      const raw = window.localStorage.getItem('gpt-image-playground')
      const settings = raw ? JSON.parse(raw)?.state?.settings : null
      const profiles = Array.isArray(settings?.profiles) ? settings.profiles : []
      const norm = (value) => String(value || '').trim().replace(/\/+$/, '').toLowerCase()
      return profiles.some(
        (profile) =>
          profile &&
          profile.codexCli === true &&
          norm(profile.baseUrl) === norm(apiUrl) &&
          String(profile.apiKey || '').trim() === token &&
          profile.apiMode === 'images' &&
          String(profile.model || '').trim() === 'gpt-image-2' &&
          profile.streamImages !== true,
      )
    } catch {
      return false
    }
  }

  /**
   * Load the studio with link-import parameters; it asks before adding the
   * "Codex CLI (ChatGPT)" profile, or selects it when it already has it. Same
   * parameters as the plugin's setupCodex.
   */
  codex.use.addEventListener('click', () => {
    if (!codexProbe || !codexProbe.token) return
    const apiUrl = `${window.location.origin}${CODEX_PATH}/v1`
    const params = new URLSearchParams({
      profileName: 'Codex CLI (ChatGPT)',
      apiUrl,
      apiKey: codexProbe.token,
      apiMode: 'images',
      model: 'gpt-image-2',
      codexCli: 'true',
      streamImages: 'false',
    })
    const known = studioHasCodexProfile(apiUrl, codexProbe.token)
    frame.src = `${APP_SRC}?${params.toString()}`
    closeSettings()
    showToast(
      known
        ? 'Codex CLI is ready: the studio now uses the "Codex CLI (ChatGPT)" profile.'
        : 'Confirm the import in the studio, then pick the "Codex CLI (ChatGPT)" profile.',
    )
  })

  codex.form.addEventListener('submit', (event) => {
    event.preventDefault()
    const bin = codex.bin.value.trim()
    void withBusy(codex.save, async () => {
      setStatus(codex.pathStatus, 'Saving…')
      try {
        const saved = await api(SETTINGS_PATH, { method: 'POST', body: { codexBin: bin } })
        codex.bin.value = saved.codexBin || ''
        setStatus(codex.pathStatus, saved.codexBin ? 'Saved.' : 'Cleared: Codex CLI is found automatically.', 'ok')
        await probeCodex()
      } catch (error) {
        setStatus(codex.pathStatus, error.message, 'err')
      }
    })
  })

  // API proxy ------------------------------------------------------------------

  const proxy = {
    url: $('proxy-url'),
    copy: /** @type {HTMLButtonElement} */ ($('proxy-copy')),
    form: $('proxy-form'),
    target: /** @type {HTMLInputElement} */ ($('proxy-target')),
    save: /** @type {HTMLButtonElement} */ ($('proxy-save')),
    status: $('proxy-status'),
  }
  const proxyUrl = `${window.location.origin}${PROXY_PATH}`
  proxy.url.textContent = proxyUrl

  proxy.copy.addEventListener('click', async () => {
    if (await copyText(proxyUrl)) {
      proxy.copy.textContent = 'Copied'
      setTimeout(() => (proxy.copy.textContent = 'Copy'), 1600)
    } else {
      setStatus(proxy.status, 'Copy failed, select the address and copy it manually', 'err')
    }
  })

  proxy.form.addEventListener('submit', (event) => {
    event.preventDefault()
    const target = proxy.target.value.trim()
    proxy.target.removeAttribute('aria-invalid')
    if (target && !isHttpUrl(target)) {
      proxy.target.setAttribute('aria-invalid', 'true')
      setStatus(proxy.status, 'Proxy target must be an http(s) address', 'err')
      proxy.target.focus()
      return
    }
    void withBusy(proxy.save, async () => {
      setStatus(proxy.status, '')
      try {
        const saved = await api(SETTINGS_PATH, { method: 'POST', body: { proxyTarget: target } })
        proxy.target.value = saved.proxyTarget || ''
        hostSettings.proxyTarget = saved.proxyTarget || ''
        setStatus(proxy.status, saved.proxyTarget ? 'Saved, reloading…' : 'Proxy target cleared, reloading…', 'ok')
        setTimeout(() => {
          reloadStudio()
          setStatus(proxy.status, '')
        }, 500)
      } catch (error) {
        setStatus(proxy.status, error.message, 'err')
      }
    })
  })

  // Backups --------------------------------------------------------------------

  const backup = {
    form: $('backup-form'),
    dir: /** @type {HTMLInputElement} */ ($('backup-dir')),
    keep: /** @type {HTMLInputElement} */ ($('backup-keep')),
    save: /** @type {HTMLButtonElement} */ ($('backup-save')),
    reset: /** @type {HTMLButtonElement} */ ($('backup-default')),
    status: $('backup-status'),
  }

  function looksAbsolute(path) {
    return path.startsWith('/') || /^[A-Za-z]:[\\/]/.test(path) || path.startsWith('\\\\')
  }

  backup.form.addEventListener('submit', (event) => {
    event.preventDefault()
    const dir = backup.dir.value.trim()
    const keep = Number(backup.keep.value)
    backup.dir.removeAttribute('aria-invalid')
    backup.keep.removeAttribute('aria-invalid')
    if (dir && !looksAbsolute(dir)) {
      backup.dir.setAttribute('aria-invalid', 'true')
      setStatus(backup.status, 'Enter a full folder path, or leave it empty for the default folder.', 'err')
      backup.dir.focus()
      return
    }
    if (!Number.isInteger(keep) || keep < 1 || keep > 100) {
      backup.keep.setAttribute('aria-invalid', 'true')
      setStatus(backup.status, 'Keep between 1 and 100 backups.', 'err')
      backup.keep.focus()
      return
    }
    void withBusy(backup.save, async () => {
      setStatus(backup.status, 'Saving…')
      try {
        // The server takes each setting on its own, like codexBin.
        if (dir !== String(hostSettings.backupDir || '')) await api(SETTINGS_PATH, { method: 'POST', body: { backupDir: dir } })
        if (keep !== Number(hostSettings.backupKeep)) await api(SETTINGS_PATH, { method: 'POST', body: { backupKeep: keep } })
        fillHostForms(await loadHostSettings())
        setStatus(backup.status, 'Saved.', 'ok')
      } catch (error) {
        setStatus(backup.status, error.message, 'err')
      }
    })
  })

  backup.reset.addEventListener('click', () => {
    void withBusy(backup.reset, async () => {
      try {
        await api(SETTINGS_PATH, { method: 'POST', body: { backupDir: '' } })
        fillHostForms(await loadHostSettings())
        setStatus(backup.status, 'Using the default folder.', 'ok')
      } catch (error) {
        setStatus(backup.status, error.message, 'err')
      }
    })
  })

  // About ----------------------------------------------------------------------

  $('about-copy').addEventListener('click', async () => {
    const dir = hostSettings.dataDir || ''
    if (!dir) return
    const copied = await copyText(dir)
    setStatus($('about-status'), copied ? 'Copied.' : 'Copy failed, select the path and copy it manually', copied ? 'ok' : 'err')
  })

  /** Fill every form that reads GET /settings. */
  function fillHostForms(settings) {
    codex.bin.value = settings.codexBin || ''
    proxy.target.value = settings.proxyTarget || ''
    backup.dir.value = settings.backupDir || ''
    backup.keep.value = String(settings.backupKeep || 10)
    $('about-name').textContent = settings.appName || 'Image Studio'
    $('about-version').textContent = settings.version || settings.pluginVersion || '–'
    const dataDir = settings.dataDir || ''
    $('about-data').textContent = dataDir || '–'
    const separator = dataDir.includes('\\') ? '\\' : '/'
    $('about-logs').textContent = dataDir ? `${dataDir.replace(/[\\/]+$/, '')}${separator}logs` : '–'
  }

  function reloadStudio() {
    try {
      frame.contentWindow.location.reload()
    } catch {
      frame.src = APP_SRC
    }
  }

  // ------------------------------------------------------- download notices

  const toasts = $('toasts')

  /**
   * Show a short notice. `action` is an optional `{label, run}` button.
   * Notices stay while hovered or focused and then fade after a few seconds.
   */
  function showToast(text, { tone, action, timeout = 7000 } = {}) {
    const toast = document.createElement('div')
    toast.className = `toast${tone === 'err' ? ' err' : ''}`
    const label = document.createElement('span')
    label.className = 'toast-text'
    label.textContent = text
    label.title = text
    toast.appendChild(label)
    if (action) {
      const button = document.createElement('button')
      button.type = 'button'
      button.className = 'btn'
      button.textContent = action.label
      button.addEventListener('click', () => {
        action.run()
        toast.remove()
      })
      toast.appendChild(button)
    }
    toasts.appendChild(toast)
    let timer = 0
    const arm = () => {
      clearTimeout(timer)
      timer = setTimeout(() => toast.remove(), timeout)
    }
    toast.addEventListener('mouseenter', () => clearTimeout(timer))
    toast.addEventListener('mouseleave', arm)
    toast.addEventListener('focusin', () => clearTimeout(timer))
    toast.addEventListener('focusout', arm)
    arm()
  }

  /**
   * Called by the desktop host (Rust `eval`) when a download finishes.
   * `info`: `{ id, name, ok, canReveal }`. "Show in folder" navigates to
   * `/__host/reveal/<id>`, which the host intercepts (it never reaches the
   * server) and answers by revealing that download, so no IPC bridge is needed.
   */
  window.studioHost = Object.freeze({
    downloadFinished(info) {
      if (!info || typeof info !== 'object') return
      const name = typeof info.name === 'string' && info.name ? info.name : 'the file'
      if (!info.ok) {
        showToast(`Download failed: ${name}`, { tone: 'err' })
        return
      }
      const id = Number(info.id)
      const action =
        info.canReveal && Number.isInteger(id) && id >= 0
          ? { label: 'Show in folder', run: () => window.location.assign(`/__host/reveal/${id}`) }
          : undefined
      showToast(`Saved ${name} to Downloads`, { action })
    },
    notice(text, tone) {
      if (typeof text === 'string' && text) showToast(text, { tone: tone === 'err' ? 'err' : undefined })
    },
  })

  // Version badge and data folder are needed before the panel is first opened.
  void loadHostSettings().then((settings) => {
    fillHostForms(settings)
    decorateFrame()
  })
})()

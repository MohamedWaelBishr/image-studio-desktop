/**
 * Golden fixtures for `crates/studio-assist`.
 *
 * Imports the plugin's prompt-tool modules (lib/assist.js, deck.js,
 * campaign.js, worksheet.js), runs `runAssist` against a fake text-model
 * service that records the request and answers with a scripted text, and
 * writes what the plugin did to `crates/studio-assist/tests/fixtures/*.json`.
 * The Rust tests replay every case and must match exactly.
 *
 *   node scripts/golden/assist.mjs [path/to/dsh-gpt-image-playground]
 *
 * Fixture files:
 * - prompts.json:   one or more inputs per action -> system, user, maxTokens, reasoning (+ result).
 * - parsers.json:   model answers per action (JSON, fenced, prose around it, truncated, empty, edge cases) -> result or error.
 * - functions.json: direct calls of the pure helpers (cleanPrompt, parseJsonAnswer, liftMath, ...).
 *   All three end with hand-written adversarial cases ("adv/..."): emoji cut by a
 *   UTF-16 limit, JS-only whitespace, odd number formats, broken and nested JSON.
 * - fuzz-*.json:    the same three kinds from a seeded random generator (stable output).
 *   FUZZ_SEED=<n> FUZZ_SCALE=<k> give a different or k times bigger run for local
 *   stress tests; regenerate with neither set before committing.
 *
 * Outputs are passed through `toWellFormed()`: where the plugin's `.slice()` cut
 * an emoji in half, the port produces U+FFFD instead of a lone surrogate.
 */
import { mkdir, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const plugin = resolve(process.argv[2] ?? process.env.PLUGIN_DIR ?? resolve(root, '../dsh-plugins/dsh-gpt-image-playground'))
const load = (file) => import(pathToFileURL(join(plugin, 'lib', file)).href)

const assist = await load('assist.js')
const deck = await load('deck.js')
const campaign = await load('campaign.js')
const worksheet = await load('worksheet.js')

const ROUTE = { provider: 'test-provider', model: 'test-model' }

/** Fake DSH services: records the stream options, answers with `answer` in small chunks, then `finish`. */
function fakeServices(answer, finish) {
  const calls = []
  const services = {
    agentDefaultModel: { currentSelection: () => ROUTE },
    llm: {
      async prepareCall(config, _signal, configure) {
        const controls = configure({ maxTokens: config.maxTokens }, { reasoning: { efforts: [{ id: 'least' }, { id: 'most' }] } })
        return {
          config: { provider: config.provider, model: config.model, ...controls },
          async *stream(options) {
            calls.push(options)
            for (const part of String(answer ?? '').match(/[\s\S]{1,9}/g) ?? []) yield { type: 'text-delta', index: 0, text: part }
            yield { type: 'finish', reason: finish }
          },
        }
      },
    },
  }
  return { services, calls }
}

/** `extra` exactly as lib/index.js builds it from the request body. */
const extraFrom = (body) => ({
  error: typeof body.error === 'string' ? body.error : undefined,
  complaint: typeof body.complaint === 'string' ? body.complaint : undefined,
  frames: Number(body.frames) || undefined,
  options: body.options && typeof body.options === 'object' ? body.options : undefined,
})

const FINISH = {
  stop: { kind: 'stop' },
  'max-tokens': { kind: 'max-tokens' },
  error: { kind: 'error', failure: { message: 'upstream exploded (500)' } },
  aborted: { kind: 'aborted' },
}

/**
 * Lone UTF-16 surrogates (a `.slice()` that cut an emoji in half) become U+FFFD,
 * which is what the port produces (a Rust string cannot hold half a character)
 * and what a browser shows for one anyway. Everything else is left as it is.
 */
const wellFormed = (value) =>
  typeof value === 'string' ? value.toWellFormed()
  : Array.isArray(value) ? value.map(wellFormed)
  : value && typeof value === 'object' ? Object.fromEntries(Object.entries(value).map(([k, v]) => [wellFormed(k), wellFormed(v)]))
  : value

const isWellFormedDeep = (value) =>
  typeof value === 'string' ? value.isWellFormed()
  : Array.isArray(value) ? value.every(isWellFormedDeep)
  : value && typeof value === 'object' ? Object.entries(value).every(([k, v]) => k.isWellFormed() && isWellFormedDeep(v))
  : true

/** One case: body + answer (+ finish) -> request and result, or error. */
async function runCase(name, rawBody, answer, finish = 'stop') {
  // The port reads the body back from JSON, so the plugin must see exactly that too (-0 -> 0, undefined dropped).
  const body = JSON.parse(JSON.stringify(rawBody))
  if (!isWellFormedDeep(body) || !String(answer ?? '').isWellFormed()) throw new Error(`${name}: inputs must be well-formed UTF-16`)
  const { services, calls } = fakeServices(answer, FINISH[finish])
  const record = { name, body, answer, finish }
  try {
    const result = await assist.runAssist(services, {
      action: String(body.action ?? ''),
      prompt: typeof body.prompt === 'string' ? body.prompt : '',
      extra: extraFrom(body),
      signal: undefined,
      route: undefined,
    })
    record.result = wellFormed(JSON.parse(JSON.stringify(result)))
  } catch (error) {
    record.error = { status: error.status ?? null, message: wellFormed(error.message) }
  }
  const call = calls[0]
  record.request = call
    ? {
        system: wellFormed(call.system),
        user: wellFormed(call.messages[0].content[0].text),
        maxTokens: call.maxTokens,
        reasoning: call.reasoningEffort,
      }
    : null
  return record
}

// ---------------------------------------------------------------------------
// Shared inputs
// ---------------------------------------------------------------------------

const SLIDES = [
  { ref: 'S1', kind: 'Cover', title: 'Fractions  made\teasy', layout_type: 'cover', summary: 'Title slide for the lesson', content: 'Headline: Fractions / Subhead: Year 5', math: [], layout: 'Centered title', visual: 'Pizza slices illustration' },
  {
    ref: 'S2',
    kind: 'Key idea',
    title: 'Adding fractions',
    layout_type: 'text-image',
    summary: { goal: 'Add unlike fractions', key_point: ['common denominator', 3] },
    content: ['Example: [Eq 1]', 'Answer: [Eq 2]'],
    math: ['1/2 + 1/4 = ?', { expression: '$3/4$' }, 7],
    layout: { left_side: 'text', right_side: 'bars' },
    visual: 'Fraction bars in teal',
  },
  { ref: 'S3', kind: 'Practice', title: 'Your turn', layout_type: 'bullets', summary: 'Three practice questions', content: { bullets: ['2/3 + 1/6 = ?', 'Simplify 4/8'], note: '' }, math: '$5 x 3 = 15$', layout: 'List', visual: null },
]
const DECK = { title: 'Fractions for Year 5', style: 'Paper theme: warm off-white, ink text,   sage accents', closing: true, titles: ['Cover', 'Adding fractions', '  Your   turn  ', 42], slides: SLIDES }

const CAMPAIGN = {
  name: 'Summer Glow',
  tagline: 'Glow all summer',
  style: 'Warm sunset gradient, condensed bold type',
  key_visual: 'A frosted bottle of SPF 50 sunscreen on wet sand',
  assets: [
    { format: 'post', headline: 'Glow all summer', subline: 'SPF 50, zero white cast', cta: 'Shop now' },
    { format: 'story', headline: 'Sun-ready skin', subline: '', cta: '' },
    { format: 'banner', headline: 'Meet Summer Glow' },
  ],
}

const SLIDE_ANSWER = (extra = {}) =>
  JSON.stringify({
    kind: 'Key idea',
    title: 'Adding unlike fractions',
    layout_type: 'TEXT-IMAGE',
    layout_tag: 'Split · text left',
    summary: 'Shows how to add fractions with different denominators.',
    layout: 'Text left 60%, bars right 40%',
    content: 'Headline: Add 1/2 + 1/4 / Example: 3 x 4 = 12 / Note: pages 3-5',
    visual: { bars: 'teal fraction bars', icon: 'pizza' },
    math: ['$1/2 + 1/4 = 3/4$'],
    ...extra,
  })

const GOOD = {
  enhance: '{"kind": "photo", "prompt": "A red fox in fresh snow at dawn, low angle, 85mm lens", "changes": ["added lens", "added light"]}',
  translate: 'Prompt: A cat sitting on a windowsill at sunset',
  variations: '["A quiet harbor at dawn with fishing boats and soft mist over calm water", "A busy harbor at noon with bright sails, gulls and sparkling waves everywhere"]',
  surprise: '{"title": "Teapot Lighthouse.", "hook": "A lighthouse made of porcelain", "prompt": "A porcelain teapot lighthouse on a cliff, steam as its beam, dusk"}',
  ideas: JSON.stringify([
    { angle: 'Faithful', title: 'Fox at dawn', subject: 'red fox', style: 'photo', lighting: 'dawn', camera: '85mm', palette: ['#ff0000', '#ABC', 'blue', '#ff0000'], prompt: 'A red fox in snow at dawn, photographed with an 85mm lens' },
  ]),
  tag: '{"title": "Snowy Fox.", "tags": ["Fox", "snow", "fox", "Winter Morning"]}',
  fix: '{"explanation": "The brand name was blocked.", "prompt": "An original fizzy drink can on a beach"}',
  storyboard: JSON.stringify({ title: 'Robot day', style: 'flat vector', characters: 'a round blue robot', frames: [{ title: 'Wake', prompt: 'The round blue robot wakes up in its tiny room' }, { title: 'Walk', prompt: 'The round blue robot walks to the park in the rain' }] }),
  look: '{"name": "Soft Film", "style": "35mm film grain, soft pastel palette, hazy window light"}',
  style_mix: '{"name": "Neon Paper", "style": "papercut layers with neon rim light, #ff00aa accents", "tags": ["Neon", "paper", "neon"]}',
  style_suggest: JSON.stringify([{ name: 'Risograph', style: 'two-color risograph print, grainy texture, pink and teal', why: 'Playful', tags: ['print', 'Retro'] }]),
  remix: JSON.stringify([{ axis: 'Lighting', change: 'golden hour backlight', prompt: 'A red fox in snow, golden hour backlight' }]),
  deck_outline: JSON.stringify({ title: 'Fractions', style: { name: 'Paper', background: 'Warm paper', background_hex: '#FAF7F0', palette: ['#1e293b', '#zzz', '#F59E0B'], typography: 'Serif / Sans', shapes: 'Soft blobs', description: 'Warm paper look' }, slides: [JSON.parse(SLIDE_ANSWER()), { kind: '', title: 'Practice', content: ['Q1: 2/3 + 1/6 = ?'] }] }),
  deck_rewrite: SLIDE_ANSWER(),
  slide_insert: SLIDE_ANSWER({ style: 'Own style', background_hex: '#112233', palette: ['#112233', 'x'] }),
  deck_continue: JSON.stringify({ slides: [JSON.parse(SLIDE_ANSWER()), { title: 'Recap', content: 'Bullets: add, simplify' }] }),
  deck_critique: JSON.stringify({ summary: 'Solid deck.', score: 7.6, fixes: [{ type: 'Rewrite', slide: 's2', title: 'Wrong sum', reason: 'The answer is wrong', instruction: 'Fix 1/2 + 1/4 = 3/4' }, { type: 'move', slide: 'S3', title: 'Order', reason: 'Practice first', after: 'Start' }] }),
  deck_retarget: JSON.stringify({ title: 'Short version', slides: [JSON.parse(SLIDE_ANSWER())] }),
  deck_translate: JSON.stringify({ title: 'Brüche', slides: [{ slide: 'S1', title: 'Brüche leicht gemacht', content: 'Headline: Brüche' }] }),
  deck_notes: JSON.stringify({ slides: [{ slide: 'S1', notes: ['- Welcome', '- Today: fractions'] }], qa: [{ q: 'Why?', a: 'Because.' }] }),
  deck_worksheet: JSON.stringify({ title: 'Fractions sheet', instructions: 'Show your work.', items: [{ type: 'practice', level: 'Easy', slide: 'S2', q: 'Find $1/2 + 1/4 = ?$', answer: '3/4', solution: ['1/2 = 2/4', '2/4 + 1/4 = 3/4'] }, { type: 'quiz', level: 'hard', slide: 2, q: 'Pick $2/3 + 1/6$', choices: ['A) 5/6', 'B) 3/9', 'C) 1/2', 'D) 2/18'], answer: 'a', solution: '4/6 + 1/6 = 5/6' }] }),
  slide_steps: '{"steps": ["Start: $1/2 + 1/4 = ?$", "Common denominator: $2/4 + 1/4$", "Answer: $3/4$"]}',
  deck_enhance: '```\nA lesson deck on fractions for Year 5, playful tone.\n```',
  campaign_plan: JSON.stringify({ name: 'Summer Glow', tagline: 'Glow all summer', style: { name: 'Sunset', background: 'Sunset gradient', background_hex: '#FF7A00', palette: ['#ff7a00', '#FFD166'], typography: 'Bold', shapes: 'Sun rays', description: 'Warm' }, key_visual: 'Frosted bottle', assets: [{ format: 'post', headline: 'Glow all summer', subline: 'SPF 50', cta: 'Shop now', layout: 'Centered', visual: 'Bottle', caption: '  Summer is here #glow  ' }, { format: 'Story', headline: 'Sun-ready' }] }),
  campaign_asset: '{"asset": {"format": "post", "headline": "New headline", "subline": "", "cta": "Buy", "layout": "Left", "visual": "Bottle close-up", "caption": 42}}',
  campaign_copy: '{"options": [{"angle": "Benefit", "headline": "Skin that glows", "subline": "SPF 50", "cta": "Shop"}, {"angle": "Empty", "headline": ""}]}',
  worksheet_plan: JSON.stringify({ title: 'Maths Fun', subtitle: 'Sheet 1', slogan: 'Practice • Remember • Shine!', cover_art: 'Pencils and apples', pages: [{ heading: 'Page 1 – Adding', sections: [{ title: 'Warm-Up', columns: 3, items: [{ q: '1. 3 + 4 = □', answer: 7 }, '2 + 2 = □', { question: 'a) 5 + 1 = □', answer: '6' }] }] }] }),
}

// ---------------------------------------------------------------------------
// prompts.json: inputs -> request
// ---------------------------------------------------------------------------

const promptCases = [
  // enhance
  ['enhance/basic', { action: 'enhance', prompt: '  a fox in snow  ' }],
  ['enhance/polish+context', { action: 'enhance', prompt: 'make @Image 1 sunset', options: { level: 'polish', size: '1536x1024', references: 2, referenceRoles: ['edit', 'style', 'subject'], lockedStyle: '  watercolor,\n soft  ', model: 'gpt-image-1' } }],
  ['enhance/director', { action: 'enhance', prompt: 'poster for a jazz night "Blue Notes"', options: { level: 'director', size: '1024x1024', references: '1', referenceRoles: ['bogus'] } }],
  ['enhance/unknown level, portrait 16:9 text', { action: 'enhance', prompt: 'x', options: { level: 'ultra', size: ' 9 × 16 ', references: 40.7, referenceRoles: 'style', model: 5 } }],
  ['enhance/size ratio reduce', { action: 'enhance', prompt: 'x', options: { size: '1920X1080', references: -3 } }],
  ['enhance/size auto', { action: 'enhance', prompt: 'x', options: { size: 'auto', references: 1, referenceRoles: ['layout'] } }],
  ['enhance/size 0', { action: 'enhance', prompt: 'x', options: { size: '0x100', references: 3, referenceRoles: ['product', null, 'subject', 'edit'] } }],
  ['enhance/options array', { action: 'enhance', prompt: 'x', options: ['a'] }],
  ['enhance/near square', { action: 'enhance', prompt: 'x', options: { size: '1000:1040' } }],
  // translate
  ['translate/basic', { action: 'translate', prompt: 'un chat sur une fenêtre' }],
  ['translate/unicode', { action: 'translate', prompt: 'قطة على النافذة 🐱 ' }],
  // variations
  ['variations/basic', { action: 'variations', prompt: 'a harbor' }],
  // surprise
  ['surprise/empty', { action: 'surprise', prompt: '' }],
  ['surprise/theme+ingredients', { action: 'surprise', prompt: 'autumn', options: { ingredients: { subject: 'a teapot', 'medium  name': '  ink wash ', empty: '', num: 5, long_key_name_over_twenty_chars: 'kept key cut' }, taste: ['moody', '', 'film grain', 7], size: '1024x1536', references: 2, lockedStyle: 'oil paint', model: 'gpt-image-1' } }],
  ['surprise/array ingredients', { action: 'surprise', prompt: '', options: { ingredients: ['one', 'two'], taste: [] } }],
  ['surprise/many ingredients', { action: 'surprise', prompt: '', options: { ingredients: Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`k${i}`, `v${i}`])) } }],
  ['surprise/numeric keys', { action: 'surprise', prompt: '', options: { ingredients: { b: 'bee', 10: 'ten', 2: 'two', a: 'ay' } } }],
  // ideas
  ['ideas/basic', { action: 'ideas', prompt: 'a fox' }],
  ['ideas/like+avoid', { action: 'ideas', prompt: 'a fox', options: { like: { title: 'Fox  at dawn', prompt: 'A red fox...' }, avoid: ['Fox at dawn', '', 'Neon fox', 3], size: '16:9', references: 1, referenceRoles: ['subject'] } }],
  ['ideas/like not object', { action: 'ideas', prompt: 'a fox', options: { like: 'yes', avoid: 'none' } }],
  // tag
  ['tag/basic', { action: 'tag', prompt: 'a fox in snow' }],
  // fix
  ['fix/none', { action: 'fix', prompt: 'Mickey Mouse drinking cola' }],
  ['fix/error', { action: 'fix', prompt: 'x', error: 'moderation_blocked: ' + 'z'.repeat(2100) }],
  ['fix/complaint', { action: 'fix', prompt: 'x', complaint: 'the hands look wrong' }],
  ['fix/both', { action: 'fix', prompt: 'x', error: 'bad', complaint: 'ugly', frames: 3 }],
  ['fix/non-string error', { action: 'fix', prompt: 'x', error: 5, complaint: '' }],
  // storyboard
  ['storyboard/default', { action: 'storyboard', prompt: 'a robot day' }],
  ['storyboard/frames 6', { action: 'storyboard', prompt: 'a robot day', frames: 6 }],
  ['storyboard/frames string', { action: 'storyboard', prompt: 'a robot day', frames: '2.5' }],
  ['storyboard/frames 0', { action: 'storyboard', prompt: 'a robot day', frames: 0 }],
  // look
  ['look/basic', { action: 'look', prompt: 'a cat, 35mm film' }],
  // style_mix
  ['style_mix/basic', { action: 'style_mix', prompt: '', options: { styles: [{ weight: 60.5, name: 'Neon', text: 'neon  glow' }, { weight: '40', name: 'Paper', text: 'paper cut' }, { name: 5 }, null] } }],
  ['style_mix/no styles', { action: 'style_mix', prompt: '' }],
  ['style_mix/negative weight', { action: 'style_mix', prompt: '', options: { styles: [{ weight: -0.4, name: 'A', text: 'a' }, { weight: 1e21, name: 'B', text: 'b' }] } }],
  // style_suggest, remix
  ['style_suggest/basic', { action: 'style_suggest', prompt: 'a cozy cafe' }],
  ['remix/basic', { action: 'remix', prompt: 'a fox in snow' }],
  // deck_outline
  ['deck_outline/defaults', { action: 'deck_outline', prompt: 'A lesson on fractions' }],
  ['deck_outline/full options', { action: 'deck_outline', prompt: 'Pitch for a coffee app', options: { count: 8.4, aspect: '4:3', theme: 'midnight', consistent: true, locks: { palette: false, shapes: false }, storyline: 'pitch', density: 'minimal', audience: '  seed   investors ', tone: 'confident', language: 'German' } }],
  ['deck_outline/style + inconsistent', { action: 'deck_outline', prompt: 'x', options: { count: '0', aspect: '3:2', theme: 'nope', consistent: false, style: '  Risograph, pink and teal  ', storyline: 'toString', density: 'detailed' } }],
  ['deck_outline/all locks off', { action: 'deck_outline', prompt: 'x', options: { count: 99, locks: { background: false, palette: false, typography: false, shapes: false }, theme: 'luxe' } }],
  ['deck_outline/locks truthy string', { action: 'deck_outline', prompt: 'x', options: { count: -5, locks: 'yes', theme: 'corporate', storyline: 'lesson' } }],
  ['deck_outline/each theme', { action: 'deck_outline', prompt: 'x', options: { theme: 'neon', storyline: 'qbr', density: 'balanced' } }],
  // deck_rewrite
  ['deck_rewrite/basic', { action: 'deck_rewrite', prompt: 'Make it shorter', options: { deck: { title: 'Fractions', style: 'Paper  theme', titles: DECK.titles }, slide: { title: 'Adding', n: 1.5, big: 1e21, small: 1e-7, nested: { 2: 'b', 1: 'a', z: [true, null, 'q"\\\n\u0001'] } }, audience: 'kids' } }],
  ['deck_rewrite/inconsistent no deck', { action: 'deck_rewrite', prompt: 'Change colors', options: { consistent: false, slide: 'just a string' } }],
  ['deck_rewrite/no slide', { action: 'deck_rewrite', prompt: 'x', options: {} }],
  // slide_insert
  ['slide_insert/after 1', { action: 'slide_insert', prompt: 'A slide on equivalent fractions', options: { deck: DECK, after: 1, description: '  Fractions lesson  ' } }],
  ['slide_insert/at end', { action: 'slide_insert', prompt: 'Summary', options: { deck: DECK, after: 9, consistent: false, language: 'French' } }],
  ['slide_insert/first', { action: 'slide_insert', prompt: 'Intro', options: { deck: DECK, after: 'x', description: 0 } }],
  // deck_continue
  ['deck_continue/no prompt', { action: 'deck_continue', prompt: '', options: { deck: DECK, add: 3 } }],
  ['deck_continue/one, open end', { action: 'deck_continue', prompt: 'Fractions', options: { deck: { ...DECK, closing: false }, add: 0, consistent: false, density: 'detailed', tone: 'warm' } }],
  ['deck_continue/no deck', { action: 'deck_continue', prompt: '', options: { add: '2' } }],
  // deck_critique
  ['deck_critique/basic', { action: 'deck_critique', prompt: 'Teach Year 5 fractions', options: { deck: DECK } }],
  ['deck_critique/empty', { action: 'deck_critique', prompt: '' }],
  // deck_retarget
  ['deck_retarget/target 5', { action: 'deck_retarget', prompt: 'A 5 minute version', options: { deck: DECK, target: 5, description: 'Original desc' } }],
  ['deck_retarget/auto', { action: 'deck_retarget', prompt: 'Make it for parents', options: { deck: DECK, target: 'auto', consistent: false } }],
  ['deck_retarget/huge', { action: 'deck_retarget', prompt: 'x', options: { deck: DECK, target: 99 } }],
  // deck_translate
  ['deck_translate/basic', { action: 'deck_translate', prompt: 'German', options: { deck: DECK } }],
  ['deck_translate/no deck', { action: 'deck_translate', prompt: 'Arabic' }],
  // deck_notes
  ['deck_notes/basic', { action: 'deck_notes', prompt: 'Teach fractions', options: { deck: DECK } }],
  // deck_worksheet
  ['deck_worksheet/defaults', { action: 'deck_worksheet', prompt: '', options: { deck: DECK } }],
  ['deck_worksheet/counts', { action: 'deck_worksheet', prompt: 'Keep it easy', options: { deck: DECK, worksheet: { practice: 9, quiz: '1.5' } } }],
  ['deck_worksheet/nan', { action: 'deck_worksheet', prompt: '', options: { deck: DECK, worksheet: { practice: 'many', quiz: null } } }],
  // slide_steps
  ['slide_steps/basic', { action: 'slide_steps', prompt: '', options: { deck: { title: 'Fractions' }, slide: SLIDES[1] } }],
  ['slide_steps/no slide', { action: 'slide_steps', prompt: '', options: {} }],
  // deck_enhance
  ['deck_enhance/basic', { action: 'deck_enhance', prompt: 'fractions deck' }],
  // campaign_plan
  ['campaign_plan/defaults', { action: 'campaign_plan', prompt: 'Launch our SPF 50 sunscreen' }],
  ['campaign_plan/options', { action: 'campaign_plan', prompt: 'Launch', options: { formats: ['banner', 'post', 'banner', 'bogus', 'header', 'poster'], tone: 'premium', brand: '  Glow  Co ', cta: 'Shop the drop', language: 'Spanish' } }],
  ['campaign_plan/style + tone', { action: 'campaign_plan', prompt: 'Launch', options: { style: 'Risograph print', tone: 'urgent', formats: [] } }],
  ['campaign_plan/style auto', { action: 'campaign_plan', prompt: 'Launch', options: { style: 'Risograph print', tone: 'auto', formats: 'post' } }],
  // campaign_asset
  ['campaign_asset/new format', { action: 'campaign_asset', prompt: '', options: { campaign: CAMPAIGN, format: 'thumbnail', tone: 'bold' } }],
  ['campaign_asset/revise', { action: 'campaign_asset', prompt: 'Shorter headline', options: { campaign: CAMPAIGN, format: 'story', asset: CAMPAIGN.assets[1] } }],
  ['campaign_asset/fresh take bad format', { action: 'campaign_asset', prompt: '', options: { campaign: { name: 'X', tagline: 7, assets: [] }, format: 'nope', formats: ['header'], asset: { headline: 'Old', extra: 1.0 } } }],
  ['campaign_asset/no campaign', { action: 'campaign_asset', prompt: '' }],
  // campaign_copy
  ['campaign_copy/basic', { action: 'campaign_copy', prompt: 'more emotional', options: { campaign: CAMPAIGN, format: 'post', asset: { headline: 'Glow', subline: null, cta: 'Shop', layout: 'x' } } }],
  ['campaign_copy/asset string', { action: 'campaign_copy', prompt: '', options: { campaign: CAMPAIGN, asset: 'yes' } }],
  ['campaign_copy/no asset', { action: 'campaign_copy', prompt: '', options: { language: 'Italian', brand: 'Glow' } }],
  // worksheet_plan
  ['worksheet_plan/defaults', { action: 'worksheet_plan', prompt: 'Adding within 10, Year 1' }],
  ['worksheet_plan/options', { action: 'worksheet_plan', prompt: 'Spelling', options: { pages: 4.6, language: 'French', title: 'Super  Speller', subtitle: 'Sheet 2' } }],
  ['worksheet_plan/pages bad', { action: 'worksheet_plan', prompt: 'x', options: { pages: 0, language: '' } }],
  ['worksheet_plan/pages huge', { action: 'worksheet_plan', prompt: 'x', options: { pages: 50 } }],
  // errors before any call
  ['error/unknown action', { action: 'paint' }],
  ['error/missing action', {}],
  ['error/needs prompt', { action: 'enhance', prompt: '   ' }],
  ['error/needs prompt deck', { action: 'deck_outline', prompt: '' }],
  ['error/prompt not string', { action: 'translate', prompt: 42 }],
]

// ---------------------------------------------------------------------------
// parsers.json: answers -> result
// ---------------------------------------------------------------------------

const B = (action, options, extra = {}) => ({ action, prompt: 'p', ...(options ? { options } : {}), ...extra })
const parserCases = [
  // enhance
  ['enhance/json', B('enhance'), GOOD.enhance],
  ['enhance/fenced', B('enhance', { level: 'polish' }), '```json\n{"kind": "TEXT", "prompt": "Poster with \\"Blue Notes\\"", "changes": ["a", "", "c  d"]}\n```'],
  ['enhance/prose around', B('enhance'), 'Here is the result:\n{"kind": "weird", "prompt": "  \\"A quoted prompt\\"  ", "changes": "nope"}\nHope it helps!'],
  ['enhance/director lines', B('enhance', { level: 'director' }), '{"kind": "scene", "prompt": "Goal:  a   fox\\n\\n  Subject: red fox \\r\\nAvoid: blur", "changes": ["1","2","3","4","5","6","7"]}'],
  ['enhance/plain text fallback', B('enhance'), 'Enhanced prompt: A fox in the snow, cinematic'],
  ['enhance/truncated', B('enhance'), '{"kind": "photo", "prompt": "A fox in'],
  ['enhance/truncated max tokens', B('enhance'), '{"kind": "photo", "prompt": "A fox in', 'max-tokens'],
  ['enhance/empty', B('enhance'), ''],
  ['enhance/empty max tokens', B('enhance'), '', 'max-tokens'],
  ['enhance/empty prompt field', B('enhance'), '{"prompt": "   "}'],
  ['enhance/prompt not string', B('enhance'), '{"prompt": 5, "kind": "photo"}'],
  ['enhance/finish error', B('enhance'), GOOD.enhance, 'error'],
  ['enhance/finish aborted', B('enhance'), GOOD.enhance, 'aborted'],
  ['enhance/long changes', B('enhance'), JSON.stringify({ kind: 'Logo', prompt: 'x', changes: ['a'.repeat(100), 3] })],
  // translate (default path)
  ['translate/plain', B('translate'), GOOD.translate],
  ['translate/quoted', B('translate'), '“Un gato”'],
  ['translate/here is', B('translate'), "Here's the translation: 'A dog'"],
  ['translate/fenced', B('translate'), '```text\nA dog on a bike\n```'],
  ['translate/empty', B('translate'), '   '],
  ['translate/max tokens', B('translate'), '', 'max-tokens'],
  ['translate/single quote char', B('translate'), '"'],
  ['translate/TRANSLATION prefix', B('translate'), 'TRANSLATION :  A bird'],
  // variations
  ['variations/json', B('variations'), GOOD.variations],
  ['variations/objects', B('variations'), '[{"prompt": "One"}, "Two", 3, null, {"prompt": 4}, "six", "seven"]'],
  ['variations/numbered list', B('variations'), '1. A harbor at dawn with misty boats\n2) A harbor at noon with bright sails\n- short\n• A harbor at night with lanterns glowing\n* Prompt: "A harbor in winter covered in snow"'],
  ['variations/bad json fallback', B('variations'), '[not json]\nA long enough line that counts as a variation'],
  ['variations/empty array', B('variations'), '[]'],
  ['variations/empty', B('variations'), '', 'max-tokens'],
  ['variations/fenced', B('variations'), '```json\n["A harbor at dawn"]\n```'],
  // surprise
  ['surprise/json', B('surprise'), GOOD.surprise],
  ['surprise/plain', B('surprise'), 'A clockwork whale drifting through clouds'],
  ['surprise/brace text', B('surprise'), '{not json'],
  ['surprise/empty prompt', B('surprise'), '{"title": "x", "prompt": ""}'],
  ['surprise/empty', B('surprise'), '', 'max-tokens'],
  ['surprise/title quotes', B('surprise'), '{"title": "  The \\"Whale\\"\'.\\"  ", "hook": 5, "prompt": "\'A whale\'"}'],
  // ideas
  ['ideas/json', B('ideas'), GOOD.ideas],
  ['ideas/five', B('ideas'), JSON.stringify(Array.from({ length: 5 }, (_, i) => ({ angle: `Angle ${i}`, prompt: `Prompt number ${i} is long enough`, palette: '#fff' })))],
  ['ideas/short prompts', B('ideas'), '[{"prompt": "short"}]'],
  ['ideas/object', B('ideas'), '{"ideas": [{"prompt": "a long enough prompt here"}]}'],
  ['ideas/empty', B('ideas'), ''],
  ['ideas/max tokens', B('ideas'), '[{"prompt": "cut', 'max-tokens'],
  ['ideas/palette edge', B('ideas'), JSON.stringify([{ prompt: 'A long enough prompt here', palette: [' #ABCDEF ', '#abcdef', '#FfF', '#12', 7, null, '#000000', '#111111', '#222222', '#333333'] }])],
  // tag
  ['tag/json', B('tag'), GOOD.tag],
  ['tag/no title', B('tag'), '{"tags": ["a"]}'],
  ['tag/no tags', B('tag'), '{"title": "Just A Title That Is Very Long Indeed And Goes Past Forty Eight"}'],
  ['tag/many tags', B('tag'), '{"title": "T", "tags": ["a","b","c","d","e","f","g", "", 5, "A very long tag that is over twenty four"]}'],
  ['tag/empty', B('tag'), '', 'max-tokens'],
  // fix
  ['fix/json', B('fix'), GOOD.fix],
  ['fix/no prompt', B('fix'), '{"explanation": "x"}'],
  ['fix/prose', B('fix'), 'Sure! {"explanation": "  Too   long ", "prompt": "Prompt: A short sign"} done'],
  ['fix/max tokens', B('fix'), '{"explanation": "x"', 'max-tokens'],
  // storyboard
  ['storyboard/json', B('storyboard'), GOOD.storyboard],
  ['storyboard/limit 2', B('storyboard', undefined, { frames: 1 }), JSON.stringify({ frames: Array.from({ length: 5 }, (_, i) => ({ title: `F${i}`, prompt: `Frame ${i} prompt text here` })) })],
  ['storyboard/limit 8', B('storyboard', undefined, { frames: 20 }), JSON.stringify({ title: '', frames: Array.from({ length: 10 }, (_, i) => ({ prompt: `Frame ${i} prompt text here` })) })],
  ['storyboard/frames 2.5', B('storyboard', undefined, { frames: 2.5 }), JSON.stringify({ frames: Array.from({ length: 5 }, (_, i) => ({ prompt: `Frame ${i} prompt text here` })) })],
  ['storyboard/no frames', B('storyboard'), '{"title": "x", "frames": [{"prompt": "short"}]}'],
  ['storyboard/empty', B('storyboard'), ''],
  // look
  ['look/json', B('look'), GOOD.look],
  ['look/no name', B('look'), '{"style": "grainy film"}'],
  ['look/none', B('look'), '{"name": "x"}'],
  // style_mix
  ['style_mix/json', B('style_mix'), GOOD.style_mix],
  ['style_mix/no name', B('style_mix'), '{"style": "x", "tags": "a"}'],
  ['style_mix/none', B('style_mix'), '[]', 'max-tokens'],
  // style_suggest
  ['style_suggest/array', B('style_suggest'), GOOD.style_suggest],
  ['style_suggest/object styles', B('style_suggest'), '{"styles": {"name": "x"}}'],
  ['style_suggest/object only', B('style_suggest'), '{"name": "Risograph", "style": "two-color risograph print"}'],
  ['style_suggest/nested array', B('style_suggest'), '{"styles": [{"name": "Risograph", "style": "two-color risograph print", "why": "fun", "tags": ["A","a"]}, {"name": "", "style": "long enough style"}]}'],
  ['style_suggest/empty', B('style_suggest'), ''],
  // remix
  ['remix/json', B('remix'), GOOD.remix],
  ['remix/filtered', B('remix'), JSON.stringify([{ axis: 'TIME', change: '', prompt: 'A fox at night under stars' }, { axis: 'angle', change: 'low angle', prompt: 'short' }])],
  ['remix/empty', B('remix'), '', 'max-tokens'],
  // deck_outline
  ['deck_outline/json', B('deck_outline', { count: 5 }), GOOD.deck_outline],
  ['deck_outline/count cut', B('deck_outline', { count: 1 }), GOOD.deck_outline],
  ['deck_outline/inconsistent', B('deck_outline', { consistent: false }), JSON.stringify({ slides: [{ title: 'A', style: { bg: 'navy', font_style: 'serif' }, background_hex: ' #ABCDEF ', palette: ['#000000', 'bad', '#FFFFFF'] }, { title: 'B', layout_type: 'nonsense', math: 'x^2 = 4' }] })],
  ['deck_outline/no style', B('deck_outline'), '{"slides": [{"content": "Only content"}], "style": "string style"}'],
  ['deck_outline/no slides', B('deck_outline'), '{"title": "x", "slides": []}'],
  ['deck_outline/empty slides', B('deck_outline'), '{"slides": [{"kind": "x"}, null, 5]}'],
  ['deck_outline/truncated', B('deck_outline'), '{"title": "x", "slides": [{"title": "A"', 'max-tokens'],
  ['deck_outline/fenced', B('deck_outline'), '```json\n{"slides": [{"title": "Fenced", "content": "1/2 of 3/4 is 3/8"}]}\n```'],
  // deck_rewrite / slide_insert
  ['deck_rewrite/json', B('deck_rewrite'), GOOD.deck_rewrite],
  ['deck_rewrite/style with consistent', B('deck_rewrite'), SLIDE_ANSWER({ style: 'Own', background_hex: '#AABBCC', palette: ['#aabbcc', '#DDEEFF', 'no'] })],
  ['deck_rewrite/text alias', B('deck_rewrite'), '{"text": "Headline: Hi", "content": null}'],
  ['deck_rewrite/copy alias', B('deck_rewrite'), '{"copy": ["Headline: Hi", {"sub": "There"}]}'],
  ['deck_rewrite/empty', B('deck_rewrite'), '{"kind": "Cover"}'],
  ['deck_rewrite/array', B('deck_rewrite'), '[{"title": "A"}]'],
  ['slide_insert/json', B('slide_insert', { consistent: false }), GOOD.slide_insert],
  ['slide_insert/none', B('slide_insert'), 'nothing', 'max-tokens'],
  // deck_continue
  ['deck_continue/json', B('deck_continue', { add: 2 }), GOOD.deck_continue],
  ['deck_continue/limit add', B('deck_continue', { add: 1 }), GOOD.deck_continue],
  ['deck_continue/bare array', B('deck_continue', { add: 3 }), '[{"title": "A"}, {"title": "B"}]'],
  ['deck_continue/slide key', B('deck_continue'), '{"slide": {"title": "Single"}}'],
  ['deck_continue/bare object', B('deck_continue'), '{"title": "Bare", "content": "x"}'],
  ['deck_continue/object then array', B('deck_continue', { add: 2 }), 'Here: {"note": 1} and [{"title": "From array"}]'],
  ['deck_continue/none', B('deck_continue'), '{"note": "nothing"}'],
  // deck_critique
  ['deck_critique/json', B('deck_critique', { deck: DECK }), GOOD.deck_critique],
  ['deck_critique/unknown refs', B('deck_critique', { deck: DECK }), JSON.stringify({ summary: '', score: '11', fixes: [{ type: 'remove', slide: 'S9', title: 'Gone', reason: 'x' }, { type: 'remove', ref: 3, title: 'Dup', reason: 'Repeats' }, { type: 'move', slide: 'S2', title: 'Self', after: 'S2' }, { type: 'move', slide: 'S2', title: 'Bad after', after: 'S7' }, { type: 'rewrite', slide: 'S1', title: 'No instruction' }, { type: 'split', slide: 'S1', title: 'Unknown type' }, { type: 'remove', slide: 'S1', title: '' }] })],
  ['deck_critique/no deck', B('deck_critique'), JSON.stringify({ score: 0.4, fixes: [{ type: 'MOVE', slide: 'slide 12', title: 'Any', reason: 'r', after: 'after slide 004' }] })],
  ['deck_critique/array', B('deck_critique'), '[{"type": "remove", "slide": "S1", "title": "From array"}]'],
  ['deck_critique/summary only', B('deck_critique'), '{"summary": "Strong deck", "score": 10}'],
  ['deck_critique/nothing', B('deck_critique'), '{"fixes": []}'],
  ['deck_critique/many', B('deck_critique'), JSON.stringify({ fixes: Array.from({ length: 10 }, (_, i) => ({ type: 'remove', slide: `S${i + 1}`, title: `Fix ${i}` })) })],
  // deck_retarget
  ['deck_retarget/json', B('deck_retarget', { target: 2 }), GOOD.deck_retarget],
  ['deck_retarget/limit', B('deck_retarget', { target: 1, consistent: false }), '{"title": "x", "slides": [{"title": "A", "style": "s"}, {"title": "B"}]}'],
  ['deck_retarget/array', B('deck_retarget'), '[{"title": "A"}]'],
  ['deck_retarget/none', B('deck_retarget'), '{"slides": [{}]}'],
  // deck_translate
  ['deck_translate/json', B('deck_translate'), GOOD.deck_translate],
  ['deck_translate/refs', B('deck_translate'), '{"slides": [{"ref": 2, "title": "Zwei"}, {"slide": "x", "title": "drop"}, {"slide": "S3", "content": {"headline": "Drei"}}]}'],
  ['deck_translate/none', B('deck_translate'), '{"title": "only"}'],
  // deck_notes
  ['deck_notes/json', B('deck_notes'), GOOD.deck_notes],
  ['deck_notes/qa only', B('deck_notes'), JSON.stringify({ qa: Array.from({ length: 10 }, (_, i) => ({ question: `Q${i}?`, answer: ['line', i] })) })],
  ['deck_notes/array', B('deck_notes'), '[{"ref": "S1", "notes": "- hi"}]'],
  ['deck_notes/none', B('deck_notes'), '{"slides": [{"slide": "S1"}], "qa": [{"q": "x"}]}'],
  // deck_worksheet
  ['deck_worksheet/json', B('deck_worksheet'), GOOD.deck_worksheet],
  ['deck_worksheet/quiz edge', B('deck_worksheet'), JSON.stringify({ items: [
    { type: 'QUIZ', level: 'x', q: 'Pick one', choices: ['A. 1', 'B: 2', 'C) 3', 'D 4'], answer: '(B)' },
    { type: 'quiz', q: 'By text', choices: ['1/2', '3 / 4', 'x', 'y'], answer: '3/4' },
    { type: 'quiz', q: 'Three choices', choices: ['a', 'b', 'c'], answer: 'A' },
    { type: 'quiz', q: 'Bad answer', choices: ['a', 'b', 'c', 'd'], answer: 'E' },
    { type: 'quiz', q: 'Letter then text', choices: ['5', '6', '7', '8'], answer: 'd) 8' },
    { type: 'practice', question: 'Practice q', answer: 12, solution: { step_1: 'x', step_2: 'y' } },
    { type: 'practice', q: 'No answer' },
  ] })],
  ['deck_worksheet/none', B('deck_worksheet'), '{"items": []}', 'max-tokens'],
  // slide_steps
  ['slide_steps/json', B('slide_steps'), GOOD.slide_steps],
  ['slide_steps/array', B('slide_steps'), '["$1/2$", {"text": "$2/4$"}, {"step": "$3/4$"}, 5, null]'],
  ['slide_steps/one step', B('slide_steps'), '{"steps": ["only"]}'],
  ['slide_steps/many', B('slide_steps'), JSON.stringify({ steps: Array.from({ length: 12 }, (_, i) => `step ${i}`) })],
  // deck_enhance
  ['deck_enhance/fenced', B('deck_enhance'), GOOD.deck_enhance],
  ['deck_enhance/empty', B('deck_enhance'), '``````'],
  // campaign_plan
  ['campaign_plan/json', B('campaign_plan', { formats: ['post', 'story'] }), GOOD.campaign_plan],
  ['campaign_plan/unmatched', B('campaign_plan', { formats: ['banner', 'post', 'story'] }), JSON.stringify({ assets: [{ format: 'tiktok', headline: 'A' }, { format: 'POST', headline: 'B', caption: ['x'] }, { headline: '', visual: '' }, { format: 'story', headline: 'C' }] })],
  ['campaign_plan/defaults style', B('campaign_plan'), JSON.stringify({ name: '', style: ['x'], keyVisual: 'kv', assets: [{ format: 'post', headline: 'Hi', visual: 'v' }] })],
  ['campaign_plan/none', B('campaign_plan'), '{"assets": []}'],
  ['campaign_plan/array', B('campaign_plan'), '[1]'],
  // campaign_asset
  ['campaign_asset/json', B('campaign_asset', { format: 'banner' }), GOOD.campaign_asset],
  ['campaign_asset/bare', B('campaign_asset', { formats: ['poster'] }), '{"headline": "Bare", "caption": "  cap  "}'],
  ['campaign_asset/none', B('campaign_asset'), '{"asset": {"headline": ""}}'],
  // campaign_copy
  ['campaign_copy/json', B('campaign_copy'), GOOD.campaign_copy],
  ['campaign_copy/array', B('campaign_copy'), '[{"headline": "A"}, {"headline": "B"}, {"headline": "C"}, {"headline": "D"}]'],
  ['campaign_copy/none', B('campaign_copy'), '{"options": []}'],
  // worksheet_plan
  ['worksheet_plan/json', B('worksheet_plan'), GOOD.worksheet_plan],
  ['worksheet_plan/title kept', B('worksheet_plan', { title: 'My Pack', subtitle: 'Ribbon', pages: 1 }), JSON.stringify({ title: 'Model title', pages: [{ sections: [{ columns: 'x', items: ['q1'] }] }, { heading: 'P2', sections: [{ items: ['q2'] }] }] })],
  ['worksheet_plan/limits', B('worksheet_plan', { pages: 6 }), JSON.stringify({ pages: [{ sections: Array.from({ length: 6 }, (_, s) => ({ title: `S${s}`, columns: 9, items: Array.from({ length: 20 }, (_, i) => ({ q: `(${i + 1}) ${i} + 1 = □`, answer: i + 1 })) })) }, { sections: [{ items: [] }] }, { heading: 'Third', sections: [{ columns: 0.4, items: [{ q: 'B) long' }] }] }] })],
  ['worksheet_plan/none', B('worksheet_plan'), '{"pages": []}'],
  ['worksheet_plan/max tokens', B('worksheet_plan'), '{"pages": [', 'max-tokens'],
  // Unicode: UTF-16 cuts, JS whitespace, line separators
  ['unicode/tag emoji cut', B('tag'), JSON.stringify({ title: '😀'.repeat(23) + 'abcd', tags: ['ÉTÉ', '  spaced　out ', 'x'.repeat(30)] })],
  ['unicode/u2028 fence', B('look'), 'Style below ```json\n{"name": "Line Sep", "style": "ink wash,   soft   grey"}\n```'],
  ['unicode/arabic surprise', B('surprise'), '{"title": "قمر.", "hook": "قصة", "prompt": "«قمر» فوق مدينة قديمة عند الغروب"}'],
  ['unicode/nel not whitespace', B('translate'), '\u0085A cat\u0085'],
  ['unicode/bom trimmed', B('translate'), '﻿  "A dog"  ﻿'],
  ['unicode/deck math emoji', B('deck_rewrite'), JSON.stringify({ title: 'Pizza 🍕 maths', content: 'Example: 🍕 1/2 + 1/4 = 3/4 and x² stays / Answer: (2 + 3) * 4 = 20' })],
]

// ---------------------------------------------------------------------------
// functions.json: direct helper calls
// ---------------------------------------------------------------------------

const fn = (name, f, args) => {
  const out = f(...args)
  return { fn: name, args, out: out === undefined ? null : wellFormed(JSON.parse(JSON.stringify(out))) }
}
const functionCases = [
  ...[
    '  Prompt: a cat  ',
    '```\nA dog\n```',
    '```JSON\nA dog```',
    '"quoted"',
    '“curly”',
    "'single'",
    '"mismatch”',
    '"',
    'Here is your enhanced prompt: x',
    "here's the prompt for you: y",
    'Here is: no',
    'Here is a line\nwith: colon',
    'enhanced prompt  :  z',
    'Prompts: no prefix',
    ' ﻿ padded  ',
    '\u0085 nel kept',
    '```a\n```b```',
    '``` ```',
  ].map((t) => fn('cleanPrompt', assist.cleanPrompt, [t])),
  ...[
    ['{"a": 1}', '{'],
    ['```json\n{"a": [1, 2]}\n```', '{'],
    ['Sure:\n```json\n{"a": 1}\n```\nmore', '{'],
    ['prefix ```\n[1,2]\n```', '['],
    ['```js\r\n{"a": 2}\r\n```', '{'],
    ['{"a": 1} and {"b": 2}', '{'],
    ['}{', '{'],
    ['no json', '['],
    ['{"a": "```x"}', '{'],
    ['[1, 2.50, 1e3, -0, 12345678901234567890]', '['],
    ['{"dup": 1, "x": 2, "dup": 3}', '{'],
    ['{"2": "b", "1": "a", "z": 0}', '{'],
    ['  ```\n```\n{"a":1}', '{'],
  ].map((args) => fn('parseJsonAnswer', assist.parseJsonAnswer, args)),
  ...[
    '["one long variation here", "two"]',
    '1. first long variation text\n\n2. second long variation text',
    '[]\n- a variation from the list',
    'garbage',
  ].map((t) => fn('parseVariations', assist.parseVariations, [t])),
  ...['1536x1024', '1024 X 1536', '16:9', '1:1', '7×3', 'auto', '', '0x5', '100x', ' 4 : 3 ', '1000000000000000000000x5'].map((s) => fn('describeSize', assist.describeSize, [s])),
  fn('describeSize', assist.describeSize, [1024]),
  fn('describeSize', assist.describeSize, [null]),
  ...[
    [{ size: '1024x1024', references: 2.9, referenceRoles: ['subject', 'product'], lockedStyle: 'pastel', model: 'gpt' }, { refs: true }],
    [{ size: '1024x1024', references: 2, referenceRoles: ['subject'] }, { refs: false }],
    [null, {}],
    [{ references: 20 }, {}],
    [{ references: 1, referenceRoles: ['style', 'layout'] }, {}],
    [{ lockedStyle: 'x'.repeat(700) }, {}],
  ].map((args) => fn('contextBlock', assist.contextBlock, args)),
  ...[
    ['Example: 3/4 + 1/8 = 7/8', []],
    ['Solve x^2 - 5x + 6 = 0 now', []],
    ['Dates 2020-2024 and 3 - 4 stay', []],
    ['Text / with / slashes and 1/2', []],
    ['Already [Eq 1] and 1/2 + 1/4 = ?', ['1/2+1/4 = ?']],
    ['a=1, b=2, c=3, d=4, e=5, f=6, g=7, h=8', []],
    ['f(x) = 3x + 2 and (x + 1)/(x - 2)', []],
    ['2 × 3 = 6 and 10 ÷ 2 = 5, x ≤ 4', []],
    ['Price 3,50 * 2 = 7,00', []],
    ['abc1/2 stays', []],
    ['Write 3 /4 and 3/ 4', []],
    ['sqrt(16) = 4', []],
    ['', []],
  ].map((args) => fn('liftMath', deck.liftMath, args)),
  ...[
    [['$x^2$', { expression: ' a  =  b ' }, 5, '', '  ']],
    ['  $$y = 2$$  '],
    ['   '],
    [[1, 2, '3', '4', '5', '6', '7', '8']],
    [{ expression: 'x' }],
  ].map((args) => fn('mathList', deck.mathList, args)),
  ...[
    {},
    { count: 7.5, aspect: '9:16', theme: 'paper', consistent: 0, locks: { typography: false }, style: '  s ', storyline: 'talk', density: 'minimal', audience: 'a', tone: 't', language: 'l' },
    { count: 'abc', aspect: 1, theme: 'constructor', locks: null },
  ].map((raw) => fn('deckOptions', deck.deckOptions, [raw])),
  ...[{}, { formats: ['story', 'story', 'header'], tone: 'playful', brand: 'B', cta: 'C', style: 'S', language: 'L' }, { formats: ['x'], tone: 'nope' }].map((raw) => fn('campaignOptions', campaign.campaignOptions, [raw])),
  ...[{}, { pages: '3' }, { pages: -2, language: 'German', title: 'T', subtitle: 'S' }, { pages: 'x' }].map((raw) => fn('worksheetOptions', worksheet.worksheetOptions, [raw])),
]

// ---------------------------------------------------------------------------
// Adversarial cases (hand written): Unicode cuts, JS whitespace, odd numbers,
// broken JSON, nested fences, prototype-looking keys, huge inputs.
// ---------------------------------------------------------------------------

const EMOJI_AT = (n, tail = '😀') => 'x'.repeat(n - 1) + tail // the emoji straddles a cut at n UTF-16 units
const PROTO = (json) => JSON.parse(json) // keeps "__proto__" as an own key, like the route's JSON.parse

const adversarialPromptCases = [
  ['adv/enhance huge prompt', { action: 'enhance', prompt: '🦊 a fox '.repeat(4000), options: { level: 'director', lockedStyle: EMOJI_AT(600), model: EMOJI_AT(80) } }],
  ['adv/enhance level array', { action: 'enhance', prompt: 'x', options: { level: ['polish'], size: '1024\u00a0x\u00a0768', references: 'Infinity', referenceRoles: [['subject'], 5, 'style'] } }],
  ['adv/enhance odd sizes', { action: 'enhance', prompt: 'x', options: { size: '१०२४x७६८', references: '0x2' } }],
  ['adv/enhance size newline', { action: 'enhance', prompt: 'x', options: { size: '1024x768\n', references: [3], referenceRoles: ['edit', 'edit', 'edit', 'edit'] } }],
  ['adv/enhance size spaces', { action: 'enhance', prompt: 'x', options: { size: '\u3000 640 X 480 \ufeff', references: true } }],
  ['adv/translate unicode spaces', { action: 'translate', prompt: '\u2028\u3000 chat\u00a0noir \ufeff' }],
  ['adv/translate nel is text', { action: 'translate', prompt: '\u0085' }],
  ['adv/translate zwsp is text', { action: 'translate', prompt: '\u200b' }],
  ['adv/translate only js space', { action: 'translate', prompt: '\u3000\ufeff\u2029' }],
  ['adv/surprise emoji keys', { action: 'surprise', prompt: '', options: { ingredients: { [EMOJI_AT(20)]: EMOJI_AT(200), '\u00a0': 'nbsp key', ok: ['arr', 'ay'], obj: { a: 1 } }, taste: [EMOJI_AT(40), '\u2028'] } }],
  ['adv/surprise proto key', { action: 'surprise', prompt: '', options: PROTO('{"ingredients": {"__proto__": "proto value", "4294967295": "big", "4294967294": "index", "01": "zero one", "1": "one"}}') }],
  ['adv/ideas emoji cuts', { action: 'ideas', prompt: 'a fox', options: { like: { title: EMOJI_AT(80), prompt: EMOJI_AT(1500) }, avoid: Array.from({ length: 20 }, (_, i) => EMOJI_AT(80, `😀${i}`)) } }],
  ['adv/ideas like array', { action: 'ideas', prompt: 'a fox', options: { like: ['x'], avoid: [null, {}, []] } }],
  ['adv/fix error emoji cut', { action: 'fix', prompt: 'x', error: EMOJI_AT(2000) + ' tail', complaint: '\u0085' }],
  ['adv/storyboard frames string spaces', { action: 'storyboard', prompt: 'x', frames: '  3  ' }],
  ['adv/storyboard frames true', { action: 'storyboard', prompt: 'x', frames: true }],
  ['adv/storyboard frames hex', { action: 'storyboard', prompt: 'x', frames: '0x5' }],
  ['adv/storyboard frames array', { action: 'storyboard', prompt: 'x', frames: [7] }],
  ['adv/storyboard frames Infinity', { action: 'storyboard', prompt: 'x', frames: '-Infinity' }],
  ['adv/storyboard frames tiny', { action: 'storyboard', prompt: 'x', frames: 1e-7 }],
  ['adv/style_mix odd weights', { action: 'style_mix', prompt: '', options: { styles: [{ weight: '0x10', name: 'Hex', text: 'h' }, { weight: '  7.5  ', name: 'Pad\u2028ded', text: '\u00a0nbsp\u00a0' }, { weight: [3], name: 'Arr' }, { weight: true, name: 'Bool' }, { weight: '1e3', name: EMOJI_AT(60) }, { weight: 2.5 }, { weight: -2.5 }, { weight: '12px' }, 'str', 7] } }],
  ['adv/deck_outline unicode options', { action: 'deck_outline', prompt: 'x', options: { audience: '\u2028kids\ufeff\u0085', tone: EMOJI_AT(80), language: EMOJI_AT(40), style: '\u3000 Risograph \u2029' } }],
  ['adv/deck_outline array keys', { action: 'deck_outline', prompt: 'x', options: { theme: ['midnight'], storyline: ['pitch'], density: ['minimal'], count: [4], aspect: ['4:3'], consistent: 'false', locks: [] } }],
  ['adv/deck_outline count strings', { action: 'deck_outline', prompt: 'x', options: { count: ' 0x0C ', locks: { background: 0, palette: null, typography: 'false' } } }],
  ['adv/deck_outline options array', { action: 'deck_outline', prompt: 'x', options: [1, 2] }],
  ['adv/deck_rewrite stringify numbers', { action: 'deck_rewrite', prompt: 'x', options: { slide: PROTO('{"a": 0.30000000000000004, "b": -0, "c": 1e-7, "d": 123e-20, "e": 1.5e300, "f": 12345678901234567890, "4294967295": "not index", "4294967294": "index", "01": "str", "10": "ten", "2": "two", "__proto__": {"x": "\\u2028\\u0007\\u007f"}, "g": "😀\\ud83d\\ude00"}') } }],
  ['adv/slide_insert after 1.5', { action: 'slide_insert', prompt: 'x', options: { deck: DECK, after: 1.5 } }],
  ['adv/slide_insert after string', { action: 'slide_insert', prompt: 'x', options: { deck: DECK, after: ' 2 ', description: ['a', 'b'] } }],
  ['adv/slide_insert after negative', { action: 'slide_insert', prompt: 'x', options: { deck: DECK, after: -1, description: { a: 1 } } }],
  ['adv/slide_insert after Infinity', { action: 'slide_insert', prompt: 'x', options: { deck: DECK, after: 'Infinity', description: true } }],
  ['adv/slide_insert deck string', { action: 'slide_insert', prompt: 'x', options: { deck: 'not a deck', after: 1 } }],
  ['adv/deck_continue add 2.5', { action: 'deck_continue', prompt: '', options: { deck: { ...DECK, closing: 'yes' }, add: 2.5 } }],
  ['adv/deck_continue add 1e1', { action: 'deck_continue', prompt: '', options: { deck: { ...DECK, closing: 0 }, add: '1e1' } }],
  ['adv/deck_continue add 100', { action: 'deck_continue', prompt: '', options: { deck: { slides: [null, 5, 'x', { title: EMOJI_AT(120), summary: '  a \u2028 b  ' }] }, add: 100 } }],
  ['adv/deck_retarget target 0.4', { action: 'deck_retarget', prompt: 'x', options: { deck: DECK, target: 0.4 } }],
  ['adv/deck_retarget target 20.5', { action: 'deck_retarget', prompt: 'x', options: { deck: DECK, target: 20.5 } }],
  ['adv/deck_retarget target -3', { action: 'deck_retarget', prompt: 'x', options: { deck: DECK, target: '-3' } }],
  ['adv/deck_translate emoji', { action: 'deck_translate', prompt: 'German', options: { deck: { title: EMOJI_AT(200), slides: [{ ref: EMOJI_AT(8), title: EMOJI_AT(200), content: { a_b: ['😀', 1.5, { c_d: 'x' }], e: '' } }] } } }],
  ['adv/deck_worksheet worksheet null', { action: 'deck_worksheet', prompt: '', options: { deck: DECK, worksheet: null } }],
  ['adv/deck_worksheet counts odd', { action: 'deck_worksheet', prompt: '', options: { deck: DECK, worksheet: { practice: '2.5', quiz: [] } } }],
  ['adv/slide_steps slide string', { action: 'slide_steps', prompt: '', options: { deck: 'x', slide: 'just text' } }],
  ['adv/slide_steps slide zero', { action: 'slide_steps', prompt: '', options: { deck: { title: 5 }, slide: 0 } }],
  ['adv/campaign tone array auto', { action: 'campaign_plan', prompt: 'x', options: { style: 'Riso', tone: ['auto'] } }],
  ['adv/campaign tone array bold', { action: 'campaign_plan', prompt: 'x', options: { style: 'Riso', tone: ['bold'] } }],
  ['adv/campaign tone array no style', { action: 'campaign_plan', prompt: 'x', options: { tone: ['premium'] } }],
  ['adv/campaign formats odd', { action: 'campaign_plan', prompt: 'x', options: { formats: [1, null, 'post', ['story'], 'POST', 'post'] } }],
  ['adv/campaign_asset unicode campaign', { action: 'campaign_asset', prompt: '', options: { campaign: { name: EMOJI_AT(120), tagline: '\u2028', style: EMOJI_AT(2000), key_visual: 0, assets: [{ format: EMOJI_AT(20), headline: EMOJI_AT(200), subline: 0, cta: EMOJI_AT(60) }, 'x', null] }, asset: [1, 2], format: ['post'] } }],
  ['adv/campaign_copy asset true', { action: 'campaign_copy', prompt: '', options: { asset: true, campaign: 'x' } }],
  ['adv/worksheet pages string', { action: 'worksheet_plan', prompt: 'x', options: { pages: '2.5', title: EMOJI_AT(80), subtitle: '\u3000' } }],
  ['adv/worksheet pages Infinity', { action: 'worksheet_plan', prompt: 'x', options: { pages: 'Infinity', language: EMOJI_AT(40) } }],
  ['adv/worksheet pages -0.4', { action: 'worksheet_plan', prompt: 'x', options: { pages: -0.4 } }],
  ['adv/unknown proto action', { action: 'hasOwnProperty_', prompt: 'x' }],
  ['adv/action object', { action: { a: 1 }, prompt: 'x' }],
  ['adv/action array', { action: ['enhance'], prompt: 'x' }],
]

const SLIDE_JSON = (fields) => JSON.stringify({ title: 'T', ...fields })
const adversarialParserCases = [
  ['adv/enhance trailing comma', B('enhance'), '{"kind": "photo", "prompt": "A fox",}'],
  ['adv/enhance nested fences', B('enhance'), '```json\n```json\n{"prompt": "Nested fence prompt"}\n```\n```'],
  ['adv/enhance crlf fence', B('enhance'), '```json\r\n{"prompt": "CRLF prompt"}\r\n```'],
  ['adv/enhance u2028 fence', B('enhance'), 'x\u2028```json\n{"prompt": "after line separator"}\n```\u2029y'],
  ['adv/enhance lone surrogate escape', B('enhance'), '{"kind": "photo", "prompt": "Fox \\ud83d and \\ude00 and \\ud83d\\ude00", "changes": ["\\udc00"]}'],
  ['adv/enhance escaped backslash u', B('enhance'), '{"prompt": "Path C:\\\\ud83d stays text"}'],
  ['adv/enhance proto key', B('enhance'), '{"__proto__": {"prompt": "proto"}, "prompt": "real prompt", "kind": "LOGO"}'],
  ['adv/enhance duplicate keys', B('enhance'), '{"prompt": "first", "kind": "photo", "prompt": "second"}'],
  ['adv/enhance kind array', B('enhance'), '{"prompt": "x y z", "kind": ["Photo"]}'],
  ['adv/enhance director unicode lines', B('enhance', { level: 'director' }), '{"prompt": "Goal:\\u00a0a\\t\\tfox\\u2028Subject: b\\r\\n\\r\\n\\u3000Style: c\\r"}'],
  ['adv/enhance prompt emoji only', B('enhance'), '{"prompt": "😀"}'],
  ['adv/enhance braces in text', B('enhance'), 'Use {curly} braces } here'],
  ['adv/translate curly apostrophe', B('translate'), 'Here’s the prompt: x'],
  ['adv/translate upper label', B('translate'), 'HERE IS THE PROMPT FOR YOU: A dog'],
  ['adv/translate label newline', B('translate'), 'Prompt:\n\n"A dog"'],
  ['adv/translate fullwidth colon', B('translate'), 'Prompt：A dog'],
  ['adv/translate guillemets', B('translate'), '«A dog»'],
  ['adv/translate two quotes', B('translate'), "''"],
  ['adv/translate mixed quotes', B('translate'), '"A dog“'],
  ['adv/translate nel trim', B('translate'), '\u0085"A dog"\u0085'],
  ['adv/translate here is newline', B('translate'), 'Here is\n: x'],
  ['adv/translate long', B('translate'), 'Prompt: ' + '漢字😀 '.repeat(5000)],
  ['adv/variations unicode bullets', B('variations'), '• A harbor at dawn with misty boats\u2028still one line\n\n\n  12) A harbor at noon with bright sails\n- 😀😀😀😀😀😀😀😀 short?'],
  ['adv/variations objects nested', B('variations'), '[{"prompt": {"a": 1}}, {"prompt": ["x", "y"]}, {"prompt": null}, {"prompt": true}, [1, 2]]'],
  ['adv/variations trailing comma', B('variations'), '["A harbor at dawn with boats", "A harbor at noon with sails",]'],
  ['adv/variations ten', B('variations'), JSON.stringify(Array.from({ length: 10 }, (_, i) => `Variation number ${i} with enough words`))],
  ['adv/surprise title emoji cut', B('surprise'), JSON.stringify({ title: EMOJI_AT(60), hook: EMOJI_AT(200), prompt: 'A whale\u2028in the sky' })],
  ['adv/ideas palette unicode', B('ideas'), JSON.stringify([{ prompt: 'A long enough prompt here', palette: ['#ＡＢＣ', '\u00a0#abc\u00a0', '#ABCDEF\n', '#abcdeg', '#ﬀﬀﬀ'], angle: EMOJI_AT(30) }])],
  ['adv/tag emoji at 48', B('tag'), JSON.stringify({ title: EMOJI_AT(48), tags: [EMOJI_AT(24), 'ΣΑΣ', 'İstanbul', 'STRASSE', 'ﬁre'] })],
  ['adv/tag title only quotes', B('tag'), '{"title": "\\"\\".\'"}'],
  ['adv/fix prompt label fence', B('fix'), '{"prompt": "```\\nPrompt: \\"Fixed\\"\\n```", "explanation": 5}'],
  ['adv/storyboard frames object', B('storyboard', undefined, { frames: '3' }), JSON.stringify({ frames: { a: { prompt: 'long enough prompt' } } })],
  ['adv/storyboard frames huge', B('storyboard', undefined, { frames: 1e9 }), JSON.stringify({ title: EMOJI_AT(80), style: EMOJI_AT(600), characters: EMOJI_AT(800), frames: Array.from({ length: 12 }, (_, i) => ({ title: EMOJI_AT(60), prompt: `Frame ${i} prompt text here` })) })],
  ['adv/style_mix tags unicode', B('style_mix'), JSON.stringify({ name: EMOJI_AT(40), style: EMOJI_AT(2000), tags: ['Ä', 'ä', 'A\u0308', 'x'.repeat(30)] })],
  ['adv/style_suggest styles null', B('style_suggest'), '{"styles": null}'],
  ['adv/style_suggest array then object', B('style_suggest'), 'x ] {"styles": [{"name": "Riso", "style": "two-color risograph print"}]}'],
  ['adv/look style label', B('look'), '{"style": "Here is the style: grainy", "name": ""}'],
  ['adv/remix axis case', B('remix'), JSON.stringify([{ axis: 'LİGHTİNG', change: 'x', prompt: 'A fox at golden hour' }])],
  ['adv/deck lift astral parens', B('deck_rewrite'), SLIDE_JSON({ content: 'Try f(😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀) = 3 and g(😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀) = 4 and h(' + 'a'.repeat(30) + ') = 5 and k(' + 'a'.repeat(31) + ') = 6' })],
  ['adv/deck lift nbsp', B('deck_rewrite'), SLIDE_JSON({ content: 'a\u00a0/ 2 and 1/2\u00a0+\u00a03 = ? and 3 /4 and 3/ 4 and 1 / 2 and x\u2028= 5' })],
  ['adv/deck lift many', B('deck_rewrite'), SLIDE_JSON({ content: Array.from({ length: 12 }, (_, i) => `${i} + ${i} = ${2 * i}`).join(' / '), math: ['0+0=0', '$1 + 1 = 2$'] })],
  ['adv/deck lift huge', B('deck_rewrite'), SLIDE_JSON({ content: 'Example: 1/2 + 1/4 = 3/4 and words; '.repeat(3000) })],
  ['adv/deck lift long run', B('deck_rewrite'), SLIDE_JSON({ content: Array.from({ length: 400 }, (_, i) => `${i}`).join(' + ') + ' = ?' })],
  ['adv/deck lift parens chain', B('deck_rewrite'), SLIDE_JSON({ content: '2' + ' (ab)'.repeat(200) + ' = 4 and (((((x))))) = 1 and -(-3)^2 = -9 and 2^(-1) = 1/2' })],
  ['adv/deck lift unicode ops', B('deck_rewrite'), SLIDE_JSON({ content: '½ + ¼ = ¾; x² + 1 = 5; 3 − 2 = 1; 1,5 + 2,5 = 4; 1.2.3 = 4; 9:30 = time; 1/2/3/4/5/6/7 = ?' })],
  ['adv/deck math list odd', B('deck_rewrite'), SLIDE_JSON({ math: ['$$$', '$ x $', 'a\u2028b', EMOJI_AT(300), { expression: 5 }, { expression: '$y$' }, 'z = 1', 'w = 2'] })],
  ['adv/deck layout unicode', B('deck_rewrite'), SLIDE_JSON({ layout_type: 'CHART', kind: EMOJI_AT(30), title: EMOJI_AT(120), layout_tag: EMOJI_AT(40), summary: { 'a_b_c': { d_e: ['x', 0, -0, 1e21, false, null] } } })],
  ['adv/deck_outline count float', B('deck_outline', { count: 1.5 }), JSON.stringify({ slides: [{ title: 'A' }, { title: 'B' }, { title: 'C' }], style: { palette: [' #AbCdEf ', '#abc'], background_hex: 7 } })],
  ['adv/deck_continue add odd', B('deck_continue', { add: '2.5' }), '[{"title": "A"}, {"title": "B"}, {"title": "C"}, {"title": "D"}]'],
  ['adv/deck_continue slide array', B('deck_continue'), '{"slide": ["x"], "title": "Bare"}'],
  ['adv/deck_critique odd refs', B('deck_critique', { deck: { slides: [{ ref: 'S01' }, { ref: 2 }, { ref: null }] } }), JSON.stringify({ summary: EMOJI_AT(800), score: ' 0x9 ', fixes: [{ type: 'remove', slide: 'S01', title: 'Zero one' }, { type: 'remove', slide: 'slide ٣', title: 'Arabic digit' }, { type: 'remove', slide: '', title: 'Empty ref' }, { type: 'move', slide: 2, title: 'Start', after: 'START' }, { type: 'move', slide: 'S2', title: 'Num after', after: 1 }, { type: ['rewrite'], slide: 'S2', title: 'Arr type', instruction: 'x' }, { type: 'rewrite', slide: 'S2', title: 'Empty instr', instruction: '\u3000' }] })],
  ['adv/deck_critique score array', B('deck_critique'), '{"summary": "s", "score": [7]}'],
  ['adv/deck_critique score true', B('deck_critique'), '{"summary": "s", "score": true}'],
  ['adv/deck_critique score half', B('deck_critique'), '{"summary": "s", "score": 0.5}'],
  ['adv/deck_critique score 10.49', B('deck_critique'), '{"summary": "s", "score": "10.49"}'],
  ['adv/deck_critique huge ref', B('deck_critique'), '{"fixes": [{"type": "remove", "slide": "S123456789012345678901234567890", "title": "Huge"}]}'],
  ['adv/deck_translate content nested', B('deck_translate'), JSON.stringify({ title: EMOJI_AT(80), slides: [{ slide: 'S1', content: [['a', ['b']], '', '   ', 'c\n\n\n\nd   e\t\tf'] }] })],
  ['adv/deck_notes q emoji', B('deck_notes'), JSON.stringify({ qa: [{ q: EMOJI_AT(400), a: { k_1: 'v' } }, { question: 5, answer: 'a' }] })],
  ['adv/deck_worksheet answers', B('deck_worksheet'), JSON.stringify({ items: [
    { type: 'quiz', q: 'q1', choices: ['A)  x', 'B)y', 'C.\u00a0z', 'D:\tw'], answer: '  b ) ' },
    { type: 'quiz', q: 'q2', choices: ['1', '2', '3', '4'], answer: 'Ⓑ' },
    { type: 'quiz', q: 'q3', choices: ['😀', '2', '3', '4'], answer: '😀' },
    { type: 'quiz', q: 'q4', choices: ['1', '2', '3', '4', '5'], answer: '5' },
    { type: 'quiz', q: 'q5', choices: ['1', '2', '3', '4', '5'], answer: '4' },
    { type: 'quiz', q: 'q6', choices: ['a', 'b', 'c', 'd'], answer: 'cat' },
    { type: 'quiz', q: 'q7', choices: ['a', 'b', 'c', 'd'], answer: '(c' },
    { type: 'quiz', q: 'q8', choices: ['a', 'b', 'c', 'd'], answer: 'c)x' },
    { type: 'quiz', q: 'q9', choices: [null, 0, false, 'd', 'e'], answer: 'D' },
    { type: 'practice', q: EMOJI_AT(1200), answer: { a: 1 }, level: ' easy', solution: EMOJI_AT(4000) },
    { type: 'Practice', q: 'q11', answer: 0 },
    { type: 'practice', q: 'q12', answer: '' },
  ] })],
  ['adv/slide_steps unicode', B('slide_steps'), JSON.stringify({ steps: [EMOJI_AT(300), { text: 0 }, { step: '\u3000' }, ['a', 'b'], 'ok'] })],
  ['adv/campaign_plan unicode', B('campaign_plan', { formats: ['post', 'banner'] }), JSON.stringify({ name: EMOJI_AT(60), tagline: EMOJI_AT(120), style: { palette: 'x', motifs: null, shapes: 'Shapes', description: EMOJI_AT(1500) }, keyVisual: EMOJI_AT(1200), assets: [{ format: ' POST ', headline: EMOJI_AT(140), caption: EMOJI_AT(600) }, { format: 'Bänner', headline: 'B', caption: 0 }] })],
  ['adv/campaign_asset caption types', B('campaign_asset'), '{"headline": "H", "caption": false, "visual": 5}'],
  ['adv/campaign_asset asset string', B('campaign_asset'), '{"asset": "x", "headline": "Outer"}'],
  ['adv/campaign_copy options object', B('campaign_copy'), '{"options": {"headline": "x"}}'],
  ['adv/worksheet numbering', B('worksheet_plan'), JSON.stringify({ pages: [{ sections: [{ columns: '0x3', items: ['1.  3 + 4 = □', '(12) x', '123. y', 'a)z', 'B. w', 'ß. v', '(a. u', { q: 'q', answer: { a: 1 } }, { question: EMOJI_AT(120) }, 7] }] }] })],
  ['adv/worksheet pages object', B('worksheet_plan', { pages: '3' }), JSON.stringify({ pages: { a: 1 } })],
  ['adv/json deep nesting ok', B('tag'), '{"title": "Deep", "x": ' + '['.repeat(100) + ']'.repeat(100) + '}'],
  ['adv/json trailing brace text', B('tag'), 'x {"title": "A"} y }'],
  ['adv/json bom inside', B('tag'), '\ufeff{"title": "Bom"}\ufeff'],
  ['adv/json control char', B('tag'), '{"title": "Tab\there"}'],
  ['adv/json big numbers', B('deck_critique'), '{"summary": "s", "score": 7.0000000000000000001, "fixes": [{"type": "remove", "slide": 12345678901234567890, "title": "Big"}]}'],
]

const adversarialFunctionCases = [
  ...['```json\n```', '\u2028```x', 'Here’s: x', 'HERE IS THE PROMPT: X', 'prompt:\n\nX', '"a"\n', '«x»', "''", '""', '"“', 'Prompt：x', '```\n```\n```', '``````', '````', 'x```', '```x\n', '\ufeff```js\ny\n```\ufeff', '  here is  :  z', 'Translation:: double', '"😀"', '“a\n\nb”']
    .map((t) => fn('cleanPrompt', assist.cleanPrompt, [t])),
  ...[
    ['{"a": "x\\ud83d y", "b": "\\ud83d\\ude00", "c": "\\udc00\\ud800"}', '{'],
    ['{"a": "\\\\ud83d"}', '{'],
    ['[1, 2,]', '['],
    ['```json\n```json\n[1]\n```\n```', '['],
    ['{"a": 1}\u2028```', '{'],
    ['{"__proto__": 1, "b": 2}', '{'],
  ].map((args) => fn('parseJsonAnswer', assist.parseJsonAnswer, args)),
  ...['१०२४x७६८', '1024x768\n', '1024\u00a0x\u00a0768', '1024 x 768 px', '+1024x768', '1e3x5', '00x5', '3x0', '٣x٤', '\u3000 16 : 9 \ufeff', '16:9:4', '9007199254740993x3', '1x' + '9'.repeat(400)]
    .map((s) => fn('describeSize', assist.describeSize, [s])),
  ...[
    ['f(😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀) = 3', []],
    ['g(😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀) = 4', []],
    ['h(' + 'a'.repeat(30) + ') = 5', []],
    ['k(' + 'a'.repeat(31) + ') = 6', []],
    ['😀1/2 + 1/4 = 3/4😀', []],
    ['1\u00a0/ 2 = 0.5 and 3\u2028/\u20284 = ?', []],
    ['x = 1 and x=1 and x = 1', ['x=1']],
    ['1+1=2, 2+2=4, 3+3=6, 4+4=8, 5+5=10, 6+6=12, 7+7=14', []],
    ['(-3)^2 = 9 and 2^(-1) = 1/2 and -(x+1) = 0', []],
    ['½ + ¼ = ¾ and x² + 1 = 5', []],
    ['A1/2 and 1/2B and _1/2_', []],
    ['1/2/3/4/5/6/7/8 = ?', []],
    ['2' + ' (ab)'.repeat(50) + ' = 4', []],
  ].map((args) => fn('liftMath', deck.liftMath, args)),
  ...[[['$$$', '$ x $', 'a\u2028b', EMOJI_AT(300), { expression: 5 }]], ['\u3000'], ['$\u00a0$'], [[null, true, ['x']]]].map((args) => fn('mathList', deck.mathList, args)),
  ...[
    [{ references: 'Infinity', referenceRoles: [['subject'], 5, 'style'] }, {}],
    [{ references: '0x2', referenceRoles: ['edit', 'edit'] }, { refs: 0 }],
    [{ references: [3], lockedStyle: EMOJI_AT(600), model: EMOJI_AT(80) }, {}],
    [{ references: -0.5, size: 7 }, {}],
    ['a string', {}],
    [[1, 2], {}],
  ].map((args) => fn('contextBlock', assist.contextBlock, args)),
]

promptCases.push(...adversarialPromptCases)
parserCases.push(...adversarialParserCases)
functionCases.push(...adversarialFunctionCases)

// ---------------------------------------------------------------------------
// Fuzz (seeded, so the fixtures are stable): random text built from pieces
// that stress JS string semantics, random option objects, random answers.
// ---------------------------------------------------------------------------

function prng(seed) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed)
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
  }
}
// FUZZ_SEED / FUZZ_SCALE make bigger or different runs for local stress tests;
// the committed fixtures use the defaults.
const FUZZ_SCALE = Math.max(1, Number(process.env.FUZZ_SCALE) || 1)
const rand = prng(Number(process.env.FUZZ_SEED) || 20261126)
const int = (n) => Math.floor(rand() * n)
const pick = (list) => list[int(list.length)]
const chance = (p) => rand() < p

const WORDS = ['a', 'x', 'fox', 'Prompt', 'prompt:', 'Here is', "here's the prompt", 'Translation', 'S3', 's 12', 'slide 4', 'A)', 'b.', '1.', '(2)', 'D:', 'quiz', 'Easy', 'start', 'post', 'POST', 'auto', 'cover', 'TEXT-IMAGE', 'Headline:', 'Bullets:']
const MATH = ['0', '1', '2', '3', '7', '12', '3.5', '2,5', '1.2.3', '-', '+', '*', '×', '÷', '=', '<=', '>=', '≤', '≥', '<', '>', '^', '/', ' / ', '(', ')', '?', '[Eq 1]', 'x', 'y', 'x^2', '3x', '5y', 'sqrt(16)', 'f(x)', '= ?', ' ', ' ', ' ']
const SPACE = [' ', ' ', '  ', '\t', '\n', '\r\n', '\n\n\n', '\u00a0', '\u2028', '\u2029', '\ufeff', '\u0085', '\u3000', '\u200b', '\u000b', '\u000c', '\u180e']
const UNI = ['😀', '👍🏽', '🇫🇷', 'e\u0301', 'ß', 'İ', 'Σ', 'ς', 'ﬁ', 'ǅ', 'قمر', '漢字', 'Ⓑ', '٣', '١٢', '½', '²', '𝟙', '\ud800\udc00', '\u{10FFFF}', '\u{F0000}']
const PUNCT = ['```', '```json\n', '\n```', '```\n', '"', '“', '”', "'", '«', '»', ':', '：', '{', '}', '[', ']', ',', '\\', '.', '..', '_', '#', '#ABC', '#a1b2c3', '#ABCDEF', '$', '$$', '•', '-', '*']
const POOLS = [WORDS, MATH, MATH, SPACE, UNI, PUNCT]
const text = (n = int(16)) => Array.from({ length: n }, () => pick(pick(POOLS))).join('')
const longText = () => (chance(0.5) ? text(int(300)) : (text(3) + ' ').repeat(int(200)))
const mathText = () => Array.from({ length: int(14) }, () => (chance(0.75) ? pick(MATH) : pick(pick(POOLS)))).join('')
const str = () => (chance(0.06) ? longText() : chance(0.3) ? mathText() : text())
const num = () => pick([0, 1, -1, 2, 2.5, -2.5, 3, 4.6, 7, 9.5, 10, 12, 20, 21, 99, 1e21, 0.1, 3e-7, -0.4, 0.5, 1e9, 4294967295])
const numLike = () => (chance(0.5) ? num() : pick(['3', ' 4 ', '0x5', '1e1', '2.5', 'Infinity', '-Infinity', '', ' ', 'abc', '12px', '.5', '5.', '+3', '0b11', '0o7', '\u00a07\u3000']))

function value(depth = 0) {
  const r = rand()
  if (depth > 2 || r < 0.45) return str()
  if (r < 0.58) return numLike()
  if (r < 0.64) return pick([true, false, null])
  if (r < 0.82) return Array.from({ length: int(5) }, () => value(depth + 1))
  return Object.fromEntries(Array.from({ length: int(4) }, () => [pick([...WORDS, 'key_name', '2', '10', '01', '__proto__', 'a b', text(2)]), value(depth + 1)]))
}
const maybe = (make, p = 0.75) => (chance(p) ? make() : value())
const list = (make, n = 6) => Array.from({ length: int(n) }, make)
const sometimes = (obj) => Object.fromEntries(Object.entries(obj).filter(() => chance(0.85)))

const slide = (withRef = false) => sometimes({
  ...(withRef ? { ref: maybe(() => `S${int(12)}`) } : {}),
  kind: maybe(str),
  title: maybe(str),
  layout_type: maybe(() => pick([...deck.LAYOUT_TYPES, 'TEXT-IMAGE', 'Chart', 'nope'])),
  layout_tag: maybe(str),
  summary: value(),
  layout: value(),
  content: maybe(mathText),
  text: chance(0.1) ? value() : undefined,
  copy: chance(0.1) ? value() : undefined,
  visual: value(),
  math: maybe(() => (chance(0.7) ? list(mathText, 8) : mathText())),
  style: chance(0.3) ? value() : undefined,
  background_hex: maybe(() => pick(['#ABCDEF', ' #abcdef ', '#abc', '#12345g', 'navy'])),
  palette: maybe(() => list(() => pick(['#ABCDEF', ' #abcdef ', '#abc', '#000000', '#FFFFFF', 'red', 5]), 8)),
})

const ANSWERS = {
  enhance: () => sometimes({ kind: maybe(() => pick(['photo', 'TEXT', 'logo', 'edit', 'Illustration', 'scene', 'other'])), prompt: maybe(str, 0.9), changes: maybe(() => list(str, 9)) }),
  translate: null,
  variations: () => (chance(0.5) ? list(() => (chance(0.7) ? str() : { prompt: value() }), 8) : null),
  surprise: () => sometimes({ title: maybe(str), hook: maybe(str), prompt: maybe(str, 0.9) }),
  ideas: () => list(() => sometimes({ angle: maybe(str), title: maybe(str), subject: maybe(str), style: maybe(str), lighting: maybe(str), camera: maybe(str), palette: maybe(() => list(() => pick(['#ABC', ' #abcdef ', '#ff0000', 'blue', '#FFF', '#12']), 8)), prompt: maybe(str, 0.9) })),
  tag: () => sometimes({ title: maybe(str), tags: maybe(() => list(str, 9)) }),
  fix: () => sometimes({ explanation: maybe(str), prompt: maybe(str, 0.9) }),
  storyboard: () => sometimes({ title: maybe(str), style: maybe(str), characters: maybe(str), frames: maybe(() => list(() => sometimes({ title: maybe(str), prompt: maybe(str, 0.9) }), 12)) }),
  look: () => sometimes({ name: maybe(str), style: maybe(str, 0.9) }),
  style_mix: () => sometimes({ name: maybe(str), style: maybe(str, 0.9), tags: maybe(() => list(str, 9)) }),
  style_suggest: () => {
    const styles = list(() => sometimes({ name: maybe(str), style: maybe(str, 0.9), why: maybe(str), tags: maybe(() => list(str, 7)) }), 8)
    return chance(0.6) ? styles : { styles }
  },
  remix: () => list(() => sometimes({ axis: maybe(() => pick(['Lighting', 'ANGLE', 'time', 'palette', 'other'])), change: maybe(str), prompt: maybe(str, 0.9) })),
  deck_outline: () => sometimes({ title: maybe(str), style: maybe(() => sometimes({ name: maybe(str), background: maybe(str), background_hex: maybe(() => pick(['#ABCDEF', ' #abcdef ', 'x'])), palette: maybe(() => list(() => pick(['#ABCDEF', '#abc', '#000000', 5]), 8)), typography: maybe(str), shapes: maybe(str), description: maybe(str) })), slides: maybe(() => list(() => slide(), 24), 0.9) }),
  deck_rewrite: () => slide(),
  slide_insert: () => slide(),
  deck_continue: () => pick([() => ({ slides: list(() => slide(), 6) }), () => list(() => slide(), 6), () => ({ slide: slide() }), () => slide()])(),
  deck_critique: () => sometimes({ summary: maybe(str), score: maybe(numLike), fixes: maybe(() => list(() => sometimes({ type: maybe(() => pick(['rewrite', 'REMOVE', 'move', 'Move', 'other'])), slide: maybe(() => pick(['S1', 's2', 'slide 3', 3, 'S12', ''])), ref: chance(0.2) ? pick(['S1', 2]) : undefined, title: maybe(str), reason: maybe(str), instruction: maybe(str), after: maybe(() => pick(['S1', 'START', 'start', 'S2', 3, 'S9'])) }), 12)) }),
  deck_retarget: () => (chance(0.8) ? sometimes({ title: maybe(str), slides: list(() => slide(), 8) }) : list(() => slide(), 4)),
  deck_translate: () => sometimes({ title: maybe(str), slides: maybe(() => list(() => sometimes({ slide: maybe(() => pick(['S1', 's2', 3, 'x'])), ref: chance(0.2) ? 'S4' : undefined, title: maybe(str), content: value() }), 6)) }),
  deck_notes: () => sometimes({ slides: maybe(() => list(() => sometimes({ slide: maybe(() => pick(['S1', 2, 'x'])), notes: value() }), 6)), qa: maybe(() => list(() => sometimes({ q: maybe(str), a: value(), question: chance(0.3) ? str() : undefined, answer: chance(0.3) ? value() : undefined }), 10)) }),
  deck_worksheet: () => sometimes({ title: maybe(str), instructions: maybe(str), items: maybe(() => list(() => sometimes({ type: maybe(() => pick(['quiz', 'QUIZ', 'practice', 'x'])), level: maybe(() => pick(['easy', 'Medium', 'HARD', 'x'])), slide: maybe(() => pick(['S1', 2])), q: maybe(str), question: chance(0.2) ? str() : undefined, choices: maybe(() => list(() => (chance(0.6) ? `${pick(['A', 'B', 'C', 'D', 'E', 'a'])}${pick([')', '.', ':', ''])}${pick([' ', '', '\u00a0'])}${str()}` : value()), 6)), answer: maybe(() => pick([() => pick(['A', 'b', '(C)', 'd) x', 'E', ' B ']), str, numLike])()), solution: value() }), 10)) }),
  slide_steps: () => (chance(0.3) ? list(value, 10) : { steps: maybe(() => list(() => (chance(0.7) ? str() : { text: value(), step: value() }), 10)) }),
  deck_enhance: null,
  campaign_plan: () => sometimes({ name: maybe(str), tagline: maybe(str), style: maybe(() => sometimes({ name: maybe(str), background: maybe(str), background_hex: maybe(() => pick(['#ABCDEF', 'x'])), palette: maybe(() => list(() => pick(['#ABCDEF', '#abc', 5]), 7)), typography: maybe(str), motifs: maybe(str), shapes: maybe(str), description: maybe(str) })), key_visual: maybe(str), keyVisual: chance(0.3) ? str() : undefined, assets: maybe(() => list(() => sometimes({ format: maybe(() => pick(campaign.FORMAT_IDS.concat(['POST', ' story ', 'tiktok', '']))), headline: maybe(str), subline: maybe(str), cta: maybe(str), layout: maybe(str), visual: maybe(str), caption: value() }), 9)) }),
  campaign_asset: () => {
    const asset = sometimes({ format: maybe(str), headline: maybe(str), subline: maybe(str), cta: maybe(str), layout: maybe(str), visual: maybe(str), caption: value() })
    return chance(0.5) ? { asset } : asset
  },
  campaign_copy: () => {
    const options = list(() => sometimes({ angle: maybe(str), headline: maybe(str), subline: maybe(str), cta: maybe(str) }))
    return chance(0.6) ? { options } : options
  },
  worksheet_plan: () => sometimes({ title: maybe(str), subtitle: maybe(str), slogan: maybe(str), cover_art: maybe(str), coverArt: chance(0.2) ? str() : undefined, pages: maybe(() => list(() => sometimes({ heading: maybe(str), sections: maybe(() => list(() => sometimes({ title: maybe(str), columns: maybe(numLike), items: maybe(() => list(() => (chance(0.3) ? `${pick(['1. ', '(12) ', 'a) ', 'B. ', '123. ', ''])}${str()}` : sometimes({ q: maybe(str), question: chance(0.2) ? str() : undefined, answer: value() })), 20)) }), 6)) }), 8)) }),
}

/** A model answer around `data`: plain, fenced, chatty, truncated or broken. */
function wrap(data) {
  if (data === null) return str()
  const json = JSON.stringify(data, null, chance(0.3) ? 2 : undefined)
  const cut = (s) => Array.from(s).slice(0, int(Array.from(s).length + 1)).join('') // whole code points only
  return pick([
    () => json,
    () => json,
    () => json,
    () => json,
    () => '```json\n' + json + '\n```',
    () => '```json\n' + json + '\n```',
    () => pick(['Sure!\n', 'Here is the result: ', '```\n', '']) + json + pick(['\nHope it helps!', '\n```', ' }', ' ]', '']),
    () => cut(json),
    () => json.replace(/\}$|\]$/, (c) => `,${c}`),
    () => text() + json + text(),
    () => '```json\n```json\n' + json + '\n```\n```',
  ])()
}

function fuzzOptions() {
  return sometimes({
    level: maybe(() => pick(['polish', 'enrich', 'director', 'ultra'])),
    size: maybe(() => pick(['1536x1024', '1024 X 1536', '16:9', 'auto', `${int(3000)}x${int(3000)}`, `${num()}:${num()}`, text(3)])),
    references: maybe(numLike),
    referenceRoles: maybe(() => list(() => pick(['subject', 'product', 'style', 'layout', 'edit', 'x', null]), 20)),
    lockedStyle: maybe(str),
    model: maybe(str),
    ingredients: maybe(() => Object.fromEntries(list(() => [pick([...WORDS, text(3)]), value()], 12))),
    taste: maybe(() => list(str, 15)),
    like: maybe(() => sometimes({ title: maybe(str), prompt: maybe(str) })),
    avoid: maybe(() => list(str, 20)),
    styles: maybe(() => list(() => sometimes({ weight: maybe(numLike), name: maybe(str), text: maybe(str) }), 5)),
    count: maybe(numLike),
    aspect: maybe(() => pick(['16:9', '4:3', '1:1', '9:16', '3:2'])),
    theme: maybe(() => pick([...deck.THEME_IDS, 'nope', 'constructor'])),
    consistent: maybe(() => pick([true, false, 0, 'false'])),
    locks: maybe(() => sometimes({ background: maybe(() => pick([true, false])), palette: maybe(() => pick([true, false])), typography: maybe(() => pick([true, false])), shapes: maybe(() => pick([true, false])) })),
    style: maybe(str),
    storyline: maybe(() => pick([...deck.STORYLINE_IDS, 'nope', ''])),
    density: maybe(() => pick(['minimal', 'balanced', 'detailed', 'x'])),
    audience: maybe(str),
    tone: maybe(() => pick(['auto', 'bold', 'premium', 'playful', 'minimal', 'urgent', 'x', str()])),
    language: maybe(str),
    deck: maybe(() => sometimes({ title: maybe(str), style: maybe(str), closing: value(), titles: maybe(() => list(value, 8)), slides: maybe(() => list(() => slide(true), 6)) })),
    slide: maybe(() => slide(true)),
    after: maybe(numLike),
    description: value(),
    add: maybe(numLike),
    target: maybe(numLike),
    worksheet: maybe(() => sometimes({ practice: maybe(numLike), quiz: maybe(numLike) })),
    formats: maybe(() => list(() => pick([...campaign.FORMAT_IDS, 'POST', 'x', 5]), 8)),
    brand: maybe(str),
    cta: maybe(str),
    campaign: maybe(() => sometimes({ name: maybe(str), tagline: value(), style: value(), key_visual: value(), assets: maybe(() => list(() => sometimes({ format: maybe(str), headline: maybe(str), subline: value(), cta: value() }), 5)) })),
    asset: maybe(() => sometimes({ headline: value(), subline: value(), cta: value(), layout: value() })),
    format: maybe(() => pick([...campaign.FORMAT_IDS, 'x'])),
    pages: maybe(numLike),
    title: maybe(str),
    subtitle: maybe(str),
  })
}

const fuzzBody = (action) => ({
  action,
  ...sometimes({
    prompt: chance(0.85) ? pick([str, str, str, longText])() || 'x' : pick([() => '', () => pick(SPACE) + pick(SPACE), () => value()])(),
    error: maybe(str, 0.3),
    complaint: maybe(str, 0.3),
    frames: maybe(numLike, 0.3),
    options: maybe(fuzzOptions, 0.85),
  }),
})

const actionNames = [assist.ASSIST_ACTIONS, deck.DECK_ACTIONS, campaign.CAMPAIGN_ACTIONS, worksheet.WORKSHEET_ACTIONS].flatMap((table) => Object.keys(table))
const fuzzPromptCases = []
const fuzzParserCases = []
for (const action of actionNames) {
  for (let i = 0; i < 4 * FUZZ_SCALE; i += 1) fuzzPromptCases.push([`fuzz/${action}/${i}`, fuzzBody(action)])
  for (let i = 0; i < 16 * FUZZ_SCALE; i += 1) {
    const make = ANSWERS[action]
    fuzzParserCases.push([`fuzz/${action}/${i}`, fuzzBody(action), wrap(make ? make() : null), pick(['stop', 'stop', 'stop', 'max-tokens'])])
  }
}
const fuzzFunctionCases = [
  ...Array.from({ length: 200 * FUZZ_SCALE }, () => fn('cleanPrompt', assist.cleanPrompt, [chance(0.3) ? `${pick(PUNCT)}${pick(WORDS)}${pick(SPACE)}${str()}${pick(PUNCT)}` : str()])),
  ...Array.from({ length: 300 * FUZZ_SCALE }, () => fn('liftMath', deck.liftMath, [chance(0.8) ? mathText() + text(4) + mathText() : str(), chance(0.7) ? [] : list(mathText, 7)])),
  ...Array.from({ length: 80 * FUZZ_SCALE }, () => fn('parseJsonAnswer', assist.parseJsonAnswer, [wrap(value()), pick(['{', '['])])),
  ...Array.from({ length: 80 * FUZZ_SCALE }, () => fn('parseVariations', assist.parseVariations, [chance(0.5) ? wrap(ANSWERS.variations() ?? list(str, 6)) : list(() => `${pick(['1. ', '2) ', '- ', '* ', '• ', '', '  3.'])}${str()}`, 8).join(pick(['\n', '\n\n', '\r\n', '\u2028']))])),
  ...Array.from({ length: 80 * FUZZ_SCALE }, () => fn('describeSize', assist.describeSize, [pick([() => `${pick(SPACE)}${numLike()}${pick(SPACE)}${pick(['x', 'X', ':', '×', '*', 'x '])}${pick(SPACE)}${numLike()}${pick(SPACE)}`, () => `${int(5000)}x${int(5000)}`, text])()])),
  ...Array.from({ length: 60 * FUZZ_SCALE }, () => fn('mathList', deck.mathList, [chance(0.7) ? list(() => (chance(0.8) ? mathText() : value()), 9) : value()])),
  ...Array.from({ length: 60 * FUZZ_SCALE }, () => fn('contextBlock', assist.contextBlock, [fuzzOptions(), pick([{}, { refs: false }, { refs: 1 }])])),
]

// ---------------------------------------------------------------------------

const prompts = []
for (const [name, body] of promptCases) prompts.push(await runCase(name, body, GOOD[body.action] ?? 'ok'))
const parsers = []
for (const [name, body, answer, finish] of parserCases) parsers.push(await runCase(name, body, answer, finish))

// Every action must appear in both files.
const actions = [assist.ASSIST_ACTIONS, deck.DECK_ACTIONS, campaign.CAMPAIGN_ACTIONS, worksheet.WORKSHEET_ACTIONS].flatMap((table) => Object.keys(table))
for (const action of actions) {
  if (!prompts.some((c) => c.body.action === action && c.request)) throw new Error(`no prompt case for ${action}`)
  if (!parsers.some((c) => c.body.action === action)) throw new Error(`no parser case for ${action}`)
}

const out = join(root, 'crates/studio-assist/tests/fixtures')
await mkdir(out, { recursive: true })
const write = (file, data) => writeFile(join(out, file), `${JSON.stringify(data, null, 1)}\n`)
await write('actions.json', actions)
await write('prompts.json', prompts)
await write('parsers.json', parsers)
await write('functions.json', functionCases)

// Fuzz fixtures (separate files so the hand-written ones stay readable).
const fuzzPrompts = []
for (const [name, body] of fuzzPromptCases) fuzzPrompts.push(await runCase(name, body, wrap(ANSWERS[body.action]?.() ?? null)))
const fuzzParsers = []
for (const [name, body, answer, finish] of fuzzParserCases) {
  // fuzz-prompts.json checks system prompts; leaving them out here keeps this file small.
  const record = await runCase(name, body, answer, finish)
  if (record.request) delete record.request.system
  fuzzParsers.push(record)
}
// Compact: these files are for the tests, not for reading.
const writeCompact = (file, data) => writeFile(join(out, file), `${JSON.stringify(data)}\n`)
await writeCompact('fuzz-prompts.json', fuzzPrompts)
await writeCompact('fuzz-parsers.json', fuzzParsers)
await writeCompact('fuzz-functions.json', fuzzFunctionCases)
console.log(`${actions.length} actions, ${prompts.length} prompt cases, ${parsers.length} parser cases, ${functionCases.length} function cases -> ${out}`)
console.log(`fuzz: ${fuzzPrompts.length} prompt cases, ${fuzzParsers.length} parser cases, ${fuzzFunctionCases.length} function cases`)

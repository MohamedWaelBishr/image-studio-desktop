#!/usr/bin/env node
// Golden fixtures for crates/studio-codex/src/vision.rs.
//
// Runs the plugin's own lib/vision.js on a spread of inputs and writes what it
// returns to crates/studio-codex/tests/fixtures/vision.json. The Rust tests in
// tests/vision_golden.rs must produce the same prompts, schemas (key order
// included) and parsed answers.
//
//   node scripts/golden/vision.mjs [path/to/plugin]

import { mkdir, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const plugin = resolve(process.argv[2] ?? resolve(root, '../dsh-plugins/dsh-gpt-image-playground'))
const { VISION_BATCH, visionRequest, parseVision } = await import(pathToFileURL(join(plugin, 'lib/vision.js')).href)

const long = (unit, n) => Array.from({ length: n }, () => unit).join('')

// ---- visionRequest inputs ------------------------------------------------

const slideSets = {
  none: [],
  one: [{ expected: 'Headline: Q3 Revenue\nBullets: up 12%' }],
  two: [{ expected: '  Title:   Welcome \t to\n\nthe   deck  ' }, { expected: 'Math: x^2 + 1 = 5' }],
  four: [
    { expected: 'Slide one' },
    { expected: '' },
    { expected: 'Slide three with odd﻿spaces\u0085and NEL' },
    { image: 'data:image/png;base64,AAAA' },
  ],
  five: [{ expected: 'Ref' }, { expected: 'B' }, { expected: 'C' }, { expected: 'D' }, { expected: 'E' }],
  odd: [null, 'just a string', 42, { expected: 12345 }, { expected: ['a', 'b'] }, { expected: null }, {}],
  worksheet: [
    { expected: 'Title: Times tables\n1. 3 × 5 = [box]\n\n   2.   4 ÷ 2 = [box]   \r\nFooter: Score /25\n' + long('x', 450) },
    { expected: Array.from({ length: 90 }, (_, i) => `${i + 1}. ${i} + 1 = [box]`).join('\n') },
    { expected: 7.5 },
    { expected: 1.5e-7 },
    { expected: 1e21 },
    { expected: true },
    { expected: { a: 1 } },
    { expected: [1, 'two\nthree', null, [4, 5]] },
    { expected: '\n\n  \n' },
    {},
  ],
  emoji: [{ expected: long('😀', 250) }, { expected: long('é', 500) }],
  verifyLong: [{ expected: long('a b  ', 3000) + '😀 end' }],
  // Adversarial: JS-only white space (U+FEFF, U+3000, U+2028…) versus
  // characters that are not white space in JS (U+0085, U+180E, U+200B).
  unicode: [
    { expected: '\u2028Head\u2029line\u3000with\u1680odd\u205fspace\u000b\u000c\u00a0end\ufeff' },
    { expected: 'keep\u0085nel\u180emvs\u200bzwsp' },
    { expected: '\r\nline one\rline two\u2028line three\n\n' },
  ],
  // Cuts that fall inside a surrogate pair: JS keeps a lone half, which
  // Node writes to codex's stdin as U+FFFD.
  cut: [{ expected: long('a', 5999) + '😀😀 tail' }, { expected: long('b', 399) + '😀\n' + long('c', 400) + '😀' }],
  numbers: [
    { expected: 0.1 + 0.2 },
    { expected: -1.5 },
    { expected: 5e-324 },
    { expected: 1.7976931348623157e308 },
    { expected: 123e-20 },
    { expected: 1e-7 },
    { expected: 0.000001 },
    { expected: 100 },
    { expected: 2 ** 53 + 2 },
    { expected: [[], [null], [[1, [2, 3]]], { b: 2 }, false] },
    { expected: false },
    { expected: '' },
  ],
}

const styles = ['', '   ', 'Navy background, white Inter type', '  Bold\n\nneon   look  ', long('style ', 200), '\u2028neon\u3000look\u180e😀\ufeff']
const kinds = ['text', 'style', 'look', 'verify', 'other', 'TEXT', '']
const medias = ['slide', 'ad', 'worksheet', 'AD', 'unknown']
// The bytes codex reads on stdin: Node encodes a lone surrogate as U+FFFD.
const asStdin = (text) => Buffer.from(text, 'utf8').toString('utf8')
// What JSON (and so the app) gets for a lone surrogate, made representable in Rust.
const wellFormed = (value) =>
  typeof value === 'string'
    ? value.toWellFormed()
    : Array.isArray(value)
      ? value.map(wellFormed)
      : value && typeof value === 'object'
        ? Object.fromEntries(Object.entries(value).map(([k, v]) => [k, wellFormed(v)]))
        : value

const requests = []
for (const media of medias) {
  for (const kind of kinds) {
    // Unknown kinds and media fall back to the default branches: a few sets are enough there.
    const fallback = !['slide', 'ad', 'worksheet'].includes(media) || !['text', 'style', 'look', 'verify', 'other'].includes(kind)
    for (const [setName, slides] of Object.entries(slideSets)) {
      if (fallback && !['two', 'unicode', 'cut', 'odd'].includes(setName)) continue
      for (const style of kind === 'style' || kind === 'other' ? styles : ['', styles[2]]) {
        const { prompt, schema } = visionRequest(kind, slides, style, media)
        requests.push({ name: `${media}/${kind}/${setName}`, kind, set: setName, style, media, prompt: asStdin(prompt), schema: JSON.stringify(schema) })
      }
    }
  }
}

// ---- parseVision inputs --------------------------------------------------

const answers = [
  null,
  'not an object',
  42,
  [],
  {},
  { slides: 'nope' },
  { slides: [] },
  // text
  {
    slides: [
      { image: 1, issues: [{ kind: 'typo', expected: 'Revenue', found: 'Revenu' }, { kind: 'wrong', expected: 'Same', found: 'same' }] },
      { image: 2, issues: [] },
    ],
  },
  {
    slides: [
      { image: '2', issues: [{ kind: 'bogus', expected: '  a\n\nb ', found: 'c' }, { kind: 'math', expected: '', found: '' }, null, 'x', { kind: 'extra', found: 'stray' }] },
      { image: 1.5, issues: [{ kind: 'missing', expected: 'Total', found: null }] },
      { image: 2.5, issues: 'nope' },
      { image: ' 3 ', issues: [{ kind: 'typo', expected: 'ΣΑΣ', found: 'σας' }, { kind: 'typo', expected: 'Straße', found: 'STRASSE' }] },
      { image: '0x4', issues: [{ kind: 'extra', expected: long('ab ', 300), found: long('😀', 300) }] },
      { image: [1], issues: [{ kind: 'wrong', expected: 'overwritten', found: 'later' }] },
      { image: true, issues: [{ kind: 'wrong', expected: 'image true', found: 'is 1' }] },
      { image: null, issues: [{ kind: 'wrong', expected: 'zero', found: 'key' }] },
      { image: 'abc', issues: [{ kind: 'wrong', expected: 'nan', found: 'key' }] },
      { image: -0.5, issues: [] },
      { image: 1e300 },
      'loose string',
      null,
      [3],
    ],
  },
  // style
  {
    slides: [
      { image: 2, consistent: false, issues: ['Background is white instead of navy'], fix: 'Use the navy background' },
      { image: 3, consistent: true, issues: [], fix: '' },
    ],
  },
  {
    slides: [
      { image: 2, consistent: false, issues: [], fix: 'ignored because no issues' },
      { image: 3, consistent: 'false', issues: ['x'], fix: 'string false is not false' },
      { image: 4, consistent: false, issues: ['  Font   is\nserif ', '', 5, null, long('w', 400)], fix: long('fix ', 300) },
      { image: '5', issues: ['missing consistent means consistent'] },
      { image: 6, consistent: false, issues: ['beyond count'] },
    ],
  },
  { slides: [{ image: 2, consistent: false, issues: 'nope', fix: 'f' }, { image: 3, consistent: null, issues: ['a'], fix: 9 }] },
  // verify
  { score: 10, issues: [], fix: 'ignored' },
  { score: 10, issues: [{ kind: 'count', detail: 'Two cats instead of three' }, { kind: 'bogus', detail: 'Sign reads CAFFE' }, { kind: 'text', detail: '' }], fix: 'Add a third cat; spell the sign CAFE' },
  { score: '7.5', issues: [] },
  { score: 2.5, issues: [] },
  { score: -3, issues: [] },
  { score: 15, issues: [] },
  { score: null, issues: [] },
  { score: 'abc', issues: [] },
  { score: 'abc', issues: [{ detail: 'no kind' }] },
  { score: [9], issues: [{ kind: 'anatomy', detail: '  six\n fingers ' }] },
  { score: 'Infinity', issues: [] },
  { score: '  0x8  ', issues: [{ kind: 'style', detail: 'flat' }], fix: long('f', 900) },
  { issues: Array.from({ length: 12 }, (_, i) => ({ kind: 'artifact', detail: `glitch ${i}` })), fix: 'clean up' },
  { score: 3, issues: [{ kind: 'subject', detail: long('d', 400) }], fix: null },
  // look
  { name: 'Neon Noir', style: 'Rain-soaked night, magenta #ff2bd6 and cyan #00e5ff glow', palette: ['#FF2BD6', 'cyan', '#00e5ff'], background: 'Wet asphalt', typography: '', shapes: '', tags: ['Neon', 'neon', 'night'] },
  { style: '   ' },
  { style: 'x' },
  {
    name: long('Long Name ', 10),
    style: long('word ', 600),
    palette: [' #ABCDEF ', '#abcdeg', '#123', '#1234567', 7, null, '#000000', '#111111', '#222222', '#333333', '#444444', '#555555'],
    background: long('bg ', 40),
    typography: long('t', 300),
    shapes: long('s ', 100),
    tags: ['One', ' one ', 'TWO', '', null, 'three', 'four', 'five', 'six', 'seven', long('t', 40)],
  },
  { style: 'ok', palette: 'nope', tags: 'nope', name: 5 },
  // ---- adversarial ----
  // Number() and Math.round() corner cases for "image"; later duplicates win.
  {
    slides: [
      { image: '1e0', issues: [{ kind: 'typo', expected: 'one', found: 'won' }] },
      { image: ' +2 ', issues: [{ kind: ['typo'], expected: 'two', found: 'tow' }] },
      { image: '\u3000 3 \u2028', issues: [{ kind: 'TYPO', expected: 'three', found: 'tree' }] },
      { image: '.4e1', issues: [{ kind: 'math ', expected: 'x^2', found: 'x2' }] },
      { image: '0b101', issues: [{ kind: 'math', expected: 'five', found: 'fiv' }] },
      { image: '0o6', issues: [{ kind: 'extra', expected: '', found: 'six' }] },
      { image: '-0x1', issues: [{ kind: 'wrong', expected: 'neg hex', found: 'NaN key' }] },
      { image: '1_0', issues: [{ kind: 'wrong', expected: 'underscore', found: 'NaN key' }] },
      { image: '\u0663', issues: [{ kind: 'wrong', expected: 'arabic three', found: 'NaN key' }] },
      { image: [[2]], issues: [{ kind: 'wrong', expected: 'nested array two', found: 'wins over +2' }] },
      { image: [[]], issues: [{ kind: 'wrong', expected: 'zero', found: 'key' }] },
      { image: [true], issues: [{ kind: 'wrong', expected: 'array true', found: 'NaN key' }] },
      { image: 0.49999999999999994, issues: [{ kind: 'wrong', expected: 'rounds', found: 'to zero' }] },
      { image: 1.4999999999999998, issues: [{ kind: 'missing', expected: 'Rounds to 1', found: '' }] },
      { image: 6.5, issues: [{ kind: 'missing', expected: 'Half up to 7', found: '' }] },
      { image: '7.5000000000000001', issues: [{ kind: 'missing', expected: 'string 7.5 rounds to 8', found: '' }] },
      { image: 1.0000000000000002, issues: [{ kind: 'typo', expected: 'Ἀ', found: 'ἀ' }, { kind: 'typo', expected: 'İstanbul', found: 'i̇stanbul' }, { kind: 'typo', expected: 'ΟΔΟΣ', found: 'οδος' }, { kind: 'typo', expected: 'ΟΔΟΣ', found: 'οδοσ' }, { kind: 'typo', expected: 'ẞ', found: 'ß' }] },
      { image: 3, issues: [{ kind: 'typo', expected: long('a', 399) + '😀', found: long('a', 399) + '😁' }, { kind: 'wrong', expected: '\u00a0\ufeff', found: '\u3000' }, { kind: 'wrong', expected: 'nel\u0085', found: 'nel' }] },
      { image: 9007199254740993, issues: [] },
    ],
  },
  // Style corner cases: falsy "consistent", white-space-only issues, cuts inside emoji.
  {
    slides: [
      { image: 2, consistent: 0, issues: ['zero is not false'], fix: 'f' },
      { image: 3, consistent: false, issues: ['  ', '\u3000\u2028', '\ufeff'], fix: 'no real issues' },
      { image: 4, consistent: false, issues: [long('i', 299) + '😀', ['nested'], { text: 'obj' }], fix: long('f', 799) + '😀' },
      { image: 5, consistent: false, issues: ['a'], fix: { text: 'object fix' } },
      { image: '2', consistent: false, issues: ['later duplicate wins'], fix: '  Fix\n it  ' },
    ],
  },
  // Verify corner cases.
  { score: true, issues: [] },
  { score: false, issues: [] },
  { score: [], issues: [] },
  { score: '', issues: [] },
  { score: ' \n\u3000', issues: [] },
  { score: '1e1', issues: [{ kind: 'Subject', detail: 'case matters' }] },
  { score: 9.5, issues: [{ kind: ['count'], detail: 'array kind' }], fix: '\u2028 fix \u2029' },
  { score: 8.5, issues: [{ kind: 'count', detail: 'eight and a half rounds to nine' }] },
  { score: 1.4999999999999998, issues: [] },
  { score: '-0', issues: [] },
  { score: '0b1010', issues: [] },
  { score: [['3']], issues: [] },
  { score: {}, issues: [{ kind: 'text', detail: '\u00a0' }] },
  { score: '-Infinity', issues: [{ kind: 'text', detail: 'x' }] },
  { score: 7, issues: [{ detail: '' }, null, 'str', { detail: 'a' }, { detail: ' ' }, { detail: 'b' }, { detail: 'c' }, { detail: 'd' }, { detail: 'e' }, { detail: 'f' }, { detail: 'g' }, { detail: 'h' }, { detail: 'i' }], fix: long('x', 799) + '😀' },
  { score: 4, issues: [{ kind: 'artifact', detail: long('d', 299) + '😀' }], fix: ['not', 'a string'] },
  // Look corner cases.
  {
    name: long('N', 39) + '😀',
    style: long('s', 1999) + '😀',
    palette: ['#ABCDEF', '#abcdef', '＃ABCDEF', '#ＡBCDEF', '#ABCDE\u0130', ' #A1B2C3\u2028', '#a1b2c3\u0085'],
    background: '\u3000',
    typography: 5,
    shapes: null,
    tags: ['ΑΣ', 'ας', 'Σ', 'σ', 'İ', 'i̇', long('t', 23) + '😀', '\u200b', '\ufeff', 'x', 'y', 'z'],
  },
  { name: '   ', style: '\u2028look\u2029', tags: [5, true, ['a']], palette: [['#000000']] },
  { slides: [{ image: 2, consistent: false, issues: ['dup'] }], style: 'ok' },
]

const counts = [0, 1, 2, 3, 4, 5, 8]
const parses = []
for (const kind of ['text', 'style', 'other', 'look', 'verify', 'LOOK']) {
  for (const answer of answers) {
    for (const count of kind === 'look' || kind === 'verify' ? [1] : counts) {
      const result = parseVision(kind, answer, count)
      parses.push({ kind, answer, count, result: result === undefined ? null : wellFormed(result) })
    }
  }
}

const out = join(root, 'crates/studio-codex/tests/fixtures')
await mkdir(out, { recursive: true })
await writeFile(join(out, 'vision.json'), JSON.stringify({ visionBatch: VISION_BATCH, slideSets, requests, parses }, null, 1) + '\n')
console.log(`wrote ${requests.length} requests and ${parses.length} parses to ${join(out, 'vision.json')}`)

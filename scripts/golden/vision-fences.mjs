#!/usr/bin/env node
// Golden fixtures for the code-fence stripping in crates/studio-codex/src/lib.rs
// (`strip_fences`), the step runCodexJson applies before JSON.parse.
//
// The regex is read from the plugin's lib/codex.js (it is not exported), run on
// fixed tricky inputs plus seeded random ones, and the results are written to
// crates/studio-codex/tests/fixtures/fences.json.
//
//   node scripts/golden/vision-fences.mjs [path/to/plugin]

import { readFile, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const plugin = resolve(process.argv[2] ?? resolve(root, '../dsh-plugins/dsh-gpt-image-playground'))
const source = await readFile(join(plugin, 'lib/codex.js'), 'utf8')
const match = source.match(/raw\.replace\(\/(.+?)\/([a-z]*), ''\)\.trim\(\)/)
if (!match) throw new Error('fence regex not found in lib/codex.js')
const fence = new RegExp(match[1], match[2])
const strip = (raw) => raw.replace(fence, '').trim()

const fixed = [
  '```json\n{"a":1}\n```',
  '```JSON{"a":1}```',
  '```json\r\n{"a":1}\r\n```\r\n',
  'x```y',
  'a\n```\nb```\nc',
  '``````',
  '````',
  '`````json\n1\n`````',
  '```json5\n{}\n```',
  '```Json-ish\n{}\n```',
  ' ```js {}``` ',
  '```\n\n```',
  '  ```json\n{"a":1}\n```  ',
  '﻿```json\n{"a":1}\n```﻿',
  'text before\n```json\n{"a":1}\n```\ntext after',
  '```ſ\n{}\n```',
  '```K\n{}\n```',
  '```é\n{}\n```',
  '```\r```\r```',
  '',
]

// Deterministic pseudo-random strings over the characters that matter.
let seed = 42
const next = () => (seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648
const alphabet = ['`', '`', '`', 'j', 's', 'o', 'n', 'J', 'x', '{', '}', '1', ' ', '\n', '\n', '\r', ' ', ' ', '\t', '﻿', 'é', '😀']
const random = Array.from({ length: 600 }, () => Array.from({ length: Math.floor(next() * 24) }, () => alphabet[Math.floor(next() * alphabet.length)]).join(''))

const cases = [...fixed, ...random].map((input) => ({ input, output: strip(input) }))
const out = join(root, 'crates/studio-codex/tests/fixtures/fences.json')
await writeFile(out, JSON.stringify({ regex: fence.toString(), cases }, null, 1) + '\n')
console.log(`wrote ${cases.length} fence cases (${fence}) to ${out}`)

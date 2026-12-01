# Third-party notices

Image Studio ships the following third-party work.

## GPT Image Playground (the web interface in `app/`)

- Project: GPT Image Playground
- Author: CookSleep
- Source: https://github.com/CookSleep/gpt_image_playground
- License: MIT (full text below)

`app/` is a production build of a modified copy of that project (a studio
layout, extra tools, host integration for this app, and the cost and
spending views). `scripts/sync-frontend.mjs` copies the build in and makes a
few more edits, described in `docs/ARCHITECTURE.md`.

### MIT License (GPT Image Playground)

```
MIT License

Copyright (c) 2026 CookSleep

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
## KaTeX fonts (inside `app/assets/`)

Part of the upstream build, used by its math rendering.

- Project: KaTeX — https://github.com/KaTeX/KaTeX
- License: MIT

## Inter (inside `app/assets/`)

The interface font. Bundled as variable `.woff2` files through the
`@fontsource-variable/inter` package.

- Project: Inter, by Rasmus Andersson and the Inter Project Authors (https://github.com/rsms/inter)
- License: SIL Open Font License 1.1

## Fredoka (inside `app/assets/`)

The rounded face the app uses for the text it sets on editable worksheet covers (ribbon,
slogan, school name). Bundled as variable `.woff2` files through the `@fontsource-variable/fredoka` package.

- Project: Fredoka, by Milena Brandão and Hafontia (https://github.com/hafontia/Fredoka-One)
- License: SIL Open Font License 1.1

## Phosphor Icons (compiled into the app's JavaScript)

The interface icons, from the `@phosphor-icons/react` package.

- Project: Phosphor Icons (https://github.com/phosphor-icons/react)
- License: MIT, Copyright (c) 2020 Phosphor Icons

## Fonts loaded at runtime, not bundled

The upstream app can load HarmonyOS Sans SC and Maple Mono from a public CDN
depending on its build settings; those files are **not** part of this app.
Their licenses (HarmonyOS Sans Fonts License Agreement, SIL OFL 1.1) are
documented in the upstream repository under `third-party-licenses/`.

## Real-ESRGAN (downloaded on request, not bundled)

- Project: Real-ESRGAN, ncnn Vulkan build (`realesrgan-ncnn-vulkan`) and its models
- Authors: Xintao Wang and contributors
- Source: https://github.com/xinntao/Real-ESRGAN (release v0.2.5.0)
- License: BSD-3-Clause

Image Studio does not contain Real-ESRGAN. When the user clicks **Install local
upscaler**, the app downloads the official release archive for the current
platform from GitHub, checks its size and SHA-256 against the values pinned in
`crates/studio-media/src/upscaler.rs`, and unpacks it into the app's data folder.

## Rust and npm dependencies

The Rust crates in `Cargo.lock` and the npm packages in `package-lock.json`
keep their own licenses; they are not copied into this repository.

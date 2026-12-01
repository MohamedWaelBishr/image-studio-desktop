//! Slide / ad / worksheet checks (port of `lib/vision.js`).
//!
//! Codex CLI looks at rendered images and answers as JSON. `text` proofreads
//! each image against its brief, `style` compares images with a reference,
//! `look` reads a reusable visual style from one image and `verify` checks one
//! generated image against its prompt. Prompts and schemas are byte-for-byte
//! the plugin's (golden tests in `tests/vision_golden.rs`).

use crate::js;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// Most slides one codex run looks at (`VISION_BATCH`).
pub const VISION_BATCH: usize = 4;

/// Issue kinds a text check may report (vision.js:28).
const TEXT_KINDS: [&str; 5] = ["typo", "wrong", "missing", "extra", "math"];

/// Issue kinds a prompt check may report (vision.js:69).
const VERIFY_KINDS: [&str; 7] = ["subject", "count", "text", "anatomy", "composition", "style", "artifact"];

fn text_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["slides"],
        "properties": {
            "slides": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["image", "issues"],
                    "properties": {
                        "image": { "type": "integer" },
                        "issues": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["kind", "expected", "found"],
                                "properties": {
                                    "kind": { "type": "string", "enum": TEXT_KINDS },
                                    "expected": { "type": "string" },
                                    "found": { "type": "string" }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

fn style_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["slides"],
        "properties": {
            "slides": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["image", "consistent", "issues", "fix"],
                    "properties": {
                        "image": { "type": "integer" },
                        "consistent": { "type": "boolean" },
                        "issues": { "type": "array", "items": { "type": "string" } },
                        "fix": { "type": "string" }
                    }
                }
            }
        }
    })
}

fn look_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["name", "style", "palette", "background", "typography", "shapes", "tags"],
        "properties": {
            "name": { "type": "string" },
            "style": { "type": "string" },
            "palette": { "type": "array", "items": { "type": "string" } },
            "background": { "type": "string" },
            "typography": { "type": "string" },
            "shapes": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } }
        }
    })
}

fn verify_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["score", "issues", "fix"],
        "properties": {
            "score": { "type": "integer" },
            "issues": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "detail"],
                    "properties": {
                        "kind": { "type": "string", "enum": VERIFY_KINDS },
                        "detail": { "type": "string" }
                    }
                }
            },
            "fix": { "type": "string" }
        }
    })
}

/// `slide?.expected` (only objects have properties that JSON can set).
fn expected(slide: Option<&Value>) -> Option<&Value> {
    slide.and_then(|slide| slide.as_object()).and_then(|object| object.get("expected"))
}

/// `Image n must show: …` lines for the slide and ad text checks.
fn must_show_lines(slides: &[Value]) -> impl Iterator<Item = String> + '_ {
    slides.iter().enumerate().map(|(i, slide)| {
        let text = js::clean(expected(Some(slide)), None);
        format!("Image {} must show: {}", i + 1, if text.is_empty() { "(no text)" } else { &text })
    })
}

/// `cond ? \`The deck style: ${str(style, Infinity)}\` : ''` (the empty line is filtered out later).
fn style_line(label: &str, style: &str) -> String {
    if style.is_empty() {
        String::new()
    } else {
        format!("{label}{}", js::clean_str(style, None))
    }
}

/// `[...].filter(Boolean).join('\n')`.
fn join_non_empty(lines: Vec<String>) -> String {
    lines.into_iter().filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n")
}

/// `visionRequest(kind, slides, style, media)` → `(prompt, schema)` (vision.js:94).
///
/// `slides` are `{ expected? }` in image order (style: image 1 is the
/// reference). `media` is `slide`, `ad` (Campaign Kit) or `worksheet`
/// (Worksheet Studio); the caller passes `''` for no style.
pub fn vision_request(kind: &str, slides: &[Value], style: &str, media: &str) -> (String, Value) {
    if media == "ad" && (kind == "text" || kind == "style") {
        return ad_request(kind, slides, style);
    }
    if media == "worksheet" && (kind == "text" || kind == "style") {
        return worksheet_request(kind, slides, style);
    }
    if kind == "verify" {
        let prompt_text = js::clean(expected(slides.first()), Some(6000));
        let prompt = [
            "You check one generated image against the prompt it was made from.".to_string(),
            "Report only clear, visible problems a careful viewer would notice:".into(),
            "- \"subject\": a requested subject, object, attribute or action is missing or wrong (wrong color, wrong material, wrong pose).".into(),
            "- \"count\": the number of people or objects differs from the prompt.".into(),
            "- \"text\": requested words are misspelled, garbled, missing, or extra gibberish text appears. Quote the words.".into(),
            "- \"anatomy\": malformed hands, fingers, faces, limbs or animals.".into(),
            "- \"composition\": the requested framing, viewpoint, layout or aspect is ignored.".into(),
            "- \"style\": the requested medium, style, lighting or palette is ignored.".into(),
            "- \"artifact\": obvious glitches, smears, seams, duplicated parts or broken geometry.".into(),
            "Do not report things the prompt leaves open, and do not report taste. Each \"detail\" is one short concrete sentence.".into(),
            "\"score\": 1-10 for how well the image follows the prompt (10 = everything requested is there and nothing is broken).".into(),
            "\"fix\": one instruction for an image editing model that keeps everything that is right and corrects every issue; empty when there are no issues.".into(),
            String::new(),
            format!("Prompt: {}", if prompt_text.is_empty() { "(no prompt)" } else { &prompt_text }),
        ]
        .join("\n");
        return (prompt, verify_schema());
    }
    if kind == "look" {
        let prompt = [
            "Describe the reusable VISUAL STYLE of the attached image so an image model can apply it to any other subject.",
            "Keep only the look: medium and rendering technique, color palette, lighting, texture and finish, composition and framing habits, mood, and typography if there is text. Do not describe the subject, objects, story, people or the words written in it.",
            "\"style\": one paragraph of 40-80 words an image model can follow, naming the main colors with hex codes.",
            "\"name\": 2-4 words, Title Case. \"palette\": 3-6 hex colors (#rrggbb), most used first. \"background\": 2-5 words. \"typography\": the font feel if there is text, else empty. \"shapes\": recurring shapes or motifs in 2-5 words, else empty. \"tags\": 3-6 lowercase words (medium, mood, palette).",
        ]
        .join("\n");
        return (prompt, look_schema());
    }
    if kind == "text" {
        let mut lines = vec![
            format!("You proofread {} rendered presentation slide image(s) against the text each one must show.", slides.len()),
            "Report only real differences in the visible text: misspelled words (\"typo\"), wrong words or numbers (\"wrong\"), required text that is absent (\"missing\"), and readable extra text that is not in the brief (\"extra\"; ignore small decorative labels on icons or charts).".into(),
            "Ignore the page number in the corner, letter case, line breaks, the part labels such as \"Headline:\" or \"Bullets:\" in the brief, and punctuation that does not change the meaning.".into(),
            "Math (\"Math:\" lines): check every expression symbol by symbol. A wrong or missing digit, sign, decimal point, variable or exponent, a fraction with top and bottom swapped or drawn as an unclear slash, a misplaced exponent, or a root bar that does not cover the right part is a \"math\" issue. Write \"expected\" and \"found\" in the same linear notation (a/b, x^2, sqrt()).".into(),
            "For each issue give \"expected\" (the text from the brief, empty for extra) and \"found\" (what the image shows, empty for missing). A slide without problems gets an empty \"issues\" list.".into(),
            "Return one entry per image, \"image\" being its number.".into(),
            String::new(),
        ];
        lines.extend(must_show_lines(slides));
        return (lines.join("\n"), text_schema());
    }
    let lines = vec![
        format!("Image 1 is the reference slide of a presentation deck. Images 2-{} are other slides of the same deck.", slides.len()),
        style_line("The deck style: ", style),
        "For each of images 2 onward, decide whether it matches the reference in background color and treatment, color palette, typography (font family, weight, sizes) and recurring shapes. Layout and content are allowed to differ.".into(),
        "Set \"consistent\" to false only when the difference is clearly visible. List each visible difference in \"issues\" (short, concrete, e.g. \"Background is white instead of navy\"), and write \"fix\": one instruction for an image model to bring the slide back to the deck style (empty when consistent).".into(),
        "Return one entry per image from 2 onward, \"image\" being its number.".into(),
    ];
    (join_non_empty(lines), style_schema())
}

/// Campaign Kit checks: same answers as the slide checks, worded for ads (vision.js:157).
fn ad_request(kind: &str, slides: &[Value], campaign_style: &str) -> (String, Value) {
    if kind == "text" {
        let mut lines = vec![
            format!("You proofread {} rendered marketing image(s) (social posts, stories, banners, thumbnails, posters) against the copy each one must show.", slides.len()),
            "Report only real differences in the visible copy: misspelled words (\"typo\"), wrong words or numbers (\"wrong\"), required copy that is absent (\"missing\"), and readable extra text that is not in the copy (\"extra\"; ignore a brand name or logo printed on the product itself and tiny decorative text).".into(),
            "Ignore letter case, line breaks, the part labels such as \"Headline:\", \"Subline:\" or \"CTA:\" in the copy, and punctuation that does not change the meaning.".into(),
            "For each issue give \"expected\" (the copy, empty for extra) and \"found\" (what the image shows, empty for missing). An image without problems gets an empty \"issues\" list.".into(),
            "Return one entry per image, \"image\" being its number.".into(),
            String::new(),
        ];
        lines.extend(must_show_lines(slides));
        return (lines.join("\n"), text_schema());
    }
    let lines = vec![
        format!("Image 1 is the hero asset of a marketing campaign. Images 2-{} are other assets of the same campaign, in other formats and shapes.", slides.len()),
        style_line("The campaign look: ", campaign_style),
        "For each of images 2 onward, decide whether it clearly belongs to the same campaign as image 1: same color palette, same typography (font family and weight), same background treatment and graphic motifs, and the same hero subject (product, character or scene) with the same design. Shape, crop, layout and the amount of text are allowed to differ.".into(),
        "Set \"consistent\" to false only when the difference is clearly visible. List each visible difference in \"issues\" (short, concrete, e.g. \"Headline font is a serif instead of a bold grotesk\", \"The bottle is green instead of amber\"), and write \"fix\": one instruction for an image model to bring the asset back in line with the campaign (empty when consistent).".into(),
        "Return one entry per image from 2 onward, \"image\" being its number.".into(),
    ];
    (join_non_empty(lines), style_schema())
}

/// Worksheet Studio checks: every question on a children's worksheet page (vision.js:185).
fn worksheet_request(kind: &str, slides: &[Value], look: &str) -> (String, Value) {
    if kind == "text" {
        let mut lines = vec![
            format!("You proofread {} rendered worksheet page image(s) for primary-school children against the exact text each page must show. Children will write on these pages, so every question must be exactly right.", slides.len()),
            "Read every numbered question on the page and compare it with its line in the list, symbol by symbol: each digit, the operator (× ÷ + −), \"=\", the position of each answer box and the question number.".into(),
            "\"[box]\" in the list means an EMPTY answer box. A box that has a number, letter or answer written in it is an \"extra\" issue: \"expected\" empty, \"found\" like \"7 in the box of question 1\".".into(),
            "Issue kinds: \"math\" for a question that differs in any digit, operator, \"=\" or box position (write \"expected\" and \"found\" as the whole question line, e.g. \"3. 3 × 5 = [box]\"); \"missing\" for a question, section title, label or total that is absent; \"typo\" for a misspelled word; \"wrong\" for a wrong word, number, question number or total; \"extra\" for readable text that is not in the list (extra questions, answers, stray words).".into(),
            "Ignore: the empty white band at the top of the page, mascots, props and decorations without words, letter case, line breaks, the part labels such as \"Title:\", \"Ribbon:\", \"Page label:\", \"Section A:\" or \"Footer:\" in the list, the blank writing lines after \"Name:\" and \"Date:\", the gap before \"/25\" in a total, and whether the marks label uses [ ] or ( ).".into(),
            "An image without problems gets an empty \"issues\" list. Return one entry per image, \"image\" being its number.".into(),
            String::new(),
        ];
        // One line per question (the studio sends them that way); `str()` would join them.
        lines.extend(slides.iter().enumerate().map(|(i, slide)| {
            // `String(s?.expected ?? '')`
            let raw = match expected(Some(slide)) {
                None | Some(Value::Null) => String::new(),
                Some(value) => js::to_string(value),
            };
            let body = raw
                .split('\n')
                .map(|line| js::clean_str(line, Some(400)))
                .filter(|line| !line.is_empty())
                .take(80)
                .collect::<Vec<_>>()
                .join("\n");
            format!("Image {} must show:\n{}", i + 1, if body.is_empty() { "(no text)" } else { &body })
        }));
        return (lines.join("\n"), text_schema());
    }
    let lines = vec![
        format!("Image 1 is page 1 of an illustrated worksheet pack for children. Images 2-{} are other pages of the same pack.", slides.len()),
        style_line("The pack look: ", look),
        "For each of images 2 onward, decide whether it clearly belongs to the same pack as image 1: the same title lettering and colors, the same ribbon and page-label style, the same panel shapes, tab and badge style, the same answer-box style, the same palette and the same mascots. The questions, section titles and number of questions are allowed to differ.".into(),
        "Set \"consistent\" to false only when the difference is clearly visible. List each visible difference in \"issues\" (short, concrete, e.g. \"Section badges are circles instead of yellow stars\"), and write \"fix\": one instruction for an image model to bring the page back in line with page 1 (empty when consistent).".into(),
        "Return one entry per image from 2 onward, \"image\" being its number.".into(),
    ];
    (join_non_empty(lines), style_schema())
}

/// `value?.[key]` for any JSON value.
fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|object| object.get(key))
}

/// `Array.isArray(value?.[key]) ? value[key] : []`.
fn list<'a>(value: Option<&'a Value>, key: &str) -> &'a [Value] {
    match value.and_then(|value| field(value, key)) {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

/// `parseVision(kind, answer, count)` (vision.js:215): one result per input
/// image (text: image 1..n; style: image 2..n). `Value::Null` where JS
/// returns `null`.
pub fn parse_vision(kind: &str, answer: &Value, count: usize) -> Value {
    if kind == "look" {
        return parse_look(answer);
    }
    if kind == "verify" {
        return parse_verify(answer);
    }
    // `new Map(list.map((s) => [Math.round(Number(s?.image)), s]))`: later entries win.
    let mut by_image: HashMap<i64, &Value> = HashMap::new();
    for slide in list(Some(answer), "slides") {
        let key = js::round(js::to_number(field(slide, "image")));
        if key.is_finite() && key.fract() == 0.0 && key.abs() < 9.0e15 {
            by_image.insert(key as i64, slide);
        }
    }
    let lookup = |image: usize| i64::try_from(image).ok().and_then(|image| by_image.get(&image).copied());
    if kind == "text" {
        let results = (0..count)
            .map(|i| {
                let slide = lookup(i + 1);
                let issues: Vec<Value> = list(slide, "issues")
                    .iter()
                    .filter_map(|issue| {
                        let kind = match field(issue, "kind") {
                            Some(Value::String(kind)) if TEXT_KINDS.contains(&kind.as_str()) => kind.as_str(),
                            _ => "wrong",
                        };
                        let expected = js::clean(field(issue, "expected"), Some(400));
                        let found = js::clean(field(issue, "found"), Some(400));
                        if expected.is_empty() && found.is_empty() {
                            return None;
                        }
                        if expected.to_lowercase() == found.to_lowercase() {
                            return None;
                        }
                        Some(json!({ "kind": kind, "expected": expected, "found": found }))
                    })
                    .collect();
                json!({ "checked": slide.is_some(), "issues": issues })
            })
            .collect();
        return Value::Array(results);
    }
    let results = (0..count.saturating_sub(1))
        .map(|i| {
            let slide = lookup(i + 2);
            let issues: Vec<Value> = list(slide, "issues")
                .iter()
                .map(|issue| js::clean(Some(issue), Some(300)))
                .filter(|issue| !issue.is_empty())
                .map(Value::String)
                .collect();
            // `s ? s.consistent !== false || !issues.length : true`
            let consistent = match slide {
                Some(slide) => field(slide, "consistent") != Some(&Value::Bool(false)) || issues.is_empty(),
                None => true,
            };
            let fix = if consistent { String::new() } else { js::clean(slide.and_then(|slide| field(slide, "fix")), Some(800)) };
            json!({
                "checked": slide.is_some(),
                "consistent": consistent,
                "issues": if consistent { Vec::new() } else { issues },
                "fix": fix,
            })
        })
        .collect();
    Value::Array(results)
}

/// `parseVerify(value)` (vision.js:239): score 1-10 (lowered when issues are
/// found), issues, fix.
pub fn parse_verify(value: &Value) -> Value {
    let issues: Vec<Value> = list(Some(value), "issues")
        .iter()
        .filter_map(|issue| {
            let kind = match field(issue, "kind") {
                Some(Value::String(kind)) if VERIFY_KINDS.contains(&kind.as_str()) => kind.as_str(),
                _ => "subject",
            };
            let detail = js::clean(field(issue, "detail"), Some(300));
            (!detail.is_empty()).then(|| json!({ "kind": kind, "detail": detail }))
        })
        .take(8)
        .collect();
    let raw = js::round(js::to_number(field(value, "score")));
    let mut score: i64 = if raw.is_finite() {
        raw.clamp(1.0, 10.0) as i64
    } else if issues.is_empty() {
        10
    } else {
        5
    };
    // A perfect score with listed problems is a contradiction: trust the problems.
    if !issues.is_empty() && score > 8 {
        score = 8;
    }
    let fix = if issues.is_empty() { String::new() } else { js::clean(field(value, "fix"), Some(800)) };
    json!({ "score": score, "issues": issues, "fix": fix })
}

/// `/^#[0-9a-f]{6}$/i`.
fn is_hex_color(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

/// `parseLook(value)` (vision.js:254): a style read from an image, or `Null`.
pub fn parse_look(value: &Value) -> Value {
    let style = js::clean(field(value, "style"), Some(2000));
    if style.is_empty() {
        return Value::Null;
    }
    let name = js::clean(field(value, "name"), Some(40));
    let palette: Vec<Value> = list(Some(value), "palette")
        .iter()
        .map(|color| js::clean(Some(color), Some(7)).to_lowercase())
        .filter(|color| is_hex_color(color))
        .take(6)
        .map(Value::String)
        .collect();
    let mut seen = HashSet::new();
    let tags: Vec<Value> = list(Some(value), "tags")
        .iter()
        .map(|tag| js::clean(Some(tag), Some(24)).to_lowercase())
        .filter(|tag| !tag.is_empty())
        .filter(|tag| seen.insert(tag.clone()))
        .take(6)
        .map(Value::String)
        .collect();
    let mut look = Map::new();
    look.insert("name".into(), Value::String(if name.is_empty() { "Image style".into() } else { name }));
    look.insert("style".into(), Value::String(style));
    look.insert("palette".into(), Value::Array(palette));
    look.insert("background".into(), Value::String(js::clean(field(value, "background"), Some(60))));
    look.insert("typography".into(), Value::String(js::clean(field(value, "typography"), Some(200))));
    look.insert("shapes".into(), Value::String(js::clean(field(value, "shapes"), Some(120))));
    look.insert("tags".into(), Value::Array(tags));
    Value::Object(look)
}

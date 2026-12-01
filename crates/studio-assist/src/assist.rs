//! Port of the plugin's `lib/assist.js`: the 12 prompt-assistant actions
//! (enhance, translate, variations, surprise, ideas, tag, fix, storyboard,
//! look, style_mix, style_suggest, remix), their prompts and answer parsers,
//! and the shared answer helpers (`cleanPrompt`, `parseJsonAnswer`).

use crate::js::{
    self, array, as_str, coalesce, get, is_object, len16, num_to_string, or_number, slice16, str_of, to_js_string,
    to_number, trim, truthy, INF, WS_CLASS,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

/// What a request carries besides the prompt (`extra` in `runAssist`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Extra {
    pub error: Option<String>,
    pub complaint: Option<String>,
    pub frames: Option<f64>,
    pub options: Option<Value>,
}

impl Extra {
    /// `extra.options` as a JS value (`undefined` when absent).
    pub(crate) fn options(&self) -> Option<&Value> {
        self.options.as_ref()
    }
}

const KEEP_TOKENS: &str = "Copy every reference token such as \"@Image 1\" or \"@Turn 2 image 1\" exactly as written, in a sensible place. Keep any text the user wants rendered inside the image (usually in quotes) verbatim.";

const PLAIN: &str = "Return ONLY the prompt text: no preamble, no explanation, no quotes around it, no Markdown, no labels.";

const ENHANCE_LEVELS: [&str; 3] = ["polish", "enrich", "director"];
const ENHANCE_KINDS: [&str; 6] = ["edit", "text", "logo", "photo", "illustration", "scene"];

// --- context lines ----------------------------------------------------------

static SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^([0-9]+){WS_CLASS}*[xX:×]{WS_CLASS}*([0-9]+)$")).expect("size pattern"));
static RATIO_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new("([0-9]+):([0-9]+)$").expect("ratio pattern"));

fn gcd(a: f64, b: f64) -> f64 {
    let (mut a, mut b) = (a, b);
    while b != 0.0 && !b.is_nan() {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// Orientation words for a size such as "1536x1024" or "16:9" ('' for auto or unknown). (`describeSize`)
pub(crate) fn describe_size(size: Option<&Value>) -> String {
    let text = js::to_js_string_or_empty(size);
    let Some(caps) = SIZE.captures(trim(&text)) else { return String::new() };
    let w = js::string_to_number(&caps[1]);
    let h = js::string_to_number(&caps[2]);
    if w == 0.0 || h == 0.0 || w.is_nan() || h.is_nan() {
        return String::new();
    }
    let ratio = w / h;
    let shape = if ratio > 1.05 {
        "landscape (wide)"
    } else if ratio < 0.95 {
        "portrait (tall)"
    } else {
        "square"
    };
    let line = format!("{shape}, {}:{}", num_to_string(w), num_to_string(h));
    let Some(caps) = RATIO_TAIL.captures(&line) else { return line };
    let Some(whole) = caps.get(0) else { return line };
    let a = js::string_to_number(&caps[1]);
    let b = js::string_to_number(&caps[2]);
    let g = gcd(a, b);
    format!("{}{}:{}", &line[..whole.start()], num_to_string(a / g), num_to_string(b / g))
}

/// What each attached image is for (reference roles from the composer).
fn role_phrase(role: &str) -> Option<&'static str> {
    Some(match role {
        "subject" => "the subject to keep the same",
        "product" => "a product to reproduce exactly (shape, logo, printed text)",
        "style" => "a style reference only (look, not content)",
        "layout" => "a layout reference only (composition and framing)",
        "edit" => "the picture to edit (keep what the prompt does not change)",
        _ => return None,
    })
}

/// `referenceRoleLines(list, count)`.
fn reference_role_lines(list: Option<&Value>, count: usize) -> Vec<String> {
    array(list)
        .iter()
        .take(count)
        .enumerate()
        .filter_map(|(i, role)| role_phrase(&to_js_string(Some(role))).map(|phrase| format!("@Image {} is {phrase}", i + 1)))
        .collect()
}

/// What the composer knows that should shape a prompt. (`contextBlock`)
pub(crate) fn context_block(options: Option<&Value>, refs: bool) -> String {
    let o = if truthy(options) && is_object(options) { options } else { None };
    let mut lines = Vec::new();
    let shape = describe_size(get(o, "size"));
    if !shape.is_empty() {
        lines.push(format!("- Canvas: {shape}. Compose for this shape."));
    }
    let count = js::max(0.0, js::min(16.0, or_number(to_number(get(o, "references")), 0.0).floor())) as usize;
    if refs && count > 0 {
        let tokens = (1..=count).map(|i| format!("@Image {i}")).collect::<Vec<_>>().join(", ");
        let verb = if count > 1 { "s are" } else { " is" };
        lines.push(format!(
            "- {count} reference image{verb} attached ({tokens}). The image model sees them; describe how to use them instead of re-describing what they show."
        ));
    }
    let roles = if refs && count > 0 { reference_role_lines(get(o, "referenceRoles"), count) } else { Vec::new() };
    if !roles.is_empty() {
        lines.push(format!(
            "- The person said what each image is for (the app tells the image model this separately, so do not repeat it word for word; write the prompt so it agrees): {}. Never describe a style or layout image's people, objects or text as things to include.",
            roles.join("; ")
        ));
    }
    let locked = str_of(get(o, "lockedStyle"), 600);
    if !locked.is_empty() {
        lines.push(format!(
            "- This style is added to the prompt automatically afterwards: \"{locked}\". Do not repeat it and do not add a different medium, palette or rendering style that would clash with it."
        ));
    }
    let model = str_of(get(o, "model"), 80);
    if !model.is_empty() {
        lines.push(format!("- Image model: {model}."));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("Context:\n{}", lines.join("\n"))
    }
}

fn avoid_line(list: Option<&Value>, label: &str) -> String {
    let items: Vec<String> = array(list).iter().map(|t| str_of(Some(t), 80)).filter(|t| !t.is_empty()).take(16).collect();
    if items.is_empty() {
        String::new()
    } else {
        format!("{label}: {}.", items.join("; "))
    }
}

fn taste_line(list: Option<&Value>) -> String {
    let items: Vec<String> = array(list).iter().map(|t| str_of(Some(t), 40)).filter(|t| !t.is_empty()).take(12).collect();
    if items.is_empty() {
        String::new()
    } else {
        format!("The person's taste (tags from images they liked): {}. Let it inspire the look, not the subject.", items.join(", "))
    }
}

/// `[...].filter(Boolean).join(sep)`.
pub(crate) fn join_nonempty<S: AsRef<str>>(parts: &[S], sep: &str) -> String {
    parts.iter().map(AsRef::as_ref).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(sep)
}

// --- system prompts ---------------------------------------------------------

const ENHANCE_SYSTEM: &[&str] = &[
    "You are an expert prompt writer for text-to-image and image-editing models such as GPT Image.",
    "Improve the user's prompt so the model draws exactly what they mean. Keep their intent, subject and every explicit constraint; never invent unrelated subjects, brands, logos or text overlays.",
    "First decide the kind of request, then follow its rules:",
    "- \"edit\": reference images are attached and the prompt asks to change them. Do NOT re-describe the whole scene. State precisely what changes, then what must stay exactly the same (identity, face, pose, composition, framing, lighting, colors, text) unless the user asked to change it.",
    "- \"text\": a poster, cover, infographic, sign, UI, label or any image whose words matter. Put every word to render in double quotes exactly as given (fix only obvious typos), and say where it goes, its size, weight and typeface style, and the visual hierarchy. Keep on-image text short. Never add text the user did not ask for.",
    "- \"logo\": a logo, icon, emblem or sticker: simple bold shapes, few colors, flat or the asked finish, plain background, clear silhouette at small sizes.",
    "- \"photo\": a realistic photograph: subject, setting, camera position, lens and focal length, depth of field, light source and quality, materials and textures, natural imperfections.",
    "- \"illustration\": drawn, painted or 3D art: medium and technique, line and shape language, palette, lighting, texture.",
    "- \"scene\": anything else.",
    "Make vague words concrete (\"nice light\" becomes a named light source and direction). Remove contradictions. Order the description from the most to the least important.",
    KEEP_TOKENS,
];

fn enhance_level_text(level: &str) -> &'static str {
    match level {
        "polish" => "Level POLISH: a light touch. Fix grammar, ambiguity and vague words and add only the 1-3 details that matter most. Stay close to the original length (at most about 40% longer). Do not add new objects or change the style.",
        "director" => "Level DIRECTOR: a structured brief on separate lines, each starting with a label: \"Goal:\", \"Subject:\", \"Composition:\", \"Setting:\", \"Lighting:\", \"Style:\", then \"Text:\" only when words are rendered, \"Keep:\" only for edits, and \"Avoid:\" (2-5 short items). One or two dense sentences per line, 90-180 words in total.",
        _ => "Level ENRICH: a full rewrite in natural sentences, 60-130 words, covering subject, composition and framing, setting, lighting, palette, mood, and medium or camera, as the kind needs.",
    }
}

const ENHANCE_OUTPUT: &str = "Return ONLY a JSON object: {\"kind\": one of \"edit\" | \"text\" | \"logo\" | \"photo\" | \"illustration\" | \"scene\", \"prompt\": \"the improved prompt in English\", \"changes\": [\"3-6 short notes, 2-8 words each, on what you added or clarified\"]}. Inside \"prompt\" use \\n between lines of a Director brief and no Markdown.";

/// `enhanceLevel(level)`: the level, or `enrich` when unknown.
pub(crate) fn enhance_level(level: Option<&Value>) -> &'static str {
    let asked = as_str(level).unwrap_or("");
    ENHANCE_LEVELS.iter().copied().find(|l| *l == asked).unwrap_or("enrich")
}

/// System prompt for Enhance at one level. (`enhanceSystem`)
pub(crate) fn enhance_system(level: Option<&Value>) -> String {
    [ENHANCE_SYSTEM.join("\n").as_str(), enhance_level_text(enhance_level(level)), ENHANCE_OUTPUT].join("\n")
}

/// The static system prompt of an assist action other than `enhance`.
pub(crate) fn system(action: &str) -> String {
    let lines: Vec<&str> = match action {
        "enhance" => return enhance_system(None),
        "translate" => vec![
            "Translate the user's image-generation prompt into natural English for a text-to-image model.",
            "Keep the meaning and level of detail; do not add or remove content. If it is already English, fix only grammar and clarity.",
            KEEP_TOKENS,
            PLAIN,
        ],
        "variations" => vec![
            "You write alternative prompts for text-to-image models.",
            "Given the user's prompt, write exactly 3 distinct variations in English that keep the core subject but explore different composition, style, lighting or mood. Each 30-90 words.",
            KEEP_TOKENS,
            "Return ONLY a JSON array of 3 strings, nothing else.",
        ],
        "surprise" => vec![
            "You invent striking, original images for text-to-image models: the kind people stop scrolling for.",
            "You get a set of ingredients rolled at random (and sometimes a theme). Weave them into ONE coherent, surprising image: find the idea that makes them belong together instead of listing them. You may drop at most one ingredient that truly clashes; never drop the theme.",
            "Write the prompt in English, 50-100 words: a clear focal subject, setting, composition and framing, lighting, palette and medium, plus one memorable detail.",
            "Avoid real people, brands, copyrighted characters and readable text. Avoid tired AI clichés (glowing jellyfish, generic cyberpunk city, astronaut on a horse, floating islands) unless an ingredient asks for them.",
            "Return ONLY a JSON object: {\"title\": \"2-5 word name\", \"hook\": \"one short sentence on what makes it special\", \"prompt\": \"...\"}.",
        ],
        "ideas" => vec![
            "You turn a short image idea into finished prompts for text-to-image models such as GPT Image.",
            "Write exactly 4 clearly different takes on the idea, in English, one per angle:",
            "1) \"Faithful\": the idea as asked, polished and well composed. 2) \"Bold\": dramatic and cinematic: stronger camera, light and color. 3) \"New medium\": the same idea in a surprising art form or material (for example risograph, claymation, stained glass, embroidery, blueprint). 4) \"Story\": a narrative or conceptual twist: a moment, a metaphor or an unusual point of view.",
            "For each take give: \"angle\" (exactly as named above), \"title\" (2-4 words), \"subject\", \"style\", \"lighting\", \"camera\" (each a short phrase), \"palette\" (3-5 hex colors that the take uses), and \"prompt\": one complete 60-110 word prompt that combines all of them.",
            KEEP_TOKENS,
            "Return ONLY a JSON array of 4 objects with exactly those keys, nothing else.",
        ],
        "tag" => vec![
            "You label images in a gallery from the prompt that made them.",
            "Give a short \"title\" (2-4 words, Title Case, no quotes, no trailing period) and 3-6 \"tags\" (lowercase single words or short phrases: subject, style, mood, colors).",
            "Write in English even if the prompt is not.",
            "Return ONLY a JSON object like {\"title\": \"...\", \"tags\": [\"...\", \"...\"]}, nothing else.",
        ],
        "fix" => vec![
            "You help people fix image generations that failed or came out wrong.",
            "You get the prompt, and either the error the image service returned or what the person says is wrong. You cannot see the image.",
            "Explain the most likely cause in 1-3 plain sentences (for example: blocked words, a real person or brand, conflicting instructions, text that is too long to render, a vague subject).",
            "Then write a corrected prompt in English that keeps what the person wanted and removes the cause. Do not explain inside the prompt.",
            "When the cause is a real person, brand or copyrighted character, replace it with an original design that does not copy their recognizable look (colors, outfit, logo, silhouette).",
            KEEP_TOKENS,
            "Return ONLY a JSON object like {\"explanation\": \"...\", \"prompt\": \"...\"}, nothing else.",
        ],
        "storyboard" => vec![
            "You plan an image series (storyboard, comic, product shots, slides) for a text-to-image model that sees each prompt on its own.",
            "From the user's description, decide one visual \"style\" (medium, palette, lighting, rendering; 20-40 words) and the recurring \"characters\" or objects (exact look: shape, colors, clothing, materials; 20-60 words).",
            "Then write the requested number of frames in story order. Each frame has a short \"title\" (2-5 words) and a complete \"prompt\" (60-120 words) that repeats the style and the full character description verbatim, then describes that frame's action, setting and camera.",
            "Keep characters identical across frames. No real people, brands or copyrighted characters. Write in English.",
            KEEP_TOKENS,
            "Return ONLY a JSON object: {\"title\": \"...\", \"style\": \"...\", \"characters\": \"...\", \"frames\": [{\"title\": \"...\", \"prompt\": \"...\"}]}.",
        ],
        "look" => vec![
            "You extract the reusable visual style from an image prompt so it can be applied to other subjects.",
            "Keep only the look: medium, rendering technique, color palette, lighting, texture, lens or framing style, mood. Remove the subject, objects, places, story and any text to render.",
            "Give \"style\" as one comma-separated phrase of 15-40 words in English, and a short \"name\" (2-4 words) for it.",
            "Return ONLY a JSON object like {\"name\": \"...\", \"style\": \"...\"}, nothing else.",
        ],
        "style_mix" => vec![
            "You blend saved visual styles for text-to-image prompts into ONE new coherent style.",
            "Each input style has a weight in percent: higher weight means more of that look. Combine medium, palette, lighting, texture and mood into a single consistent look (no contradictions, no \"and also\"). Keep hex colors where given.",
            "\"style\": one comma-separated phrase of 25-70 words in English. \"name\": 2-4 words, Title Case. \"tags\": 3-6 lowercase words.",
            "Return ONLY a JSON object like {\"name\": \"...\", \"style\": \"...\", \"tags\": [\"...\"]}, nothing else.",
        ],
        "style_suggest" => vec![
            "You suggest visual styles for an image prompt. Suggest exactly 6 clearly different styles that would suit the subject and goal (for example one photographic, one illustrated, one graphic, one painterly, one 3D, one unexpected).",
            "For each: \"name\" (2-4 words, Title Case), \"style\" (a comma-separated phrase of 20-50 words in English describing only the look: medium, palette, lighting, texture, mood; no subject), \"why\" (one short sentence: why it fits this prompt), \"tags\" (3-5 lowercase words).",
            "Return ONLY a JSON array of 6 objects with those keys, nothing else.",
        ],
        "remix" => vec![
            "You plan 4 controlled variations of an existing image for an image-editing model that receives the original image as a reference.",
            "Make exactly 4 variations, each changing ONE thing and keeping the subject, identity and composition: 1) lighting, 2) camera angle, 3) time of day or season, 4) color palette.",
            "For each give \"axis\" (one of: lighting, angle, time, palette), \"change\" (a short label, 2-6 words, e.g. \"golden hour backlight\") and \"prompt\": the full original prompt rewritten with only that change applied.",
            KEEP_TOKENS,
            "Return ONLY a JSON array of 4 objects with keys \"axis\", \"change\", \"prompt\", nothing else.",
        ],
        _ => Vec::new(),
    };
    lines.join("\n")
}

// --- user messages ----------------------------------------------------------

/// The user message of an assist action. (`ASSIST_ACTIONS[action].user(prompt, extra)`)
pub(crate) fn user(action: &str, prompt: &str, extra: &Extra) -> String {
    let empty = Value::Object(Map::new());
    // `extra.options ?? {}`
    let o = coalesce(extra.options(), Some(&empty));
    match action {
        "enhance" => join_nonempty(&[context_block(extra.options(), true), format!("Image prompt to improve:\n{prompt}")], "\n\n"),
        "translate" => format!("Prompt to translate:\n{prompt}"),
        "variations" => format!("Base prompt:\n{prompt}"),
        "surprise" => {
            let ingredients = get(o, "ingredients");
            let pairs: Vec<(String, Option<&Value>)> = match ingredients {
                Some(Value::Object(map)) => js::entries(map).into_iter().map(|(k, v)| (k.clone(), Some(v))).collect(),
                Some(Value::Array(items)) => items.iter().enumerate().map(|(i, v)| (i.to_string(), Some(v))).collect(),
                _ => Vec::new(),
            };
            let pairs: Vec<(String, String)> = pairs
                .into_iter()
                .map(|(k, v)| (str_of(Some(&Value::String(k)), 20), str_of(v, 200)))
                .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                .take(8)
                .collect();
            let theme = if prompt.is_empty() { String::new() } else { format!("Theme (must be kept):\n{prompt}") };
            let list = if pairs.is_empty() {
                "No ingredients: pick something unexpected.".to_string()
            } else {
                format!("Ingredients:\n{}", pairs.iter().map(|(k, v)| format!("- {k}: {v}")).collect::<Vec<_>>().join("\n"))
            };
            join_nonempty(&[theme, list, taste_line(get(o, "taste")), context_block(o, false)], "\n\n")
        }
        "ideas" => {
            let like = get(o, "like").filter(|v| is_object(Some(v)));
            let like_text = match like {
                Some(like) => format!(
                    "Write 4 close siblings of this take instead of the 4 angles. Keep its subject and spirit; each sibling changes ONE thing (framing, light, palette, moment) and its \"angle\" names that change in 1-3 words:\nTitle: {}\nPrompt: {}",
                    str_of(get(Some(like), "title"), 80),
                    str_of(get(Some(like), "prompt"), 1500)
                ),
                None => String::new(),
            };
            join_nonempty(
                &[
                    format!("Idea:\n{prompt}"),
                    like_text,
                    avoid_line(get(o, "avoid"), "Already shown, so do something different from"),
                    context_block(o, true),
                ],
                "\n\n",
            )
        }
        "tag" | "look" | "style_suggest" => format!("Prompt:\n{prompt}"),
        "fix" => {
            let error = extra.error.as_deref().filter(|e| !e.is_empty());
            let complaint = extra.complaint.as_deref().filter(|c| !c.is_empty());
            join_nonempty(
                &[
                    format!("Prompt:\n{prompt}"),
                    error.map(|e| format!("Error from the image service:\n{}", slice16(e, 2000))).unwrap_or_default(),
                    complaint.map(|c| format!("What the person says is wrong:\n{c}")).unwrap_or_default(),
                    if error.is_none() && complaint.is_none() {
                        "The person did not say what is wrong. Suggest the most likely improvement.".to_string()
                    } else {
                        String::new()
                    },
                ],
                "\n\n",
            )
        }
        "storyboard" => {
            format!("Number of frames: {}\n\nDescription:\n{prompt}", num_to_string(extra.frames.unwrap_or(4.0)))
        }
        "style_mix" => {
            let styles = array(get(extra.options(), "styles"));
            let lines: Vec<String> = styles
                .iter()
                .map(|s| {
                    let s = Some(s);
                    format!(
                        "- {}% {}: {}",
                        num_to_string(js::round(or_number(to_number(get(s, "weight")), 0.0))),
                        str_of(get(s, "name"), 60),
                        str_of(get(s, "text"), INF)
                    )
                })
                .collect();
            format!("Styles to blend:\n{}", lines.join("\n"))
        }
        "remix" => format!("Original prompt:\n{prompt}"),
        _ => String::new(),
    }
}

// --- answer helpers ---------------------------------------------------------

/// First JSON value of the given kind (`'['` or `'{'`) in a model answer. (`parseJsonAnswer`)
pub(crate) fn parse_json_answer(text: &str, open: char) -> Option<Value> {
    let stripped = js::strip_fences(text, true);
    let raw = trim(&stripped);
    let close = if open == '[' { ']' } else { '}' };
    let start = raw.find(open)?;
    let end = raw.rfind(close)?;
    if end <= start {
        return None;
    }
    js::json_parse(&raw[start..=end])
}

static PROMPT_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    // ASCII-only case folding, like JS's /i without the u flag.
    let ci = |word: &str| -> String {
        word.chars()
            .map(|c| if c.is_ascii_alphabetic() { format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()) } else { c.to_string() })
            .collect()
    };
    let pattern = format!(
        "^(?:{}|{}|{}|{}(?:'{}|{})[^:\n]*){WS_CLASS}*:{WS_CLASS}*",
        ci("prompt"),
        ci("enhanced prompt"),
        ci("translation"),
        ci("here"),
        ci("s"),
        ci(" is"),
    );
    Regex::new(&pattern).expect("prompt label pattern")
});

/// Strip wrappers models sometimes add despite instructions. (`cleanPrompt`)
pub(crate) fn clean_prompt(text: &str) -> String {
    let out = trim(text);
    let stripped = js::strip_fences(out, false);
    let out = trim(&stripped);
    let out = match PROMPT_LABEL.find(out) {
        Some(m) => trim(&out[m.end()..]),
        None => out,
    };
    let mut chars = out.chars();
    let first = chars.next();
    let last = chars.next_back();
    if let (Some(first), Some(last)) = (first, last) {
        if matches!(first, '"' | '“' | '\'') && matches!(last, '"' | '”' | '\'') {
            let inner = &out[first.len_utf8()..out.len() - last.len_utf8()];
            return trim(inner).to_string();
        }
    }
    out.to_string()
}

/// `cleanPrompt(String(value ?? ''))` for any JS value.
fn clean_value(value: Option<&Value>) -> String {
    clean_prompt(&js::to_js_string_or_empty(value))
}

/// A prompt that may keep line breaks (Director briefs). (`multiline`)
fn multiline(text: &str) -> String {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            let mut in_run = false;
            for c in line.chars() {
                if c == ' ' || c == '\t' {
                    if !in_run {
                        out.push(' ');
                    }
                    in_run = true;
                } else {
                    out.push(c);
                    in_run = false;
                }
            }
            trim(&out).to_string()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn starts_with_bracket(text: &str) -> bool {
    text.starts_with('[') || text.starts_with('{')
}

/// `s.replace(/[."']+$/g, '')`.
fn strip_trailing_quotes(s: &str) -> String {
    s.trim_end_matches(['.', '"', '\'']).to_string()
}

/// `[...new Set(items)]`.
pub(crate) fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

/// `tagList(value)`: up to 6 unique lowercase tags.
fn tag_list(value: Option<&Value>) -> Vec<String> {
    dedupe(array(value).iter().map(|t| str_of(Some(t), 24).to_lowercase()).filter(|t| !t.is_empty())).into_iter().take(6).collect()
}

// --- parsers ----------------------------------------------------------------

/// Normalize an Enhance answer to `{ text, kind, changes, level }`. (`parseEnhance`)
pub(crate) fn parse_enhance(answer: &str, level: Option<&Value>) -> Option<Value> {
    let value = parse_json_answer(answer, '{');
    let lvl = enhance_level(level);
    if let Some(prompt) = as_str(get(value.as_ref(), "prompt")) {
        let text = if lvl == "director" { multiline(&clean_prompt(prompt)) } else { clean_prompt(&str_of(Some(&Value::String(prompt.into())), INF)) };
        if text.is_empty() {
            return None;
        }
        let kind = to_js_string(get(value.as_ref(), "kind")).to_lowercase();
        let kind = if ENHANCE_KINDS.contains(&kind.as_str()) { kind } else { "scene".into() };
        let changes: Vec<String> =
            array(get(value.as_ref(), "changes")).iter().map(|c| str_of(Some(c), 80)).filter(|c| !c.is_empty()).take(6).collect();
        return Some(json!({ "text": text, "kind": kind, "changes": changes, "level": lvl }));
    }
    let text = clean_prompt(answer);
    (!text.is_empty() && !starts_with_bracket(&text)).then(|| json!({ "text": text, "kind": "scene", "changes": [], "level": lvl }))
}

/// Normalize a Surprise answer to `{ text, title, hook }`. (`parseSurprise`)
pub(crate) fn parse_surprise(answer: &str) -> Option<Value> {
    let value = parse_json_answer(answer, '{');
    let v = value.as_ref();
    if as_str(get(v, "prompt")).is_some() {
        let text = clean_prompt(&str_of(get(v, "prompt"), INF));
        return (!text.is_empty()).then(|| {
            json!({ "text": text, "title": strip_trailing_quotes(&str_of(get(v, "title"), 60)), "hook": str_of(get(v, "hook"), 200) })
        });
    }
    let text = clean_prompt(answer);
    (!text.is_empty() && !starts_with_bracket(&text)).then(|| json!({ "text": text, "title": "", "hook": "" }))
}

/// Hex colors of an idea: normalized, unique, at most 5.
fn palette(value: Option<&Value>) -> Vec<String> {
    let colors = array(value).iter().map(|c| trim(&js::to_js_string_or_empty(Some(c))).to_lowercase()).map(|c| {
        let b = c.as_bytes();
        if b.len() == 4 && b[0] == b'#' && b[1..].iter().all(|x| x.is_ascii_hexdigit() && !x.is_ascii_uppercase()) {
            let (r, g, bl) = (b[1] as char, b[2] as char, b[3] as char);
            format!("#{r}{r}{g}{g}{bl}{bl}")
        } else {
            c
        }
    });
    dedupe(colors.filter(|c| is_hex6(c))).into_iter().take(5).collect()
}

/// `/^#[0-9a-f]{6}$/i`.
pub(crate) fn is_hex6(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(u8::is_ascii_hexdigit)
}

/// Normalize the ideas answer: up to 4 ideas. (`parseIdeas`)
pub(crate) fn parse_ideas(text: &str) -> Vec<Value> {
    let Some(Value::Array(list)) = parse_json_answer(text, '[') else { return Vec::new() };
    list.iter()
        .map(|item| {
            let item = Some(item);
            json!({
                "angle": str_of(get(item, "angle"), 30),
                "palette": palette(get(item, "palette")),
                "title": str_of(get(item, "title"), 60),
                "subject": str_of(get(item, "subject"), 200),
                "style": str_of(get(item, "style"), 200),
                "lighting": str_of(get(item, "lighting"), 200),
                "camera": str_of(get(item, "camera"), 200),
                "prompt": clean_prompt(&str_of(get(item, "prompt"), INF)),
            })
        })
        .filter(|idea| len16(idea["prompt"].as_str().unwrap_or("")) > 10)
        .take(4)
        .collect()
}

/// Normalize the tag answer to `{ title, tags }`. (`parseTags`)
pub(crate) fn parse_tags(text: &str) -> Option<Value> {
    let value = parse_json_answer(text, '{');
    let v = value.as_ref();
    let title = strip_trailing_quotes(&str_of(get(v, "title"), 48));
    let tags = tag_list(get(v, "tags"));
    (!title.is_empty()).then(|| json!({ "title": title, "tags": tags }))
}

static LIST_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{WS_CLASS}*(?:[0-9]+[.)]|[-*•]){WS_CLASS}*")).expect("list marker pattern"));

/// Parse the variations answer: a JSON array, or a numbered list as a fallback. (`parseVariations`)
pub(crate) fn parse_variations(text: &str) -> Vec<String> {
    let stripped = js::strip_fences(text, false);
    let raw = trim(&stripped);
    if let (Some(start), Some(end)) = (raw.find('['), raw.rfind(']')) {
        if end > start {
            if let Some(Value::Array(list)) = js::json_parse(&raw[start..=end]) {
                let items: Vec<String> = list
                    .iter()
                    .map(|item| match item {
                        Value::String(s) => clean_prompt(s),
                        other => clean_value(get(Some(other), "prompt")),
                    })
                    .filter(|item| !item.is_empty())
                    .collect();
                if !items.is_empty() {
                    return items.into_iter().take(5).collect();
                }
            }
        }
    }
    raw.split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let rest = LIST_MARKER.find(line).map_or(line, |m| &line[m.end()..]);
            clean_prompt(rest)
        })
        .filter(|line| len16(line) > 15)
        .take(5)
        .collect()
}

/// Normalize a storyboard answer. (`parseStoryboard`)
pub(crate) fn parse_storyboard(text: &str, max_frames: f64) -> Option<Value> {
    let value = parse_json_answer(text, '{');
    let v = value.as_ref();
    let frames: Vec<Value> = match get(v, "frames") {
        Some(Value::Array(list)) => {
            let frames: Vec<Value> = list
                .iter()
                .map(|frame| {
                    let frame = Some(frame);
                    json!({ "title": str_of(get(frame, "title"), 60), "prompt": clean_prompt(&str_of(get(frame, "prompt"), INF)) })
                })
                .filter(|frame| len16(frame["prompt"].as_str().unwrap_or("")) > 10)
                .collect();
            let keep = js::slice_count(frames.len(), max_frames);
            frames.into_iter().take(keep).collect()
        }
        _ => Vec::new(),
    };
    if frames.is_empty() {
        return None;
    }
    let title = str_of(get(v, "title"), 80);
    Some(json!({
        "title": if title.is_empty() { "Storyboard".to_string() } else { title },
        "style": str_of(get(v, "style"), 600),
        "characters": str_of(get(v, "characters"), 800),
        "frames": frames,
    }))
}

/// Normalize a remix answer: up to 4 `{ axis, change, prompt }`. (`parseRemix`)
pub(crate) fn parse_remix(text: &str) -> Vec<Value> {
    let Some(Value::Array(list)) = parse_json_answer(text, '[') else { return Vec::new() };
    list.iter()
        .map(|item| {
            let item = Some(item);
            json!({
                "axis": str_of(get(item, "axis"), 20).to_lowercase(),
                "change": str_of(get(item, "change"), 80),
                "prompt": clean_prompt(&str_of(get(item, "prompt"), INF)),
            })
        })
        .filter(|item| !item["change"].as_str().unwrap_or("").is_empty() && len16(item["prompt"].as_str().unwrap_or("")) > 10)
        .take(4)
        .collect()
}

/// `fix`: `{ explanation, text }` or `None` when there is no corrected prompt.
pub(crate) fn parse_fix(text: &str) -> Option<Value> {
    let value = parse_json_answer(text, '{');
    let v = value.as_ref();
    let fixed = clean_prompt(&str_of(get(v, "prompt"), INF));
    (!fixed.is_empty()).then(|| json!({ "explanation": str_of(get(v, "explanation"), 800), "text": fixed }))
}

/// `style_mix`: `{ name, style, tags }`.
pub(crate) fn parse_style_mix(text: &str) -> Option<Value> {
    let value = parse_json_answer(text, '{');
    let v = value.as_ref();
    let style = clean_prompt(&str_of(get(v, "style"), 2000));
    if style.is_empty() {
        return None;
    }
    let name = str_of(get(v, "name"), 40);
    Some(json!({ "name": if name.is_empty() { "Blended style".to_string() } else { name }, "style": style, "tags": tag_list(get(v, "tags")) }))
}

/// `style_suggest`: up to 6 `{ name, style, why, tags }`.
pub(crate) fn parse_style_suggest(text: &str) -> Vec<Value> {
    let value = parse_json_answer(text, '[').or_else(|| parse_json_answer(text, '{').and_then(|v| v.get("styles").cloned()));
    array(value.as_ref())
        .iter()
        .map(|s| {
            let s = Some(s);
            json!({
                "name": str_of(get(s, "name"), 40),
                "style": clean_prompt(&str_of(get(s, "style"), 1200)),
                "why": str_of(get(s, "why"), 300),
                "tags": tag_list(get(s, "tags")),
            })
        })
        .filter(|s| !s["name"].as_str().unwrap_or("").is_empty() && len16(s["style"].as_str().unwrap_or("")) > 10)
        .take(6)
        .collect()
}

/// `look`: `{ name, style }`.
pub(crate) fn parse_look(text: &str) -> Option<Value> {
    let value = parse_json_answer(text, '{');
    let v = value.as_ref();
    let style = clean_prompt(&str_of(get(v, "style"), 600));
    if style.is_empty() {
        return None;
    }
    let name = str_of(get(v, "name"), 40);
    Some(json!({ "name": if name.is_empty() { "My look".to_string() } else { name }, "style": style }))
}

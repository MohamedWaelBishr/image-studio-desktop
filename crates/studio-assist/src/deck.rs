//! Port of the plugin's `lib/deck.js` (Slides): the 11 deck actions
//! (deck_outline, deck_rewrite, slide_insert, deck_continue, deck_critique,
//! deck_retarget, deck_translate, deck_notes, deck_worksheet, slide_steps,
//! deck_enhance), their prompts and answer parsers, and `liftMath`.

use crate::assist::{is_hex6, join_nonempty};
use crate::js::{
    self, array, as_str, coalesce, get, is_nullish, is_object, len16, num_to_string, or_number, remove_ws, round, str_of,
    to_js_string, to_js_string_or_empty, to_number, trim, truthy, INF, WS_CLASS,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

pub(crate) const LAYOUT_TYPES: [&str; 19] = [
    "cover", "agenda", "section", "split-stat", "big-number", "text-image", "full-image", "stat-columns", "chart", "table",
    "comparison", "two-cards", "matrix", "process", "team", "timeline", "quote", "bullets", "closing",
];

/// What each layout is for, so the model picks the right one.
const LAYOUT_GUIDE: [&str; 19] = [
    "cover: title slide",
    "agenda: numbered list of the sections ahead",
    "section: divider that opens a new part (big number or short title)",
    "split-stat: text on one side, one big stat on the other",
    "big-number: one huge number or word with a one-line caption",
    "text-image: text beside an illustration or photo",
    "full-image: full-bleed picture with a short overlaid headline",
    "stat-columns: 3-4 key figures side by side",
    "chart: one chart (bar, line, pie, area) with its data",
    "table: a small table (at most 4 columns x 5 rows)",
    "comparison: two options side by side (before/after, us/them, plan A/B)",
    "two-cards: two content cards",
    "matrix: 2x2 grid of quadrants",
    "process: 3-5 numbered steps with arrows",
    "team: people cards (illustrated avatars, never real photos)",
    "timeline: milestones on a line",
    "quote: one quote or testimonial",
    "bullets: headline and 3-5 bullets",
    "closing: final slide (thanks, call to action, contact)",
];

pub(crate) const MAX_SLIDES: f64 = 20.0;
const STYLE_ASPECTS: [&str; 4] = ["background", "palette", "typography", "shapes"];

fn theme_text(theme: &str) -> Option<&'static str> {
    Some(match theme {
        "auto" => "Choose the look from the description (its colors, mood and audience).",
        "midnight" => "Midnight theme: deep navy or near-black backgrounds, light text, one warm accent color, soft glows.",
        "paper" => "Paper theme: warm off-white paper backgrounds, dark ink text, muted earthy accents (sage, terracotta), editorial feel.",
        "bold" => "Bold theme: vivid pink-to-violet gradients, white text, big playful shapes, high energy.",
        "corporate" => "Corporate theme: clean white backgrounds, deep blue headings, one teal accent, thin rules and simple flat icons, generous whitespace, trustworthy and sober.",
        "minimal" => "Minimal theme: pure white or very light gray backgrounds, black text, a single black or red accent, large type, lots of empty space, no decoration beyond thin lines.",
        "neon" => "Neon theme: near-black backgrounds, electric cyan and magenta accents with soft neon glow, thin grid lines, futuristic tech feel.",
        "pastel" => "Pastel theme: soft cream backgrounds, pastel peach, mint and lavender blobs, rounded friendly shapes, dark plum text, warm and approachable.",
        "forest" => "Forest theme: deep green backgrounds, cream text, sage and moss accents, organic leaf and wave shapes, calm natural feel.",
        "luxe" => "Luxe theme: matte black backgrounds, champagne gold accents, elegant serif headings with thin sans body text, fine gold lines, premium feel.",
        _ => return None,
    })
}

/// Proven story structures; the model adapts them to the slide count.
fn storyline_text(storyline: &str) -> Option<&'static str> {
    Some(match storyline {
        "pitch" => "Investor pitch: Cover, Problem, Solution, Product, Market size, Business model, Traction, Competition, Team, The ask, Closing.",
        "lesson" => "Lesson: Cover, Learning goals, Warm-up question, Key idea, Worked example(s), Common mistakes, Practice, Recap, Exit ticket.",
        "qbr" => "Quarterly business review: Cover, Agenda, Highlights, KPIs vs target, Wins, Misses and why, Customer insights, Risks, Next quarter priorities, Asks.",
        "launch" => "Product launch: Cover, The moment (why now), The problem, Introducing the product, Key features, How it works, Who it is for, Pricing and availability, Launch plan, Closing.",
        "update" => "Project status update: Cover, Summary (on track or not), Progress since last update, Milestones timeline, Metrics, Risks and blockers, Decisions needed, Next steps.",
        "training" => "Training workshop: Cover, Agenda, Why this matters, Concept 1, Concept 2, Step-by-step process, Do and do not, Exercise, Recap, Resources.",
        "talk" => "Conference talk: Cover, Hook (a story or surprising fact), The big idea, Three supporting points with evidence, The turn (what changes), Takeaways, Closing.",
        "proposal" => "Sales proposal: Cover, Your situation, Goals, Our approach, Deliverables, Timeline, Proof (case or testimonial), Pricing options, Why us, Next steps.",
        "case" => "Case study: Cover, Client and context, Challenge, Approach, Solution, Results in numbers, Client quote, Lessons, Closing.",
        "report" => "Research or report summary: Cover, Key findings at a glance, Background, Method, Finding 1, Finding 2, Finding 3, Implications, Recommendations, Closing.",
        _ => return None,
    })
}

fn density_text(density: &str) -> Option<&'static str> {
    Some(match density {
        "minimal" => "Text density MINIMAL: headlines under 6 words, at most 3 bullets of under 6 words, prefer one big visual or number per slide.",
        "balanced" => "Keep on-slide text short: headlines under 8 words, at most 5 bullets of under 10 words.",
        "detailed" => "Text density DETAILED (for decks read without a presenter): headlines under 10 words, a one-line subhead, up to 6 bullets of under 16 words, short captions on charts and visuals.",
        _ => return None,
    })
}

/// Text from a string, list or object (models sometimes structure on-slide text). (`flat`)
pub(crate) fn flat(value: Option<&Value>, max: usize) -> String {
    fn walk(value: &Value) -> String {
        match value {
            Value::String(s) => trim(s).to_string(),
            Value::Number(_) => trim(&to_js_string(Some(value))).to_string(),
            Value::Array(items) => items.iter().map(walk).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"),
            Value::Object(map) => js::entries(map)
                .into_iter()
                .filter_map(|(k, x)| {
                    let t = walk(x);
                    (!t.is_empty()).then(|| format!("{}: {t}", k.replace('_', " ")))
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }
    let text = value.map(walk).unwrap_or_default();
    // .replace(/[ \t]+/g, ' ').replace(/\n{3,}/g, '\n\n')
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    let mut space_run = false;
    for c in text.chars() {
        if c == ' ' || c == '\t' {
            if !space_run {
                out.push(' ');
            }
            space_run = true;
            blank_run = 0;
            continue;
        }
        space_run = false;
        if c == '\n' {
            blank_run += 1;
            if blank_run <= 2 {
                out.push('\n');
            }
            continue;
        }
        blank_run = 0;
        out.push(c);
    }
    js::slice16(trim(&out), max).into_owned()
}

/// `hex(value)`: a trimmed lowercase `#rrggbb`, or `''`.
pub(crate) fn hex(value: Option<&Value>) -> String {
    match as_str(value) {
        Some(s) if is_hex6(trim(s)) => trim(s).to_lowercase(),
        _ => String::new(),
    }
}

/// Options from the app, clamped. (`deckOptions`)
#[derive(Debug, Clone)]
pub(crate) struct DeckOptions {
    pub count: f64,
    pub aspect: &'static str,
    pub theme: String,
    pub consistent: bool,
    pub locks: Vec<&'static str>,
    pub style: String,
    pub storyline: String,
    pub density: String,
    pub audience: String,
    pub tone: String,
    pub language: String,
}

/// `Object.hasOwn(table, value) ? value : fallback` (the property key is `String(value)`).
fn own_key(value: Option<&Value>, known: impl Fn(&str) -> bool, fallback: &str) -> String {
    let key = to_js_string(value);
    if known(&key) {
        key
    } else {
        fallback.to_string()
    }
}

pub(crate) fn deck_options(raw: Option<&Value>) -> DeckOptions {
    let count = js::min(MAX_SLIDES, js::max(1.0, round(or_number(to_number(get(raw, "count")), MAX_SLIDES))));
    let aspect = match as_str(get(raw, "aspect")) {
        Some("4:3") => "4:3",
        Some("1:1") => "1:1",
        Some("9:16") => "9:16",
        _ => "16:9",
    };
    let locks_value = get(raw, "locks");
    let locks = STYLE_ASPECTS
        .iter()
        .copied()
        .filter(|aspect| !truthy(locks_value) || get(locks_value, aspect) != Some(&Value::Bool(false)))
        .collect();
    DeckOptions {
        count,
        aspect,
        theme: own_key(get(raw, "theme"), |k| theme_text(k).is_some(), "auto"),
        consistent: get(raw, "consistent") != Some(&Value::Bool(false)),
        locks,
        style: as_str(get(raw, "style")).map(|s| trim(s).to_string()).unwrap_or_default(),
        storyline: own_key(get(raw, "storyline"), |k| storyline_text(k).is_some(), ""),
        density: own_key(get(raw, "density"), |k| density_text(k).is_some(), "balanced"),
        audience: str_of(get(raw, "audience"), 160),
        tone: str_of(get(raw, "tone"), 80),
        language: str_of(get(raw, "language"), 40),
    }
}

impl DeckOptions {
    /// The options as the JSON object `deckOptions` returns (golden tests).
    #[cfg(test)]
    pub(crate) fn to_value(&self) -> Value {
        json!({
            "count": js::number_value(self.count), "aspect": self.aspect, "theme": self.theme, "consistent": self.consistent,
            "locks": self.locks, "style": self.style, "storyline": self.storyline, "density": self.density,
            "audience": self.audience, "tone": self.tone, "language": self.language,
        })
    }
}

/// Audience, tone, density and language lines shared by the prompts that write slides. (`voiceBlock`)
fn voice_block(options: &DeckOptions) -> Vec<String> {
    let mut lines = Vec::new();
    if !options.audience.is_empty() {
        lines.push(format!("Audience: {}. Pitch the depth, words and examples to them.", options.audience));
    }
    if !options.tone.is_empty() {
        lines.push(format!("Tone: {}.", options.tone));
    }
    lines.push(density_text(&options.density).or_else(|| density_text("balanced")).unwrap_or_default().to_string());
    lines
}

fn language_rule(options: &DeckOptions, fallback: &str) -> String {
    if options.language.is_empty() {
        fallback.to_string()
    } else {
        format!("Write all on-slide text (title and content) in {}; everything else in English.", options.language)
    }
}

fn slide_fields() -> String {
    let fields = [
        "\"kind\": slide role in 1-2 words (Cover, Problem, Solution, Market, Traction, Team, Roadmap, The ask, Agenda, Summary...)".to_string(),
        "\"title\": the slide headline as it will appear (max 8 words)".to_string(),
        format!("\"layout_type\": one of {} ({})", LAYOUT_TYPES.join(", "), LAYOUT_GUIDE.join("; ")),
        "\"layout_tag\": 2-4 word label of the layout (e.g. \"Split · stat right\", \"3 stat columns\", \"Full-width chart\")".to_string(),
        "\"summary\": 1-2 sentences describing the slide for a reviewer".to_string(),
        "\"layout\": where every element sits (columns, proportions, alignment, spacing)".to_string(),
        "\"content\": ONE string with every word of on-slide text, exactly as it must be rendered (label each part, e.g. \"Headline: ... / Subhead: ... / Bullets: ...\"), with numbers; keep it short and presentation-grade".to_string(),
        "\"visual\": illustrations, charts (with their data), icons, photos or shapes and how they look".to_string(),
        "\"math\": a list of every equation, expression, fraction or calculation shown on the slide, one per item, in plain linear notation (3/4 + 1/8 = 7/8, x^2 - 5x + 6 = 0, sqrt(16) = 4, (x+1)/(x-2), 2 3/4 for a mixed number, 3 * 4 for times); [] when the slide has no math".to_string(),
    ];
    fields.join("; ")
}

/// Rules for decks with math (lessons, worked examples, practice).
const MATH_RULES: [&str; 7] = [
    "Math: every equation, fraction or calculation goes in the slide's \"math\" list; in \"content\" write [Eq 1], [Eq 2] ... exactly where each one appears (e.g. \"Example: [Eq 1] / Answer: [Eq 2]\"). Never write math in \"content\" itself: no fractions like 1/2, no equations, no powers there, only the [Eq n] markers.",
    "A calculation question shows only the question: its expression ends with \"= ?\" (e.g. 1/2 + 1/4 = ?), and the answer is a separate expression placed where the lesson reveals it (an \"Answer:\" line or a later slide). An equation to solve stays a real equation (x^2 - 5x + 6 = 0) with \"Solve:\" in the text; its solution is a separate expression.",
    "Headlines may name the topic in words; put a specific equation on the slide as an [Eq n], not in the headline.",
    "Keep math short and clear for an image model: at most 3 expressions per slide, each under about 25 characters; split long working into one step per expression or across slides. Prefer small friendly numbers.",
    "Check every calculation twice before writing it: the math must be correct, and answers must match the question.",
    "Use plain linear notation only (no LaTeX, no Unicode superscripts): a/b for fractions, ^ for powers, sqrt() for roots, * for times, -, +, =, <=, >=. Use parentheses whenever a numerator or denominator has more than one term.",
    "Calculus in the same linear notation: derivatives d/dx(x^3) = 3x^2 or dy/dx, integrals int x^2 dx or int_0^1 x^2 dx (limits as _lower ^upper, always end with dx), limits lim_(x->0) sin(x)/x = 1, sums sum_(i=1)^n i.",
];

fn style_block(options: &DeckOptions) -> String {
    if !options.consistent {
        return [
            "Consistent Style is OFF: give every slide its own \"style\" (background, palette, typography, shapes; 30-60 words), \"background_hex\" and \"palette\" (3-5 hex colors). Slides may look different but must still feel like one deck.",
            "Still fill the deck-level \"style\" with the overall direction.",
        ]
        .join("\n");
    }
    let locked = if options.locks.is_empty() { "nothing".to_string() } else { options.locks.join(", ") };
    let free: Vec<&str> = STYLE_ASPECTS.iter().copied().filter(|a| !options.locks.contains(a)).collect();
    [
        format!("Consistent Style is ON: these style aspects are locked and identical on every slide: {locked}. Only layout and content change from slide to slide."),
        if free.is_empty() {
            "Do not add per-slide style fields.".to_string()
        } else {
            format!("These aspects may vary per slide, so describe them in each slide's \"style\" field: {}.", free.join(", "))
        },
    ]
    .join("\n")
}

/// `targetCount(value)`: a slide count 1..20, or 0 for "choose".
fn target_count(value: Option<&Value>) -> f64 {
    let n = round(to_number(value));
    if n.is_finite() && n > 0.0 {
        n.min(20.0)
    } else {
        0.0
    }
}

/// The deck as text for the model: title, description and every slide with its reference. (`deckListing`)
fn deck_listing(extra: Option<&Value>, description: Option<&Value>, full: bool) -> String {
    let empty = Value::Object(Map::new());
    let deck = coalesce(get(extra, "deck"), Some(&empty));
    let lines: Vec<String> = array(get(deck, "slides"))
        .iter()
        .map(|s| {
            let s = Some(s);
            let head = format!(
                "{}. {}: {} ({})",
                str_of(get(s, "ref"), 8),
                str_of(get(s, "kind"), 40),
                str_of(get(s, "title"), 200),
                str_of(get(s, "layout_type"), 20)
            );
            let mut body = vec![format!("Summary: {}", flat(get(s, "summary"), INF)), format!("On-slide text: {}", flat(get(s, "content"), INF))];
            let math = math_list(get(s, "math"));
            if !math.is_empty() {
                body.push(format!("Math: {}", math.iter().enumerate().map(|(i, m)| format!("[Eq {}] {m}", i + 1)).collect::<Vec<_>>().join("; ")));
            }
            if full {
                body.push(format!("Layout: {}", flat(get(s, "layout"), INF)));
                body.push(format!("Visual: {}", flat(get(s, "visual"), INF)));
            }
            std::iter::once(head).chain(body.into_iter().map(|b| format!("   {b}"))).collect::<Vec<_>>().join("\n")
        })
        .collect();
    let description = if truthy(description) { format!("Original description:\n{}", trim(&to_js_string(description))) } else { String::new() };
    join_nonempty(&[format!("Deck: {}", str_of(get(deck, "title"), 200)), description, format!("Slides:\n{}", lines.join("\n"))], "\n\n")
}

/// `WS_COUNT(v, d)`: 0..6, NaN when `v` is not a number (as in the plugin).
fn ws_count(value: Option<&Value>, default: f64) -> f64 {
    let n = if is_nullish(value) { default } else { to_number(value) };
    js::min(6.0, js::max(0.0, round(n)))
}

/// System prompt of a deck action. `options` is `deckOptions(raw)`, `raw` the app's `options` object.
pub(crate) fn system(action: &str, options: &DeckOptions, raw: Option<&Value>) -> String {
    let fields = slide_fields();
    let mut lines: Vec<String> = Vec::new();
    let mut push = |line: &str| lines.push(line.to_string());
    match action {
        "deck_outline" => {
            push("You are a presentation designer. You write a slide-by-slide brief for a deck; an image model will later render each slide as one finished image from its brief alone.");
            push(&format!("Write exactly {} slides for a {} deck, in a sensible story order.", num_to_string(options.count), options.aspect));
            if let Some(story) = storyline_text(&options.storyline) {
                push(&format!(
                    "Follow this proven structure, merging or skipping parts to fit exactly {} slides (always keep the cover and a strong ending): {story}",
                    num_to_string(options.count)
                ));
            }
            for line in voice_block(options) {
                push(&line);
            }
            if options.style.is_empty() {
                push(theme_text(&options.theme).unwrap_or_default());
            } else {
                push(&format!(
                    "The user picked this visual style from their library: base the deck style on it and keep its colors, medium, typography and shapes: {}",
                    options.style
                ));
            }
            push(&style_block(options));
            push("Deck-level \"style\" object: \"name\" (2-4 words), \"background\" (2-4 words, e.g. \"Navy gradient\"), \"background_hex\", \"palette\" (3-5 hex colors, darkest first), \"typography\" (heading / body font feel, e.g. \"Sora Bold / Inter\"), \"shapes\" (2-4 words, e.g. \"Amber glow orbs\"), \"description\" (40-80 words that an image model can follow: background, colors with hex, type style, recurring shapes, lighting, finish).");
            push(&format!("Each slide object has: {fields}."));
            for rule in MATH_RULES {
                push(rule);
            }
            push("Vary layouts across slides: do not use the same layout_type on two slides in a row, and use at least 5 different layouts in decks of 6 slides or more. No real people photos, no real logos or brands other than the user's own product name.");
            push(&language_rule(options, "Write in the language of the description for on-slide text; everything else in English."));
            push("If the description is a long document (notes, a report, a web page), build the story from it: use its real facts, names and numbers, keep its key points, and never invent figures it does not contain.");
            push("Return ONLY a JSON object: {\"title\": \"...\", \"style\": {...}, \"slides\": [{...}]}.");
            // `.filter(Boolean)`
            lines.retain(|line| !line.is_empty());
        }
        "deck_rewrite" => {
            let deck = get(raw, "deck");
            push("You are a presentation designer revising ONE slide brief of a deck. An image model renders the slide from the brief alone.");
            push(&format!("Deck: {}. Style: {}", str_of(get(deck, "title"), 120), str_of(get(deck, "style"), INF)));
            push(&format!(
                "Other slides, in order: {}",
                array(get(deck, "titles")).iter().map(|t| str_of(Some(t), 80)).collect::<Vec<_>>().join(" | ")
            ));
            push(if options.consistent {
                "The deck style is locked: do not change background, palette, typography or shapes; change only layout and content as asked."
            } else {
                "The slide may have its own style; keep it coherent with the deck."
            });
            push("Apply the requested change and keep everything else. Return the full slide as ONE JSON object with the same keys as the current slide.");
            for line in voice_block(options) {
                push(&line);
            }
            push(&format!("Keys: {fields}{}.", if options.consistent { "" } else { "; \"style\", \"background_hex\", \"palette\"" }));
            for rule in MATH_RULES {
                push(rule);
            }
            push("Return ONLY the JSON object.");
        }
        "slide_insert" => {
            let deck = get(raw, "deck");
            let slides = array(get(deck, "slides")).len() as f64;
            let after = js::min(slides, js::max(0.0, round(or_number(to_number(get(raw, "after")), 0.0))));
            push("You are a presentation designer adding ONE new slide to an existing deck. An image model renders the slide from its brief alone.");
            if after != 0.0 && !after.is_nan() {
                let tail = if after < slides { format!(" and before slide S{}", num_to_string(after + 1.0)) } else { " (at the end)".to_string() };
                push(&format!(
                    "The new slide goes right after slide S{}{tail}: it must connect the two and not repeat either.",
                    num_to_string(after)
                ));
            } else {
                push("The new slide goes first, before slide S1.");
            }
            push(&format!("Deck style: {}", str_of(get(deck, "style"), INF)));
            push(if options.consistent {
                "The deck style is locked: do not describe a different background, palette, typography or shapes."
            } else {
                "The slide may have its own style; keep it coherent with the deck."
            });
            push(&format!("Keys: {fields}{}.", if options.consistent { "" } else { "; \"style\", \"background_hex\", \"palette\"" }));
            for rule in MATH_RULES {
                push(rule);
            }
            for line in voice_block(options) {
                push(&line);
            }
            push("Pick a layout_type that differs from the slides around it when that suits the content. No real people photos, no real logos or brands other than the user's own product name.");
            push(&language_rule(options, "Write on-slide text in the language of the existing slides; everything else in English."));
            push("Return ONLY the JSON object of the new slide.");
        }
        "deck_continue" => {
            let empty = Value::Object(Map::new());
            let deck = coalesce(get(raw, "deck"), Some(&empty));
            let add = js::min(MAX_SLIDES, js::max(1.0, round(or_number(to_number(get(raw, "add")), 1.0))));
            push("You are a presentation designer extending an existing deck. An image model will render each new slide as one finished image from its brief alone.");
            push(&format!(
                "Deck: {}. {}",
                str_of(get(deck, "title"), 200),
                if truthy(get(deck, "closing")) {
                    "The deck ends with a closing slide; the new slides are inserted just before it, so continue the story from the last content slide and do not write another closing slide."
                } else {
                    "The new slides come after the last slide below."
                }
            ));
            let existing: Vec<String> = array(get(deck, "slides"))
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let s = Some(s);
                    format!(
                        "{}. {}: {} ({}) - {}",
                        i + 1,
                        str_of(get(s, "kind"), 40),
                        str_of(get(s, "title"), 120),
                        str_of(get(s, "layout_type"), 20),
                        str_of(get(s, "summary"), INF)
                    )
                })
                .collect();
            push(&format!("Existing slides, in order:\n{}", existing.join("\n")));
            push(&format!(
                "Write exactly {} NEW slide{} for a {} deck that continue this story: next logical topics, deeper detail, data or examples. Do not repeat any existing slide's topic or headline.",
                num_to_string(add),
                if add == 1.0 { "" } else { "s" },
                options.aspect
            ));
            push(&format!("Deck style: {}", str_of(get(deck, "style"), INF)));
            push(&style_block(options));
            push(&format!("Each slide object has: {fields}."));
            for rule in MATH_RULES {
                push(rule);
            }
            for line in voice_block(options) {
                push(&line);
            }
            push("Vary layouts, also against the last existing slides. No real people photos, no real logos or brands other than the user's own product name.");
            push(&language_rule(options, "Write on-slide text in the language of the existing slides; everything else in English."));
            push("Return ONLY a JSON object: {\"slides\": [{...}]}.");
        }
        "deck_critique" => {
            for line in [
                "You are a senior presentation coach reviewing a deck outline before it is rendered. Each slide has a reference like \"S3\".",
                "Check every calculation in the slides' Math lines: a wrong result, a sign error or an answer that does not match its question is the most important fix (a \"rewrite\" whose instruction gives the corrected math).",
                "Judge the story flow, gaps (a missing step the audience needs), repeated or overlapping slides, slides with too much text, weak headlines, and a weak opening or ending.",
                "Give at most 8 concrete fixes, most important first. Each fix is one of:",
                "- \"rewrite\": change one slide; \"instruction\" says exactly what to change (it is sent to a writer who rewrites that slide).",
                "- \"remove\": drop a slide that repeats another or adds nothing.",
                "- \"move\": move a slide; \"after\" is the reference of the slide it should follow, or \"start\" to make it first.",
                "Every fix has \"type\", \"slide\" (reference), \"title\" (3-8 words, what is wrong), \"reason\" (one sentence) and, for rewrite, \"instruction\"; for move, \"after\".",
                "Also give \"summary\": 1-2 sentences on the deck overall, and \"score\": 1-10.",
                "If the deck is already strong, return fewer fixes. Do not invent facts.",
                "Return ONLY a JSON object: {\"summary\": \"...\", \"score\": 7, \"fixes\": [{...}]}.",
            ] {
                push(line);
            }
        }
        "deck_retarget" => {
            let count = target_count(get(raw, "target"));
            push("You are a presentation designer adapting an existing deck outline to a new goal. An image model will render each slide from its brief alone.");
            if count != 0.0 {
                push(&format!("Write exactly {} slides.", num_to_string(count)));
            } else {
                push("Choose the number of slides the goal needs (at most 20).");
            }
            push("Keep the facts, numbers and product names of the existing deck; cut, merge, reorder or deepen slides as the goal needs. Do not invent figures.");
            push("The visual style stays the same: do not describe colors, fonts or backgrounds unless a slide needs its own.");
            push(&style_block(options));
            push(&format!("Each slide object has: {fields}."));
            for rule in MATH_RULES {
                push(rule);
            }
            for line in voice_block(options) {
                push(&line);
            }
            push("Vary layouts.");
            push(&language_rule(options, "Write on-slide text in the language of the existing slides; everything else in English."));
            push("Return ONLY a JSON object: {\"title\": \"...\", \"slides\": [{...}]}.");
        }
        "deck_translate" => {
            for line in [
                "You translate the on-slide text of a presentation. Each slide has a reference like \"S3\", a \"title\" and \"content\" (every word shown on the slide, with labels such as \"Headline:\" or \"Bullets:\").",
                "Translate \"title\" and the text inside \"content\" into the requested language. Keep the labels (Headline:, Subhead:, Bullets: ...) in English so the designer can read the structure, keep numbers, units, product names and brand names as they are, and keep it short enough to fit the slide.",
                "Keep every [Eq 1], [Eq 2] ... marker exactly where it is: the math itself is not translated.",
                "Also translate the deck \"title\".",
                "Return ONLY a JSON object: {\"title\": \"...\", \"slides\": [{\"slide\": \"S1\", \"title\": \"...\", \"content\": \"...\"}]} with every slide.",
            ] {
                push(line);
            }
        }
        "deck_notes" => {
            for line in [
                "You write speaker notes for a presentation and prepare the presenter for questions. Each slide has a reference like \"S3\".",
                "For every slide write \"notes\": 2-4 short talking points the presenter says out loud (not the slide text repeated), as one string with one point per line starting with \"- \", plus a transition to the next slide where it helps.",
                "Then write \"qa\": the 5 questions the audience is most likely to ask, each with a short, honest answer based only on the deck (say what to look up when the deck does not answer it).",
                "Write in the language of the slides.",
                "Return ONLY a JSON object: {\"slides\": [{\"slide\": \"S1\", \"notes\": \"...\"}], \"qa\": [{\"q\": \"...\", \"a\": \"...\"}]}.",
            ] {
                push(line);
            }
        }
        "deck_worksheet" => {
            // `worksheetOptions(raw = {})` in deck.js: the default applies only to `undefined`.
            let worksheet = get(raw, "worksheet");
            let practice = ws_count(get(worksheet, "practice"), 4.0);
            let quiz = ws_count(get(worksheet, "quiz"), 3.0);
            push("You are an experienced teacher. From a lesson deck, write a printable worksheet and a quiz for the students, with an answer key for the teacher.");
            push("Everything must come from what the slides teach (same topic, notation, methods and difficulty range). Each item names the slide it practices (\"S3\").");
            push(&format!(
                "Write \"practice\" items (students write the answer and show their work): {} per level. Write \"quiz\" items (multiple choice, exactly 4 choices, one correct): {} per level.",
                num_to_string(practice),
                num_to_string(quiz)
            ));
            for line in [
                "Levels: \"easy\" (one step, like the slide examples), \"medium\" (two or three steps or a small change from the examples), \"hard\" (multi-step, a word problem, or applying the idea in a new way).",
                "MATH: write every expression inside $...$ in plain linear notation: fractions 3/4 or (x+1)/(x-2), powers x^2, roots sqrt(16), multiplication * or ×, derivatives d/dx(x^3) or dy/dx, integrals int_0^1 x^2 dx, limits lim_(x->0) sin(x)/x, e.g. \"Simplify $3/4 + 1/8$\". No other LaTeX commands, no \\frac, no $$.",
                "Never put the answer inside the question: write \"$3/4 + 1/8 = ?$\" or \"Find $x$\", never the result.",
                "For every item, solve it yourself step by step in \"solution\" (short lines, each step with its math), then copy the final result into \"answer\". Re-check the arithmetic of every step; an answer key with a wrong answer is worse than no worksheet.",
                "Quiz: the wrong choices are believable mistakes (a sign error, adding denominators, forgetting a step); \"answer\" is the letter of the correct choice (A, B, C or D) and the choices are in a random order.",
                "Write in the language of the slides (title, instructions, questions, choices, solutions). Keep the math itself in Latin digits and letters.",
                "Return ONLY a JSON object: {\"title\": \"...\", \"instructions\": \"one or two sentences for students\", \"items\": [{\"type\": \"practice\"|\"quiz\", \"level\": \"easy\"|\"medium\"|\"hard\", \"slide\": \"S2\", \"q\": \"...\", \"choices\": [\"...\",\"...\",\"...\",\"...\"], \"answer\": \"...\", \"solution\": \"step 1\nstep 2\"}]}.",
            ] {
                push(line);
            }
        }
        "slide_steps" => {
            for line in [
                "You turn one lesson slide into the ordered steps of a click-to-reveal animation.",
                "Step 1 is the problem or starting point exactly as the slide states it. Each next step is the next line of working the slide shows or implies; the last step is the final result on the slide.",
                "Between 2 and 8 steps. Each step is one short line of on-slide text in the slide's language, with math inside $...$ in plain linear notation (3/4, x^2, sqrt(16), (x+1)/(x-2), d/dx(x^3), int_0^1 x^2 dx, lim_(x->0) sin(x)/x); no other LaTeX.",
                "Use only what is on the slide; do not add new results. Re-check the math of every step.",
                "Return ONLY a JSON object: {\"steps\": [\"...\", \"...\"]}.",
            ] {
                push(line);
            }
        }
        "deck_enhance" => {
            for line in [
                "You improve a short description of a presentation so a designer can plan it.",
                "Keep the topic and every fact the user gave. Add: audience and goal, tone, a suggested section list, and visual direction (colors, mood, shapes) if missing. 60-120 words, plain prose, same language as the user.",
                "Return ONLY the improved description.",
            ] {
                push(line);
            }
        }
        _ => {}
    }
    lines.join("\n")
}

/// User message of a deck action. `raw` is the app's `options` object.
pub(crate) fn user(action: &str, prompt: &str, raw: Option<&Value>) -> String {
    match action {
        "deck_outline" => format!("Deck description:\n{prompt}"),
        "deck_rewrite" => {
            let empty = Value::Object(Map::new());
            let slide = coalesce(get(raw, "slide"), Some(&empty)).unwrap_or(&empty);
            format!("Current slide:\n{}\n\nRequested change:\n{prompt}", js::stringify(slide))
        }
        "slide_insert" => format!("{}\n\nThe new slide is about:\n{prompt}", deck_listing(raw, get(raw, "description"), false)),
        "deck_continue" => {
            format!("Original deck description:\n{}\n\nWrite the next slides now.", if prompt.is_empty() { "(none)" } else { prompt })
        }
        "deck_critique" => deck_listing(raw, Some(&Value::String(prompt.into())), false),
        "deck_retarget" => format!("{}\n\nNew goal:\n{prompt}", deck_listing(raw, get(raw, "description"), true)),
        "deck_translate" => {
            let deck = get(raw, "deck");
            let slides: Vec<Value> = array(get(deck, "slides"))
                .iter()
                .map(|s| {
                    let s = Some(s);
                    json!({ "slide": str_of(get(s, "ref"), 8), "title": str_of(get(s, "title"), 200), "content": flat(get(s, "content"), INF) })
                })
                .collect();
            let body = json!({ "title": str_of(get(deck, "title"), 200), "slides": slides });
            format!("Target language: {prompt}\n\n{}", js::stringify(&body))
        }
        "deck_notes" => deck_listing(raw, Some(&Value::String(prompt.into())), true),
        "deck_worksheet" => {
            let note = if prompt.is_empty() { String::new() } else { format!("Teacher's note: {prompt}") };
            join_nonempty(&[deck_listing(raw, None, false), note], "\n\n")
        }
        "slide_steps" => {
            let mut deck = Map::new();
            if let Some(title) = get(get(raw, "deck"), "title") {
                deck.insert("title".into(), title.clone());
            }
            let slides: Vec<Value> = get(raw, "slide").filter(|s| truthy(Some(s))).cloned().into_iter().collect();
            deck.insert("slides".into(), Value::Array(slides));
            let wrapper = json!({ "deck": Value::Object(deck) });
            deck_listing(Some(&wrapper), None, true)
        }
        "deck_enhance" => format!("Description:\n{prompt}"),
        _ => String::new(),
    }
}

// --- math --------------------------------------------------------------------

// A run of math: numbers or single-letter terms (5x, x^2, (x - 2)) joined by operators.
// `\s` and `\d` are spelled out with JS meanings (`WS_CLASS`, `[0-9]`).
static MATH_RUN: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    let s = WS_CLASS;
    let term = format!(
        r"(?:\({s}*)?-?(?:[0-9]+(?:[.,][0-9]+)*[a-z]?|[a-z])(?:{s}*\^{s}*\(?-?[0-9]+\)?)?(?:{s}*\))?(?:{s}*\([^()]{{1,30}}\))*"
    );
    let op = format!(r"(?:{s}*(?:<=|>=|[-+*×÷=<>≤≥]){s}*|/(?!{s})|(?<!{s})/{s}?|{s}/(?!{s}))");
    fancy_regex::Regex::new(&format!(r"(?<![A-Za-z0-9]){term}(?:{op}(?:{term}|\?))+(?![A-Za-z0-9])")).expect("math run pattern")
});
static IS_MATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"[0-9]{WS_CLASS}*/{WS_CLASS}*[0-9]|\^|[×÷*]|=|[<>≤≥]")).expect("math test pattern"));

/// Move math written into slide text into the math list (`[Eq n]` takes its
/// place). Only runs with a fraction, a power, `=` or ×/÷ count as math (dates
/// and ranges stay text). (`liftMath`)
///
/// The regex runs over [`js::to_units`] so `[^()]{1,30}` and the lookarounds
/// see UTF-16 code units, as the plugin's non-Unicode regex does.
pub(crate) fn lift_math(content: &str, math: &[String]) -> (String, Vec<String>) {
    let units = js::to_units(content);
    let units = units.as_ref();
    let mut list = math.to_vec();
    let mut out = String::with_capacity(content.len());
    let mut last = 0;
    for found in MATH_RUN.find_iter(units) {
        // A backtracking limit error leaves the rest of the text as it is.
        let Ok(found) = found else { break };
        out.push_str(&js::from_units(&units[last..found.start()]));
        last = found.end();
        let run = js::from_units(found.as_str());
        let run = run.as_ref();
        let expr = trim(run);
        let is_math = IS_MATH.is_match(expr) && expr.bytes().any(|b| b.is_ascii_digit()) && len16(expr) >= 3;
        if !is_math {
            out.push_str(run);
            continue;
        }
        let lead = &run[..run.len() - run.trim_start_matches(js::is_ws).len()];
        let trail = &run[run.trim_end_matches(js::is_ws).len()..];
        let key = remove_ws(expr);
        let index = match list.iter().position(|m| remove_ws(m) == key) {
            Some(index) => index,
            None if list.len() >= 6 => {
                out.push_str(run);
                continue;
            }
            None => {
                list.push(expr.to_string());
                list.len() - 1
            }
        };
        out.push_str(&format!("{lead}[Eq {}]{trail}", index + 1));
    }
    out.push_str(&js::from_units(&units[last..]));
    (out, list)
}

/// Equations of a slide: strings, at most 6, LaTeX dollar signs removed. (`mathList`)
pub(crate) fn math_list(value: Option<&Value>) -> Vec<String> {
    let single;
    let list: &[Value] = match value {
        Some(Value::Array(items)) => items,
        Some(v @ Value::String(s)) if !trim(s).is_empty() => {
            single = [v.clone()];
            &single
        }
        _ => &[],
    };
    list.iter()
        .map(|m| match m {
            Value::String(s) => s.as_str(),
            other => as_str(get(Some(other), "expression")).unwrap_or(""),
        })
        .map(|m| {
            let m = m.trim_start_matches('$').trim_end_matches('$');
            js::slice16(trim(&js::collapse_ws(m)), 300).into_owned()
        })
        .filter(|m| !m.is_empty())
        .take(6)
        .collect()
}

/// One slide brief, normalized. (`normalizeSlide`)
fn normalize_slide(raw: &Value, index: usize, consistent: bool) -> Map<String, Value> {
    let r = Some(raw);
    let layout_type = to_js_string_or_empty(get(r, "layout_type")).to_lowercase();
    let layout_type = if LAYOUT_TYPES.contains(&layout_type.as_str()) {
        layout_type
    } else if index == 0 {
        "cover".into()
    } else {
        "bullets".into()
    };
    let kind = str_of(get(r, "kind"), 30);
    let kind = if !kind.is_empty() {
        kind
    } else if index == 0 {
        "Cover".into()
    } else {
        format!("Slide {}", index + 1)
    };
    let content = flat(coalesce(coalesce(get(r, "content"), get(r, "text")), get(r, "copy")), INF);
    let (content, math) = lift_math(&content, &math_list(get(r, "math")));
    let mut slide = Map::new();
    slide.insert("kind".into(), kind.into());
    slide.insert("title".into(), str_of(get(r, "title"), 120).into());
    slide.insert("layoutType".into(), layout_type.into());
    slide.insert("layoutTag".into(), str_of(get(r, "layout_tag"), 40).into());
    slide.insert("summary".into(), flat(get(r, "summary"), INF).into());
    slide.insert("layout".into(), flat(get(r, "layout"), INF).into());
    slide.insert("content".into(), content.into());
    slide.insert("visual".into(), flat(get(r, "visual"), INF).into());
    slide.insert("math".into(), math.into());
    if !consistent || truthy(get(r, "style")) {
        let style = flat(get(r, "style"), INF);
        if !style.is_empty() {
            slide.insert("style".into(), style.into());
        }
        let bg = hex(get(r, "background_hex"));
        if !bg.is_empty() {
            slide.insert("backgroundHex".into(), bg.into());
        }
        let palette: Vec<String> = array(get(r, "palette")).iter().map(|c| hex(Some(c))).filter(|c| !c.is_empty()).take(5).collect();
        if !palette.is_empty() {
            slide.insert("palette".into(), palette.into());
        }
    }
    slide
}

fn has_text(slide: &Map<String, Value>) -> bool {
    ["title", "content"].iter().any(|key| slide.get(*key).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
}

fn normalize_slides(list: &[Value], max: usize, offset: usize, consistent: bool) -> Vec<Value> {
    list.iter()
        .take(max)
        .enumerate()
        .map(|(i, s)| normalize_slide(s, i + offset, consistent))
        .filter(has_text)
        .map(Value::Object)
        .collect()
}

/// Normalize the outline answer. (`parseDeckOutline`)
pub(crate) fn parse_deck_outline(value: Option<&Value>, options: &DeckOptions) -> Option<Value> {
    let slides = match get(value, "slides") {
        Some(Value::Array(list)) => normalize_slides(list, js::slice_count(list.len(), options.count), 0, options.consistent),
        _ => Vec::new(),
    };
    if slides.is_empty() {
        return None;
    }
    let empty = Value::Object(Map::new());
    let style = coalesce(get(value, "style"), Some(&empty));
    let palette: Vec<String> = array(get(style, "palette")).iter().map(|c| hex(Some(c))).filter(|c| !c.is_empty()).take(5).collect();
    let title = str_of(get(value, "title"), 80);
    let background_hex = Some(hex(get(style, "background_hex")))
        .filter(|h| !h.is_empty())
        .or_else(|| palette.first().cloned())
        .unwrap_or_else(|| "#1e293b".into());
    let palette = if palette.is_empty() { ["#1e293b", "#f59e0b", "#f97316", "#f5f5f4"].map(String::from).to_vec() } else { palette };
    Some(json!({
        "title": if title.is_empty() { "Untitled deck".to_string() } else { title },
        "style": {
            "name": str_of(get(style, "name"), 40),
            "background": str_of(get(style, "background"), 40),
            "backgroundHex": background_hex,
            "palette": palette,
            "typography": str_of(get(style, "typography"), 60),
            "shapes": str_of(get(style, "shapes"), 60),
            "description": str_of(get(style, "description"), INF),
        },
        "slides": slides,
    }))
}

/// Normalize one rewritten slide. (`parseDeckSlide`)
pub(crate) fn parse_deck_slide(value: Option<&Value>, consistent: bool) -> Option<Value> {
    let value = value.filter(|v| is_object(Some(v)))?;
    let slide = normalize_slide(value, 1, consistent);
    has_text(&slide).then_some(Value::Object(slide))
}

/// Normalize the continued slides (at most `add`). (`parseDeckContinue`)
pub(crate) fn parse_deck_continue(value: Option<&Value>, add: Option<&Value>, consistent: bool) -> Option<Vec<Value>> {
    let count = js::min(MAX_SLIDES, js::max(1.0, round(or_number(to_number(add), 1.0))));
    // Models sometimes answer one slide as a bare object, as {"slide": {...}} or as a plain array.
    let single;
    let list: &[Value] = if let Some(Value::Array(slides)) = get(value, "slides") {
        slides
    } else if let Some(Value::Array(items)) = value {
        items
    } else if let Some(slide) = get(value, "slide").filter(|s| truthy(Some(s)) && is_object(Some(s))) {
        single = [slide.clone()];
        &single
    } else if let Some(object) = value.filter(|v| is_object(Some(v)) && (truthy(get(Some(v), "title")) || truthy(get(Some(v), "content")))) {
        single = [object.clone()];
        &single
    } else {
        &[]
    };
    let slides = normalize_slides(list, js::slice_count(list.len(), count), 1, consistent);
    (!slides.is_empty()).then_some(slides)
}

/// Objects of a list answer under `key`, or a bare array. (`listOf`)
fn list_of<'a>(value: Option<&'a Value>, key: &str) -> &'a [Value] {
    if let Some(Value::Array(items)) = get(value, key) {
        return items;
    }
    array(value)
}

/// A slide reference such as "S3" from anything with a number in it. (`ref`)
fn slide_ref(value: Option<&Value>) -> String {
    let text = to_js_string_or_empty(value);
    let Some(start) = text.find(|c: char| c.is_ascii_digit()) else { return String::new() };
    let digits: String = text[start..].chars().take_while(char::is_ascii_digit).collect();
    format!("S{}", num_to_string(js::string_to_number(&digits)))
}

/// Normalize the critique. (`parseDeckCritique`)
pub(crate) fn parse_deck_critique(value: Option<&Value>, refs: &[String]) -> Option<Value> {
    let known: HashSet<&str> = refs.iter().map(String::as_str).collect();
    let fixes: Vec<Value> = list_of(value, "fixes")
        .iter()
        .filter_map(|f| {
            let f = Some(f);
            let kind = to_js_string_or_empty(get(f, "type")).to_lowercase();
            let slide = slide_ref(coalesce(get(f, "slide"), get(f, "ref")));
            let title = str_of(get(f, "title"), 120);
            let mut fix = Map::new();
            fix.insert("type".into(), kind.clone().into());
            fix.insert("slide".into(), slide.clone().into());
            fix.insert("title".into(), title.clone().into());
            fix.insert("reason".into(), str_of(get(f, "reason"), 600).into());
            let mut instruction = None;
            let mut after = None;
            if kind == "rewrite" {
                let text = str_of(get(f, "instruction"), INF);
                fix.insert("instruction".into(), text.clone().into());
                instruction = Some(text);
            }
            if kind == "move" {
                let target = if to_js_string_or_empty(get(f, "after")).to_lowercase() == "start" { "start".to_string() } else { slide_ref(get(f, "after")) };
                fix.insert("after".into(), target.clone().into());
                after = Some(target);
            }
            let known_ok = |r: &str| known.is_empty() || known.contains(r);
            let keep = ["rewrite", "remove", "move"].contains(&kind.as_str()) && known_ok(&slide) && !title.is_empty();
            let complete = match kind.as_str() {
                "rewrite" => instruction.is_some_and(|i| !i.is_empty()),
                "move" => after.is_some_and(|a| !a.is_empty() && a != slide && (a == "start" || known_ok(&a))),
                _ => true,
            };
            (keep && complete).then_some(Value::Object(fix))
        })
        .take(8)
        .collect();
    let summary = str_of(get(value, "summary"), 800);
    if fixes.is_empty() && summary.is_empty() {
        return None;
    }
    let score = round(to_number(get(value, "score")));
    let score = if (1.0..=10.0).contains(&score) { js::number_value(score) } else { Value::Null };
    Some(json!({ "summary": summary, "score": score, "fixes": fixes }))
}

/// Normalize a retargeted outline: `{ title, slides }`. (`parseDeckRetarget`)
pub(crate) fn parse_deck_retarget(value: Option<&Value>, count: Option<&Value>, consistent: bool) -> Option<Value> {
    let max = or_number(target_count(count), 20.0);
    let list = list_of(value, "slides");
    let slides = normalize_slides(list, js::slice_count(list.len(), max), 0, consistent);
    (!slides.is_empty()).then(|| json!({ "title": str_of(get(value, "title"), 80), "slides": slides }))
}

/// Normalize a translation: `{ title, slides: [{ slide, title, content }] }`. (`parseDeckTranslate`)
pub(crate) fn parse_deck_translate(value: Option<&Value>) -> Option<Value> {
    let slides: Vec<Value> = list_of(value, "slides")
        .iter()
        .map(|s| {
            let s = Some(s);
            (slide_ref(coalesce(get(s, "slide"), get(s, "ref"))), str_of(get(s, "title"), 120), flat(get(s, "content"), INF))
        })
        .filter(|(slide, title, content)| !slide.is_empty() && (!title.is_empty() || !content.is_empty()))
        .map(|(slide, title, content)| json!({ "slide": slide, "title": title, "content": content }))
        .collect();
    (!slides.is_empty()).then(|| json!({ "title": str_of(get(value, "title"), 80), "slides": slides }))
}

/// Normalize speaker notes: `{ slides: [{ slide, notes }], qa: [{ q, a }] }`. (`parseDeckNotes`)
pub(crate) fn parse_deck_notes(value: Option<&Value>) -> Option<Value> {
    let slides: Vec<Value> = list_of(value, "slides")
        .iter()
        .map(|s| (slide_ref(coalesce(get(Some(s), "slide"), get(Some(s), "ref"))), flat(get(Some(s), "notes"), INF)))
        .filter(|(slide, notes)| !slide.is_empty() && !notes.is_empty())
        .map(|(slide, notes)| json!({ "slide": slide, "notes": notes }))
        .collect();
    let qa: Vec<Value> = array(get(value, "qa"))
        .iter()
        .map(|x| {
            let x = Some(x);
            (str_of(coalesce(get(x, "q"), get(x, "question")), 400), flat(coalesce(get(x, "a"), get(x, "answer")), INF))
        })
        .filter(|(q, a)| !q.is_empty() && !a.is_empty())
        .take(8)
        .map(|(q, a)| json!({ "q": q, "a": a }))
        .collect();
    (!slides.is_empty() || !qa.is_empty()).then(|| json!({ "slides": slides, "qa": qa }))
}

static CHOICE_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^[A-D][).:]{WS_CLASS}+")).expect("choice label pattern"));
static ANSWER_LETTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^\(?([A-Da-d])\)?(?:[).:]|{WS_CLASS}|$)")).expect("answer letter pattern"));

/// `str(String(value), max)`.
fn str_string(value: Option<&Value>, max: usize) -> String {
    str_of(Some(&Value::String(to_js_string(value))), max)
}

/// Normalize a worksheet: `{ title, instructions, items }`. (`parseDeckWorksheet`)
pub(crate) fn parse_deck_worksheet(value: Option<&Value>) -> Option<Value> {
    let empty = Value::String(String::new());
    let items: Vec<Value> = list_of(value, "items")
        .iter()
        .filter_map(|x| {
            let x = Some(x);
            let kind = if to_js_string_or_empty(get(x, "type")).to_lowercase() == "quiz" { "quiz" } else { "practice" };
            let level = to_js_string_or_empty(get(x, "level")).to_lowercase();
            let level = if ["easy", "medium", "hard"].contains(&level.as_str()) { level } else { "medium".into() };
            let choices: Vec<String> = array(get(x, "choices"))
                .iter()
                .map(|c| {
                    let text = str_string(Some(coalesce(Some(c), Some(&empty)).unwrap_or(&empty)), 300);
                    CHOICE_LABEL.replace(&text, "").into_owned()
                })
                .filter(|c| !c.is_empty())
                .collect();
            let mut answer = str_string(Some(coalesce(get(x, "answer"), Some(&empty)).unwrap_or(&empty)), 600);
            if kind == "quiz" {
                let letter = ANSWER_LETTER.captures(&answer).map(|caps| caps[1].to_uppercase());
                answer = match letter {
                    Some(letter) => letter,
                    None => {
                        let key = remove_ws(&answer);
                        match choices.iter().position(|c| remove_ws(c) == key) {
                            Some(i) if i < 4 => ["A", "B", "C", "D"][i].to_string(),
                            _ => String::new(),
                        }
                    }
                };
            }
            let q = str_string(Some(coalesce(coalesce(get(x, "q"), get(x, "question")), Some(&empty)).unwrap_or(&empty)), 1200);
            let keep = !q.is_empty() && !answer.is_empty() && (kind == "practice" || (choices.len() == 4 && "ABCD".contains(answer.as_str())));
            if !keep {
                return None;
            }
            let mut item = Map::new();
            item.insert("type".into(), kind.into());
            item.insert("level".into(), level.into());
            item.insert("slide".into(), slide_ref(coalesce(get(x, "slide"), get(x, "ref"))).into());
            item.insert("q".into(), q.into());
            if kind == "quiz" {
                item.insert("choices".into(), choices.into());
            }
            item.insert("answer".into(), answer.into());
            item.insert("solution".into(), flat(get(x, "solution"), 4000).into());
            Some(Value::Object(item))
        })
        .take(60)
        .collect();
    (!items.is_empty()).then(|| json!({ "title": str_of(get(value, "title"), 120), "instructions": str_of(get(value, "instructions"), 400), "items": items }))
}

/// Normalize animation steps: `{ steps: [...] }` (2-8 lines). (`parseSlideSteps`)
pub(crate) fn parse_slide_steps(value: Option<&Value>) -> Option<Value> {
    let list = match value {
        Some(Value::Array(items)) => items.as_slice(),
        _ => list_of(value, "steps"),
    };
    let empty = Value::String(String::new());
    let steps: Vec<String> = list
        .iter()
        .map(|x| match x {
            Value::String(s) => str_of(Some(&Value::String(s.clone())), 300),
            other => {
                let o = Some(other);
                str_string(coalesce(coalesce(get(o, "text"), get(o, "step")), Some(&empty)), 300)
            }
        })
        .filter(|s| !s.is_empty())
        .take(8)
        .collect();
    (steps.len() >= 2).then(|| json!({ "steps": steps }))
}

#[cfg(test)]
mod tests {
    use super::lift_math;

    /// Long or pathological slide text must be handled like the plugin's regex
    /// (V8 has no backtracking limit; fancy-regex stops at one), and quickly.
    /// Expected values come from running the plugin's `liftMath` on the same input.
    #[test]
    fn lift_math_handles_long_and_pathological_text() {
        let started = std::time::Instant::now();
        let ops: Vec<String> = (0..20000).map(|i| i.to_string()).collect();
        let cases: Vec<(String, &str, usize, usize)> = vec![
            (format!("2{} = 4", " (ab)".repeat(5000)), "chain", 1, 6),
            (format!("2{}", " (ab)".repeat(5000)), "chain without operator", 0, 25001),
            (format!("{} = ?", ops.join(" + ")), "20000-term sum", 1, 6),
            (ops.join(" - "), "20000-term range list", 0, 148887),
            (format!("1{}+", " ".repeat(50000)), "spaces", 0, 50002),
            (format!("1 {}", "(".repeat(20000)), "open parens", 0, 20002),
            ("Example: 1/2 + 1/4 = 3/4 and words; ".repeat(30000), "1 MB of repeated math", 1, 810000),
        ];
        for (content, name, math, length) in cases {
            let (text, list) = lift_math(&content, &[]);
            assert_eq!((list.len(), text.chars().count()), (math, length), "{name}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "took {:?}", started.elapsed());
    }
}

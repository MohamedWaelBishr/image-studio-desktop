//! Prompt tools run on the configured text model.
//!
//! A port of the plugin's `lib/assist.js` (`runAssist` and the 12
//! `ASSIST_ACTIONS`), `lib/deck.js` (11 `DECK_ACTIONS`), `lib/campaign.js`
//! (3 `CAMPAIGN_ACTIONS`) and `lib/worksheet.js` (1 `WORKSHEET_ACTIONS`):
//! 27 actions in all. Each action has a system prompt, a user message, an
//! output-token budget, a reasoning effort and a parser that turns the model's
//! answer into the JSON the app expects. Prompts are byte-identical to the
//! plugin's and the parsers reproduce its JavaScript normalization exactly;
//! `tests/golden.rs` replays fixtures recorded from the plugin itself
//! (`scripts/golden/assist.mjs`), hand-written adversarial cases and seeded fuzz.
//!
//! One unavoidable difference: where a UTF-16 length limit cuts an emoji in
//! half, JS keeps a lone surrogate and the port writes U+FFFD (a Rust string
//! cannot hold half a character; a browser shows U+FFFD for one anyway).
//!
//! Wording differs from the plugin only where it named DeepSeek or DSH:
//! "DeepSeek returned ..." reads "The text model returned ...", and a missing
//! model answers with [`studio_core::llm::NOT_CONFIGURED`].

mod assist;
mod campaign;
mod deck;
mod js;
mod worksheet;

use futures::StreamExt;
use serde_json::{Map, Value};
use studio_core::llm::{ChatMessage, ChatRequest, Finish, Llm, LlmEvent, Reasoning, NOT_CONFIGURED};
use studio_core::{CancellationToken, StudioError, StudioResult};

use assist::Extra;

/// Body of `POST /api/assist` (fields named as the plugin passes them to `runAssist`).
#[derive(Debug, Clone, Default)]
pub struct AssistRequest {
    pub action: String,
    pub prompt: String,
    /// `extra.error`
    pub error: Option<String>,
    /// `extra.complaint`
    pub complaint: Option<String>,
    /// `extra.frames`
    pub frames: Option<f64>,
    /// `extra.options` (an object, or `None`)
    pub options: Option<Value>,
}

impl AssistRequest {
    /// Build the request from a `POST /api/assist` JSON body exactly as the
    /// plugin's route does (`lib/index.js`): `action` is `String(body.action ?? '')`,
    /// non-string `prompt`/`error`/`complaint` are dropped, `frames` is
    /// `Number(body.frames) || undefined`, and `options` is kept only when it is
    /// an object (arrays included, as in JS).
    pub fn from_body(body: &Value) -> Self {
        let field = |key: &str| body.get(key);
        let text = |key: &str| field(key).and_then(Value::as_str).map(str::to_string);
        let frames = js::to_number(field("frames"));
        Self {
            action: js::to_js_string_or_empty(field("action")),
            prompt: text("prompt").unwrap_or_default(),
            error: text("error"),
            complaint: text("complaint"),
            frames: (frames != 0.0 && !frames.is_nan()).then_some(frames),
            options: field("options").filter(|o| js::is_object(Some(o))).cloned(),
        }
    }
}

/// Which plugin module an action comes from. Deck, campaign and worksheet
/// actions build their prompts from `extra.options`; assist actions from all of `extra`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Assist,
    Deck,
    Campaign,
    Worksheet,
}

/// One action's fixed settings (`maxTokens`, `needsPrompt`, `reasoning`).
#[derive(Debug, Clone, Copy)]
struct Spec {
    name: &'static str,
    family: Family,
    max_tokens: u32,
    needs_prompt: bool,
    /// `reasoning: 'max'` in the plugin; every other action asks for the least effort.
    most_reasoning: bool,
}

const fn spec(name: &'static str, family: Family, max_tokens: u32, needs_prompt: bool, most_reasoning: bool) -> Spec {
    Spec { name, family, max_tokens, needs_prompt, most_reasoning }
}

/// Every action, in the plugin's lookup order
/// (`ASSIST_ACTIONS ?? DECK_ACTIONS ?? CAMPAIGN_ACTIONS ?? WORKSHEET_ACTIONS`).
const SPECS: [Spec; 27] = [
    spec("enhance", Family::Assist, 5000, true, false),
    spec("translate", Family::Assist, 3000, true, false),
    spec("variations", Family::Assist, 5000, true, false),
    spec("surprise", Family::Assist, 3500, false, false),
    spec("ideas", Family::Assist, 7000, true, false),
    spec("tag", Family::Assist, 1500, true, false),
    spec("fix", Family::Assist, 5000, true, false),
    spec("storyboard", Family::Assist, 9000, true, false),
    spec("look", Family::Assist, 2000, true, false),
    spec("style_mix", Family::Assist, 3000, false, false),
    spec("style_suggest", Family::Assist, 5000, true, false),
    spec("remix", Family::Assist, 6000, true, false),
    spec("deck_outline", Family::Deck, 16000, true, false),
    spec("deck_rewrite", Family::Deck, 5000, true, false),
    spec("slide_insert", Family::Deck, 5000, true, false),
    spec("deck_continue", Family::Deck, 16000, false, false),
    spec("deck_critique", Family::Deck, 8000, false, false),
    spec("deck_retarget", Family::Deck, 16000, true, false),
    spec("deck_translate", Family::Deck, 16000, true, false),
    spec("deck_notes", Family::Deck, 12000, false, false),
    spec("deck_worksheet", Family::Deck, 16000, false, true),
    spec("slide_steps", Family::Deck, 4000, false, true),
    spec("deck_enhance", Family::Deck, 3000, true, false),
    spec("campaign_plan", Family::Campaign, 8000, true, false),
    spec("campaign_asset", Family::Campaign, 3000, false, false),
    spec("campaign_copy", Family::Campaign, 2500, false, false),
    spec("worksheet_plan", Family::Worksheet, 12000, true, true),
];

/// The names of all 27 actions, in the plugin's order.
pub fn action_names() -> impl Iterator<Item = &'static str> {
    SPECS.iter().map(|s| s.name)
}

/// The prompts one action sends to the text model.
#[derive(Debug, Clone, PartialEq)]
pub struct AssistPrompts {
    pub system: String,
    pub user: String,
    pub max_tokens: u32,
    pub reasoning: Reasoning,
}

/// The checked inputs of one call: the action, trimmed prompt and extras.
struct Prepared {
    spec: Spec,
    input: String,
    extra: Extra,
}

fn prepare(request: AssistRequest) -> StudioResult<Prepared> {
    let Some(spec) = SPECS.iter().find(|s| s.name == request.action).copied() else {
        return Err(StudioError::status(400, format!("unknown action \"{}\"", request.action)));
    };
    let input = js::trim(&request.prompt).to_string();
    if spec.needs_prompt && input.is_empty() {
        return Err(StudioError::status(400, "Write a prompt first"));
    }
    // `Number(body.frames) || undefined`: zero and NaN mean "not given".
    let frames = request.frames.filter(|f| *f != 0.0 && !f.is_nan());
    let extra = Extra { error: request.error, complaint: request.complaint, frames, options: request.options };
    Ok(Prepared { spec, input, extra })
}

/// `extra?.options ?? {}`.
fn options_or_empty(extra: &Extra) -> Value {
    match &extra.options {
        Some(Value::Null) | None => Value::Object(Map::new()),
        Some(options) => options.clone(),
    }
}

fn prompts_for(prepared: &Prepared) -> AssistPrompts {
    let Prepared { spec, input, extra } = prepared;
    let raw = options_or_empty(extra);
    let raw = Some(&raw);
    let (system, user) = match spec.family {
        Family::Assist => {
            let system = if spec.name == "enhance" {
                assist::enhance_system(js::get(extra.options(), "level"))
            } else {
                assist::system(spec.name)
            };
            (system, assist::user(spec.name, input, extra))
        }
        Family::Deck => {
            let options = deck::deck_options(raw);
            (deck::system(spec.name, &options, raw), deck::user(spec.name, input, raw))
        }
        Family::Campaign => (campaign::system(spec.name, raw), campaign::user(spec.name, input, raw)),
        Family::Worksheet => (worksheet::system(raw), worksheet::user(input)),
    };
    AssistPrompts {
        system,
        user,
        max_tokens: spec.max_tokens,
        reasoning: if spec.most_reasoning { Reasoning::Most } else { Reasoning::Least },
    }
}

/// Build the prompts `run_assist` would send, without calling the model.
/// Errors exactly like `run_assist` for an unknown action or a missing prompt.
pub fn build_prompts(request: AssistRequest) -> StudioResult<AssistPrompts> {
    prepare(request).map(|prepared| prompts_for(&prepared))
}

/// A 502 with the plugin's message ("DeepSeek" reads "The text model").
fn failed(tokens_out: bool, message: &str) -> StudioError {
    let message = if tokens_out { "The text model ran out of tokens before answering".to_string() } else { format!("The text model {message}") };
    StudioError::status(502, message)
}

/// Add `route` after the result's own keys (`{ ...result, route }`).
fn with_route(result: Value, route: &Value) -> Value {
    let mut map = match result {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("value".into(), other);
            map
        }
    };
    map.insert("route".into(), route.clone());
    Value::Object(map)
}

/// One-key result such as `{ ideas }` or `{ slide }`.
fn single(key: &str, value: Value) -> Value {
    let mut map = Map::new();
    map.insert(key.into(), value);
    Value::Object(map)
}

/// Turn the model's answer into the action's result (the tail of `runAssist`).
/// `tokens_out` is true when the model stopped at its token limit.
fn parse_answer(prepared: &Prepared, text: &str, tokens_out: bool) -> StudioResult<Value> {
    let Prepared { spec, extra, .. } = prepared;
    let raw = options_or_empty(extra);
    let opts = Some(&raw);
    let level = js::get(extra.options(), "level");
    let fail = |message: &str| failed(tokens_out, message);
    let object = || assist::parse_json_answer(text, '{');
    let list = || assist::parse_json_answer(text, '[');
    // `parse(parseJsonAnswer(text, '{')) ?? parse(parseJsonAnswer(text, '['))`
    let either = |parse: &dyn Fn(Option<&Value>) -> Option<Value>| parse(object().as_ref()).or_else(|| parse(list().as_ref()));
    match spec.name {
        "enhance" => assist::parse_enhance(text, level).ok_or_else(|| fail("returned an empty answer")),
        "surprise" => assist::parse_surprise(text).ok_or_else(|| fail("returned an empty answer")),
        "ideas" => {
            let ideas = assist::parse_ideas(text);
            if ideas.is_empty() {
                return Err(fail("returned no usable prompts"));
            }
            Ok(single("ideas", ideas.into()))
        }
        "tag" => assist::parse_tags(text).ok_or_else(|| fail("returned no title")),
        "fix" => assist::parse_fix(text).ok_or_else(|| fail("returned no corrected prompt")),
        "deck_outline" => {
            deck::parse_deck_outline(object().as_ref(), &deck::deck_options(opts)).ok_or_else(|| fail("returned no usable outline"))
        }
        "deck_rewrite" | "slide_insert" => deck::parse_deck_slide(object().as_ref(), deck::deck_options(opts).consistent)
            .map(|slide| single("slide", slide))
            .ok_or_else(|| fail("returned no slide")),
        "deck_continue" => {
            let consistent = deck::deck_options(opts).consistent;
            let add = js::get(extra.options(), "add");
            deck::parse_deck_continue(object().as_ref(), add, consistent)
                .or_else(|| deck::parse_deck_continue(list().as_ref(), add, consistent))
                .map(|slides| single("slides", slides.into()))
                .ok_or_else(|| fail("returned no new slides"))
        }
        "deck_critique" => {
            let refs: Vec<String> =
                js::array(js::get(js::get(opts, "deck"), "slides")).iter().map(|s| js::to_js_string_or_empty(js::get(Some(s), "ref"))).collect();
            either(&|v| deck::parse_deck_critique(v, &refs)).ok_or_else(|| fail("returned an answer that could not be read"))
        }
        "deck_retarget" => {
            let consistent = deck::deck_options(opts).consistent;
            let target = js::get(opts, "target");
            either(&|v| deck::parse_deck_retarget(v, target, consistent)).ok_or_else(|| fail("returned an answer that could not be read"))
        }
        "deck_translate" => either(&deck::parse_deck_translate).ok_or_else(|| fail("returned an answer that could not be read")),
        "deck_notes" => either(&deck::parse_deck_notes).ok_or_else(|| fail("returned an answer that could not be read")),
        "deck_worksheet" => either(&deck::parse_deck_worksheet).ok_or_else(|| fail("returned an answer that could not be read")),
        "slide_steps" => either(&deck::parse_slide_steps).ok_or_else(|| fail("returned an answer that could not be read")),
        "campaign_plan" => campaign::parse_campaign_plan(object().as_ref(), &campaign::campaign_options(opts))
            .ok_or_else(|| fail("returned no usable campaign plan")),
        "campaign_asset" => {
            let format = campaign::asset_format(opts, &campaign::campaign_options(opts));
            campaign::parse_campaign_asset(object().as_ref(), format).map(|asset| single("asset", asset)).ok_or_else(|| fail("returned no asset"))
        }
        "campaign_copy" => either(&campaign::parse_campaign_copy).ok_or_else(|| fail("returned no copy options")),
        "worksheet_plan" => worksheet::parse_worksheet_plan(object().as_ref(), &worksheet::worksheet_options(opts))
            .ok_or_else(|| fail("returned no usable worksheet")),
        "deck_enhance" => {
            let cleaned = assist::clean_prompt(text);
            if cleaned.is_empty() {
                return Err(fail("returned an empty answer"));
            }
            Ok(single("text", cleaned.into()))
        }
        "storyboard" => {
            let max_frames = js::min(8.0, js::max(2.0, js::or_number(extra.frames.unwrap_or(f64::NAN), 4.0)));
            assist::parse_storyboard(text, max_frames).ok_or_else(|| fail("returned no storyboard"))
        }
        "style_mix" => assist::parse_style_mix(text).ok_or_else(|| fail("returned no blended style")),
        "style_suggest" => {
            let styles = assist::parse_style_suggest(text);
            if styles.is_empty() {
                return Err(fail("returned no styles"));
            }
            Ok(single("styles", styles.into()))
        }
        "look" => assist::parse_look(text).ok_or_else(|| fail("returned no style")),
        "remix" => {
            let remixes = assist::parse_remix(text);
            if remixes.is_empty() {
                return Err(fail("returned no variations"));
            }
            Ok(single("remixes", remixes.into()))
        }
        "variations" => {
            let variations = assist::parse_variations(text);
            if variations.is_empty() {
                // The plugin never reports running out of tokens here.
                return Err(failed(false, "returned no usable variations"));
            }
            Ok(single("variations", variations.into()))
        }
        _ => {
            let cleaned = assist::clean_prompt(text);
            if cleaned.is_empty() {
                return Err(fail("returned an empty answer"));
            }
            Ok(single("text", cleaned.into()))
        }
    }
}

/// Run one prompt tool and return the JSON the app expects (the same object
/// `runAssist` returns, including `route: { provider, model }`).
///
/// Errors: 400 for an unknown action or a missing prompt, 503
/// ([`NOT_CONFIGURED`]) when no text model is set up, the model client's own
/// error when the request cannot start, 502 when the model fails, stops early
/// or answers with nothing usable, and [`StudioError::cancelled`] when `cancel`
/// fires.
pub async fn run_assist(llm: &dyn Llm, request: AssistRequest, cancel: CancellationToken) -> StudioResult<Value> {
    let prepared = prepare(request)?;
    let Some(route) = llm.route().await else {
        return Err(StudioError::status(503, NOT_CONFIGURED));
    };
    let prompts = prompts_for(&prepared);
    let chat = ChatRequest {
        system: Some(prompts.system),
        messages: vec![ChatMessage::user_text(prompts.user)],
        max_tokens: Some(prompts.max_tokens),
        reasoning: prompts.reasoning,
        tools: Vec::new(),
    };
    let mut stream = llm.stream(chat, cancel.clone()).await?;
    let mut text = String::new();
    let mut finish = None;
    loop {
        let event = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(StudioError::cancelled()),
            event = stream.next() => event,
        };
        match event {
            Some(LlmEvent::TextDelta(delta)) => text.push_str(&delta),
            Some(LlmEvent::Finish(reason)) => {
                finish = Some(reason);
                break;
            }
            Some(LlmEvent::ReasoningDelta(_) | LlmEvent::ToolCall(_)) => {}
            None => break,
        }
    }
    match finish {
        Some(Finish::Error(message)) => {
            let message = if message.is_empty() { "The text model request error".to_string() } else { message };
            return Err(StudioError::status(502, message));
        }
        Some(Finish::Aborted) if cancel.is_cancelled() => return Err(StudioError::cancelled()),
        Some(Finish::Aborted) => return Err(StudioError::status(502, "The text model request aborted")),
        _ => {}
    }
    let tokens_out = finish == Some(Finish::MaxTokens);
    let result = parse_answer(&prepared, &text, tokens_out)?;
    let route = serde_json::json!({ "provider": route.provider, "model": route.model });
    Ok(with_route(result, &route))
}

#[cfg(test)]
mod golden_functions;

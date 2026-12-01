//! Port of the plugin's `lib/campaign.js` (Campaign Kit): the 3 campaign
//! actions (campaign_plan, campaign_asset, campaign_copy), their prompts and
//! answer parsers.

use crate::assist::{dedupe, join_nonempty};
use crate::deck::hex;
use crate::js::{array, as_str, coalesce, get, is_object, slice16, str_of, to_js_string, to_js_string_or_empty, trim, truthy};
use serde_json::{json, Map, Value};

/// A format the studio can render: id, label, aspect and copy guide.
struct Format {
    id: &'static str,
    label: &'static str,
    aspect: &'static str,
    guide: &'static str,
}

/// Formats the studio can render (`CAMPAIGN_FORMATS`), in the plugin's order.
const FORMATS: [Format; 7] = [
    Format { id: "post", label: "Social post", aspect: "1:1", guide: "Square feed post. Headline (max 7 words), a short subline, the CTA as a button or tag. The key visual fills most of the frame." },
    Format { id: "story", label: "Story / Reel cover", aspect: "9:16", guide: "Tall full-screen story. Keep the top 14% and bottom 20% free of text (app buttons cover them). Big headline (max 6 words) in the upper middle, subline under it, CTA just above the bottom safe zone." },
    Format { id: "portrait", label: "Feed portrait ad", aspect: "3:4", guide: "Portrait feed ad. Strong headline (max 7 words) at the top or bottom third, short subline, clear CTA button. The key visual is the hero." },
    Format { id: "banner", label: "Web banner", aspect: "16:9", guide: "Website hero banner. Headline and subline on one side (left for left-to-right languages), CTA button under them, key visual on the other side. Leave breathing room." },
    Format { id: "thumbnail", label: "Video thumbnail", aspect: "16:9", guide: "Video thumbnail seen small: 2-4 HUGE words, no subline, no CTA, very high contrast, one big focal subject, readable at 200 px wide." },
    Format { id: "poster", label: "Poster / flyer", aspect: "2:3", guide: "Printed poster. Big headline, subline, and the practical details from the brief (date, place, price, URL) only if the brief gives them. CTA at the bottom." },
    Format { id: "header", label: "Email / site header", aspect: "21:9", guide: "Very wide, short header strip. One line of headline (max 6 words) and an optional short CTA; the visual stretches across. No subline unless it is very short." },
];

const DEFAULT_FORMATS: [&str; 5] = ["post", "story", "portrait", "banner", "thumbnail"];

fn format(id: &str) -> Option<&'static Format> {
    FORMATS.iter().find(|f| f.id == id)
}

/// `FORMAT_IDS.includes(value)` (strict: only strings match).
fn format_id(value: Option<&Value>) -> Option<&'static str> {
    as_str(value).and_then(format).map(|f| f.id)
}

fn tone_text(tone: &str) -> Option<&'static str> {
    Some(match tone {
        "auto" => "Choose the tone from the brief (its product, audience and goal).",
        "bold" => "Tone: bold and energetic. Short punchy words, strong verbs, high contrast.",
        "premium" => "Tone: premium and calm. Understated words, lots of space, refined type, nothing shouty.",
        "playful" => "Tone: playful and warm. Friendly wording, a little wit, bright and rounded shapes.",
        "minimal" => "Tone: minimal. As few words as possible, clean grid, one accent color.",
        "urgent" => "Tone: urgent sale or launch. Clear offer, a deadline only if the brief gives one, strong CTA.",
        _ => return None,
    })
}

/// Options from the app, clamped. (`campaignOptions`)
#[derive(Debug, Clone)]
pub(crate) struct CampaignOptions {
    pub formats: Vec<&'static str>,
    /// The tone's key in `TONES` (the plugin keeps `raw.tone` itself, which may be
    /// a one-element array such as `["bold"]`; it looks up the same entry).
    pub tone: String,
    /// `options.tone !== 'auto'`: false only for the string `"auto"` or an unknown
    /// tone (which falls back to `'auto'`), so `["auto"]` counts as not auto.
    pub tone_not_auto: bool,
    pub brand: String,
    pub cta: String,
    pub style: String,
    pub language: String,
}

pub(crate) fn campaign_options(raw: Option<&Value>) -> CampaignOptions {
    let asked: Vec<String> = array(get(raw, "formats")).iter().filter_map(|f| format_id(Some(f))).map(String::from).collect();
    let formats: Vec<&'static str> = if asked.is_empty() {
        DEFAULT_FORMATS.to_vec()
    } else {
        dedupe(asked).iter().filter_map(|id| format(id)).map(|f| f.id).collect()
    };
    let raw_tone = get(raw, "tone");
    let tone = to_js_string(raw_tone);
    let known = tone_text(&tone).is_some();
    CampaignOptions {
        formats,
        tone_not_auto: known && as_str(raw_tone) != Some("auto"),
        tone: if known { tone } else { "auto".into() },
        brand: str_of(get(raw, "brand"), 60),
        cta: str_of(get(raw, "cta"), 40),
        style: str_of(get(raw, "style"), 2000),
        language: str_of(get(raw, "language"), 40),
    }
}

impl CampaignOptions {
    /// The options as the JSON object `campaignOptions` returns (golden tests).
    #[cfg(test)]
    pub(crate) fn to_value(&self) -> Value {
        json!({ "formats": self.formats, "tone": self.tone, "brand": self.brand, "cta": self.cta, "style": self.style, "language": self.language })
    }
}

fn asset_fields() -> String {
    [
        "\"format\": the format id it is for",
        "\"headline\": the main words on the image, exactly as they must be rendered",
        "\"subline\": the second line of text, or \"\" when this format has none",
        "\"cta\": the call-to-action words (e.g. \"Shop now\"), or \"\" when this format has none",
        "\"layout\": where the headline, subline, CTA, logo and key visual sit (sides, thirds, alignment, safe zones)",
        "\"visual\": what this format shows: the key visual framed for this shape (crop, angle, scale), background and supporting elements",
        "\"caption\": the text to post next to the image (NOT drawn on it): 1-3 short sentences, may end with up to 3 hashtags; \"\" for banner, header and poster",
    ]
    .join("; ")
}

const COPY_RULES: [&str; 4] = [
    "On-image copy is rendered by an image model, so keep every text short and simple: no hashtags, no emoji, no long sentences, no fine print.",
    "Use the same campaign line idea across formats, adapted to each format's space; the thumbnail may be just 2-4 words.",
    "Never invent facts the brief does not give: no prices, discounts, dates, statistics, URLs or claims of your own. Use the brand name exactly as given.",
    "No real people's likeness, no real logos or brands other than the user's own.",
];

fn format_list(formats: &[&str]) -> String {
    formats
        .iter()
        .filter_map(|id| format(id))
        .map(|f| format!("- \"{}\" ({}, {}): {}", f.id, f.label, f.aspect, f.guide))
        .collect::<Vec<_>>()
        .join("\n")
}

fn context_lines(options: &CampaignOptions) -> Vec<String> {
    let tone = tone_text(&options.tone).unwrap_or_default();
    let lines = [
        if options.style.is_empty() {
            tone.to_string()
        } else {
            format!(
                "Visual style picked by the user from their style library; base the campaign look on it (keep its colors, medium and type): {}",
                options.style
            )
        },
        if !options.style.is_empty() && options.tone_not_auto { tone.to_string() } else { String::new() },
        if options.brand.is_empty() { String::new() } else { format!("Brand / product name: {}", options.brand) },
        if options.cta.is_empty() { String::new() } else { format!("Call to action to use (adapt per format, keep its meaning): {}", options.cta) },
        if options.language.is_empty() {
            "Write all on-image copy in the language of the brief.".to_string()
        } else {
            format!("Write all on-image copy in {}.", options.language)
        },
    ];
    lines.into_iter().filter(|line| !line.is_empty()).collect()
}

/// The campaign as text for follow-up calls. (`campaignListing`)
fn campaign_listing(campaign: Option<&Value>) -> String {
    let assets: Vec<String> = array(get(campaign, "assets"))
        .iter()
        .map(|a| {
            let a = Some(a);
            let subline = if truthy(get(a, "subline")) { format!(" / \"{}\"", str_of(get(a, "subline"), 200)) } else { String::new() };
            let cta = if truthy(get(a, "cta")) { format!(" / CTA \"{}\"", str_of(get(a, "cta"), 60)) } else { String::new() };
            format!("- {}: \"{}\"{subline}{cta}", str_of(get(a, "format"), 20), str_of(get(a, "headline"), 200))
        })
        .collect();
    let line = |key: &str, label: &str, max: usize| {
        if truthy(get(campaign, key)) {
            format!("{label}{}", str_of(get(campaign, key), max))
        } else {
            String::new()
        }
    };
    join_nonempty(
        &[
            format!("Campaign: {}", str_of(get(campaign, "name"), 120)),
            line("tagline", "Tagline: ", 200),
            line("style", "Look (same on every asset): ", 2000),
            line("key_visual", "Key visual (appears in every asset): ", 2000),
            if assets.is_empty() { String::new() } else { format!("Assets so far:\n{}", assets.join("\n")) },
        ],
        "\n",
    )
}

/// The format an asset call is about: `options.format` when known, else the first format.
pub(crate) fn asset_format(raw: Option<&Value>, options: &CampaignOptions) -> &'static str {
    format_id(get(raw, "format")).or_else(|| options.formats.first().copied()).unwrap_or("post")
}

/// System prompt of a campaign action. `raw` is the app's `options` object.
pub(crate) fn system(action: &str, raw: Option<&Value>) -> String {
    let options = campaign_options(raw);
    let mut lines: Vec<String> = Vec::new();
    match action {
        "campaign_plan" => {
            lines.push("You are the creative director of a marketing campaign. From one brief you plan a set of matching assets in different formats; an image model will render each asset as one finished image from your plan alone.".into());
            lines.push("Every asset must clearly belong to the same campaign: the same look (palette, type, background treatment, graphic motifs) and the same key visual (the hero product, character or scene), reframed for each shape.".into());
            lines.extend(context_lines(&options));
            lines.push(format!("Write exactly one asset for each of these formats, in this order:\n{}", format_list(&options.formats)));
            lines.push("\"style\" object: \"name\" (2-4 words), \"background\" (2-5 words), \"background_hex\", \"palette\" (3-5 hex colors, most used first), \"typography\" (headline / body font feel, e.g. \"Condensed grotesk bold / Inter\"), \"motifs\" (2-5 words of recurring graphic elements), \"description\" (40-80 words an image model can follow: background, colors with hex, type style, motifs, lighting, finish).".into());
            lines.push("\"key_visual\": 30-70 words describing the hero subject exactly (shape, colors, materials, details) so it looks the same in every asset. If the user attached brand images, say the hero follows them.".into());
            lines.push(format!("Each asset object has: {}.", asset_fields()));
            lines.extend(COPY_RULES.iter().map(|r| r.to_string()));
            lines.push("Also return \"name\" (2-4 words, the campaign name) and \"tagline\" (the campaign line, max 8 words).".into());
            lines.push("Return ONLY a JSON object: {\"name\": \"...\", \"tagline\": \"...\", \"style\": {...}, \"key_visual\": \"...\", \"assets\": [{...}]}.".into());
        }
        "campaign_asset" => {
            let spec = format(asset_format(raw, &options)).unwrap_or(&FORMATS[0]);
            lines.push(if truthy(get(raw, "asset")) {
                "You are the creative director of a campaign, revising ONE asset.".into()
            } else {
                "You are the creative director of a campaign, adding ONE asset in a new format.".into()
            });
            lines.push("The campaign look and key visual stay exactly as they are; only this asset's copy, layout and framing may change.".into());
            lines.extend(context_lines(&options));
            lines.push(format!("Format \"{}\" ({}, {}): {}", spec.id, spec.label, spec.aspect, spec.guide));
            lines.push(format!("Return ONE JSON object with: {}.", asset_fields()));
            lines.extend(COPY_RULES.iter().map(|r| r.to_string()));
            lines.push("Return ONLY the JSON object.".into());
        }
        "campaign_copy" => {
            let spec = format(asset_format(raw, &options)).unwrap_or(&FORMATS[0]);
            lines.push("You are a senior copywriter. Write 3 alternative copy options for ONE campaign asset, each from a different angle (e.g. benefit, emotion, curiosity, social proof only if the brief gives it, offer only if the brief gives one).".into());
            lines.extend(context_lines(&options));
            lines.push(format!("Format \"{}\" ({}, {}): {}", spec.id, spec.label, spec.aspect, spec.guide));
            lines.extend(COPY_RULES.iter().map(|r| r.to_string()));
            lines.push("Each option: \"angle\" (1-3 words), \"headline\", \"subline\" (\"\" if the format has none), \"cta\" (\"\" if the format has none).".into());
            lines.push("Return ONLY a JSON object: {\"options\": [{...}, {...}, {...}]}.".into());
        }
        _ => {}
    }
    lines.join("\n")
}

/// User message of a campaign action. `raw` is the app's `options` object.
pub(crate) fn user(action: &str, prompt: &str, raw: Option<&Value>) -> String {
    let asset = get(raw, "asset");
    match action {
        "campaign_plan" => format!("Brief:\n{prompt}"),
        "campaign_asset" => join_nonempty(
            &[
                campaign_listing(get(raw, "campaign")),
                match asset.filter(|a| truthy(Some(a))) {
                    Some(a) => format!("Current asset:\n{}", crate::js::stringify(a)),
                    None => String::new(),
                },
                if !prompt.is_empty() {
                    format!("Change requested: {prompt}")
                } else if truthy(asset) {
                    "Write a fresh take on this asset.".into()
                } else {
                    "Write this new asset so it fits the campaign.".into()
                },
            ],
            "\n\n",
        ),
        "campaign_copy" => {
            let current = if truthy(asset) {
                // JSON.stringify drops properties that are `undefined`.
                let mut copy = Map::new();
                for key in ["headline", "subline", "cta"] {
                    if let Some(v) = get(asset, key) {
                        copy.insert(key.into(), v.clone());
                    }
                }
                format!("Current copy:\n{}", crate::js::stringify(&Value::Object(copy)))
            } else {
                String::new()
            };
            let direction = if prompt.is_empty() { String::new() } else { format!("Direction: {prompt}") };
            join_nonempty(&[campaign_listing(get(raw, "campaign")), current, direction], "\n\n")
        }
        _ => String::new(),
    }
}

/// One asset, normalized. (`normalizeAsset`)
fn normalize_asset(value: Option<&Value>, format: &str) -> Value {
    json!({
        "format": format,
        "headline": str_of(get(value, "headline"), 140),
        "subline": str_of(get(value, "subline"), 200),
        "cta": str_of(get(value, "cta"), 40),
        "layout": str_of(get(value, "layout"), 1200),
        "visual": str_of(get(value, "visual"), 1500),
        "caption": slice16(trim(&to_js_string_or_empty(get(value, "caption"))), 600).into_owned(),
    })
}

fn has_headline_or_visual(asset: &Value) -> bool {
    ["headline", "visual"].iter().any(|k| asset[*k].as_str().is_some_and(|s| !s.is_empty()))
}

/// Normalize the plan: one asset per requested format (in that order). (`parseCampaignPlan`)
pub(crate) fn parse_campaign_plan(value: Option<&Value>, options: &CampaignOptions) -> Option<Value> {
    let value = value.filter(|v| is_object(Some(v)))?;
    let v = Some(value);
    let list = array(get(v, "assets"));
    let ids: Vec<String> = list.iter().map(|a| str_of(get(Some(a), "format"), 20).to_lowercase()).collect();
    let mut used = vec![false; list.len()];
    let mut assets = Vec::new();
    for format in &options.formats {
        // Match by format id; otherwise take the next unused answer in order.
        let index = (0..list.len())
            .find(|&i| !used[i] && ids[i] == *format)
            .or_else(|| (0..list.len()).find(|&i| !used[i] && self::format(&ids[i]).is_none()));
        let Some(index) = index else { continue };
        used[index] = true;
        let asset = normalize_asset(Some(&list[index]), format);
        if has_headline_or_visual(&asset) {
            assets.push(asset);
        }
    }
    if assets.is_empty() {
        return None;
    }
    let empty = Value::Object(Map::new());
    let style = get(v, "style").filter(|s| is_object(Some(s))).unwrap_or(&empty);
    let s = Some(style);
    let palette: Vec<String> = array(get(s, "palette")).iter().map(|c| hex(Some(c))).filter(|c| !c.is_empty()).take(5).collect();
    let background_hex = Some(hex(get(s, "background_hex")))
        .filter(|h| !h.is_empty())
        .or_else(|| palette.first().cloned())
        .unwrap_or_else(|| "#111827".into());
    let palette = if palette.is_empty() { ["#111827", "#f97316", "#fde68a", "#f9fafb"].map(String::from).to_vec() } else { palette };
    let name = str_of(get(v, "name"), 60);
    Some(json!({
        "name": if name.is_empty() { "New campaign".to_string() } else { name },
        "tagline": str_of(get(v, "tagline"), 120),
        "style": {
            "name": str_of(get(s, "name"), 40),
            "background": str_of(get(s, "background"), 60),
            "backgroundHex": background_hex,
            "palette": palette,
            "typography": str_of(get(s, "typography"), 80),
            "motifs": str_of(coalesce(get(s, "motifs"), get(s, "shapes")), 80),
            "description": str_of(get(s, "description"), 1500),
        },
        "keyVisual": str_of(coalesce(get(v, "key_visual"), get(v, "keyVisual")), 1200),
        "assets": assets,
    }))
}

/// Normalize one written or rewritten asset. (`parseCampaignAsset`)
pub(crate) fn parse_campaign_asset(value: Option<&Value>, format: &str) -> Option<Value> {
    let inner = get(value, "asset").filter(|a| truthy(Some(a)) && is_object(Some(a)));
    let raw = inner.or(value).filter(|v| is_object(Some(v)))?;
    let asset = normalize_asset(Some(raw), format);
    has_headline_or_visual(&asset).then_some(asset)
}

/// Normalize copy options (up to 3). (`parseCampaignCopy`)
pub(crate) fn parse_campaign_copy(value: Option<&Value>) -> Option<Value> {
    let list = match get(value, "options") {
        Some(Value::Array(items)) => items.as_slice(),
        _ => array(value),
    };
    let options: Vec<Value> = list
        .iter()
        .map(|o| {
            let o = Some(o);
            json!({ "angle": str_of(get(o, "angle"), 30), "headline": str_of(get(o, "headline"), 140), "subline": str_of(get(o, "subline"), 200), "cta": str_of(get(o, "cta"), 40) })
        })
        .filter(|o| o["headline"].as_str().is_some_and(|h| !h.is_empty()))
        .take(3)
        .collect();
    (!options.is_empty()).then(|| json!({ "options": options }))
}

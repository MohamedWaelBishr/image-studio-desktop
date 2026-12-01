//! Port of the plugin's `lib/worksheet.js` (Worksheet Studio): the
//! `worksheet_plan` action, its prompt and answer parser.

use crate::js::{self, array, coalesce, get, is_object, num_to_string, round, str_of, to_js_string_or_empty, to_number, WS_CLASS};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

/// Options from the app, clamped. (`worksheetOptions` in worksheet.js)
#[derive(Debug, Clone)]
pub(crate) struct WorksheetOptions {
    pub pages: f64,
    pub language: String,
    pub title: String,
    pub subtitle: String,
}

pub(crate) fn worksheet_options(raw: Option<&Value>) -> WorksheetOptions {
    let pages = js::min(6.0, js::max(1.0, js::or_number(round(to_number(get(raw, "pages"))), 2.0)));
    let language = str_of(get(raw, "language"), 40);
    WorksheetOptions {
        pages,
        language: if language.is_empty() { "English".into() } else { language },
        title: str_of(get(raw, "title"), 80),
        subtitle: str_of(get(raw, "subtitle"), 80),
    }
}

impl WorksheetOptions {
    /// The options as the JSON object `worksheetOptions` returns (golden tests).
    #[cfg(test)]
    pub(crate) fn to_value(&self) -> Value {
        json!({ "pages": js::number_value(self.pages), "language": self.language, "title": self.title, "subtitle": self.subtitle })
    }
}

/// System prompt of `worksheet_plan`. `raw` is the app's `options` object.
pub(crate) fn system(raw: Option<&Value>) -> String {
    let options = worksheet_options(raw);
    [
        "You are an experienced primary-school teacher writing a printable, illustrated worksheet pack. An image model will draw every page from your questions exactly as you write them, so each question must be short and unambiguous.".to_string(),
        format!(
            "Write exactly {} page(s). Each page has 2-3 sections and 12-25 questions in total (fewer, simpler questions for younger grades). Each section practises one skill, in order of difficulty (warm-up first).",
            num_to_string(options.pages)
        ),
        format!("Write every word in {}.", options.language),
        "Question rules:".into(),
        "- Every question fits on one short line (at most 38 characters): no paragraphs, no multi-part questions, no pictures to draw, no tables.".into(),
        "- Mark each place the child writes the answer with the box character □ (one □ per answer; use 2 boxes only for \"write as a multiplication\": \"5 + 5 + 5 = □ × □\").".into(),
        "- Arithmetic uses the real signs ×, ÷, −, + and =. Fractions are written a/b.".into(),
        "- Never put the answer inside the question. Do not number the questions (the studio numbers them).".into(),
        "- Multiple choice: put the options in the line, e.g. \"Circle: cat / kat / catt\". True or false: \"The sun is a star. T / F\".".into(),
        "- \"answer\": the exact answer for the teacher's key (for 2 boxes: \"3 × 5\"). Solve every question yourself and re-check the arithmetic: a wrong key is worse than none.".into(),
        "Section \"title\": 2-5 words, child friendly (\"Warm-Up Recall\", \"Find the Missing Number\"). Section \"columns\": 3 when the questions are very short (like \"3 × 4 = □\") and the count is a multiple of 3, otherwise 2; 1 for longer lines.".into(),
        "Page \"heading\": a short label like \"Page 1 – Adding within 10\".".into(),
        if options.title.is_empty() {
            "Also write \"title\": the pack title, 2-4 catchy words (e.g. \"Maths Confidence Builder\").".into()
        } else {
            format!("The pack title is \"{}\" (keep it).", options.title)
        },
        if options.subtitle.is_empty() {
            "Also write \"subtitle\": a short ribbon line, e.g. \"Sheet 1 (Spelling)\".".into()
        } else {
            format!("The ribbon under the title is \"{}\" (keep it).", options.subtitle)
        },
        "Also write \"slogan\" (3 short words with \" • \" between them, e.g. \"Practice • Remember • Shine!\") and \"cover_art\" (20-40 words: friendly objects and props for the cover illustration that fit the topic; no words or letters in it).".into(),
        "Return ONLY a JSON object: {\"title\": \"...\", \"subtitle\": \"...\", \"slogan\": \"...\", \"cover_art\": \"...\", \"pages\": [{\"heading\": \"...\", \"sections\": [{\"title\": \"...\", \"columns\": 2, \"items\": [{\"q\": \"...\", \"answer\": \"...\"}]}]}]}.".into(),
    ]
    .join("\n")
}

/// User message of `worksheet_plan`.
pub(crate) fn user(prompt: &str) -> String {
    format!("What the pack should practise:\n{prompt}")
}

// A leading "1." or "a)" is the studio's job.
static NUMBERING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^\(?([0-9]{{1,2}}|[A-Za-z])[.)]{WS_CLASS}+")).expect("numbering pattern"));

/// Normalize a pack plan: pages with sections of `{ q, answer }`. (`parseWorksheetPlan`)
pub(crate) fn parse_worksheet_plan(value: Option<&Value>, options: &WorksheetOptions) -> Option<Value> {
    let value = value.filter(|v| is_object(Some(v)))?;
    let v = Some(value);
    let pages: Vec<Value> = array(get(v, "pages"))
        .iter()
        .enumerate()
        .map(|(i, page)| {
            let page = Some(page);
            let sections: Vec<Value> = array(get(page, "sections"))
                .iter()
                .map(|s| {
                    let s = Some(s);
                    let items: Vec<Value> = array(get(s, "items"))
                        .iter()
                        .map(|it| {
                            let q = match it {
                                Value::String(_) => str_of(Some(it), 120),
                                other => str_of(coalesce(get(Some(other), "q"), get(Some(other), "question")), 120),
                            };
                            let q = NUMBERING.replace(&q, "").into_owned();
                            let answer = str_of(Some(&Value::String(to_js_string_or_empty(get(Some(it), "answer")))), 80);
                            json!({ "q": q, "answer": answer })
                        })
                        .filter(|it| it["q"].as_str().is_some_and(|q| !q.is_empty()))
                        .take(16)
                        .collect();
                    let columns = js::min(3.0, js::max(1.0, js::or_number(round(to_number(get(s, "columns"))), 2.0)));
                    let title = str_of(get(s, "title"), 60);
                    json!({ "title": if title.is_empty() { "Practice".to_string() } else { title }, "columns": js::number_value(columns), "items": items })
                })
                .filter(|s| s["items"].as_array().is_some_and(|items| !items.is_empty()))
                .take(4)
                .collect();
            let heading = str_of(get(page, "heading"), 80);
            json!({ "heading": if heading.is_empty() { format!("Page {}", i + 1) } else { heading }, "sections": sections })
        })
        .filter(|p| p["sections"].as_array().is_some_and(|s| !s.is_empty()))
        .collect();
    let keep = js::slice_count(pages.len(), options.pages);
    let pages: Vec<Value> = pages.into_iter().take(keep).collect();
    if pages.is_empty() {
        return None;
    }
    let pick = |own: &str, key: &str, fallback: &str| {
        if !own.is_empty() {
            return own.to_string();
        }
        let from_answer = str_of(get(v, key), 80);
        if from_answer.is_empty() {
            fallback.to_string()
        } else {
            from_answer
        }
    };
    Some(json!({
        "title": pick(&options.title, "title", "Practice Pack"),
        "subtitle": pick(&options.subtitle, "subtitle", ""),
        "slogan": str_of(get(v, "slogan"), 80),
        "coverArt": str_of(coalesce(get(v, "cover_art"), get(v, "coverArt")), 600),
        "pages": pages,
    }))
}

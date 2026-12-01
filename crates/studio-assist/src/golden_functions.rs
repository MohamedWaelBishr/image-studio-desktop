//! Golden test for the pure helpers: replays `tests/fixtures/functions.json`,
//! recorded from the plugin by `scripts/golden/assist.mjs`.

use crate::{assist, campaign, deck, js, worksheet};
use serde_json::{json, Value};

fn fixtures(file: &str) -> Vec<Value> {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn text_arg(args: &[Value], index: usize) -> String {
    args.get(index).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn call(name: &str, args: &[Value]) -> Value {
    match name {
        "cleanPrompt" => assist::clean_prompt(&text_arg(args, 0)).into(),
        "parseJsonAnswer" => {
            let open = text_arg(args, 1).chars().next().unwrap_or('{');
            assist::parse_json_answer(&text_arg(args, 0), open).unwrap_or(Value::Null)
        }
        "parseVariations" => assist::parse_variations(&text_arg(args, 0)).into(),
        "describeSize" => assist::describe_size(args.first()).into(),
        "contextBlock" => {
            let refs = js::get(args.get(1), "refs");
            let refs = if refs.is_none() { true } else { js::truthy(refs) };
            assist::context_block(args.first(), refs).into()
        }
        "liftMath" => {
            let math: Vec<String> = js::array(args.get(1)).iter().filter_map(|m| m.as_str().map(String::from)).collect();
            let (content, math) = deck::lift_math(&text_arg(args, 0), &math);
            json!({ "content": content, "math": math })
        }
        "mathList" => deck::math_list(args.first()).into(),
        "deckOptions" => deck::deck_options(args.first()).to_value(),
        "campaignOptions" => campaign::campaign_options(args.first()).to_value(),
        "worksheetOptions" => worksheet::worksheet_options(args.first()).to_value(),
        other => panic!("no Rust binding for {other}"),
    }
}

#[test]
fn helpers_match_the_plugin() {
    check("functions.json");
}

/// Seeded random inputs recorded from the plugin (`scripts/golden/assist.mjs`).
#[test]
fn fuzzed_helpers_match_the_plugin() {
    check("fuzz-functions.json");
}

fn check(file: &str) {
    let cases = fixtures(file);
    assert!(!cases.is_empty());
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["fn"].as_str().unwrap_or_default();
        let args = case["args"].as_array().cloned().unwrap_or_default();
        let actual = call(name, &args);
        let expected = &case["out"];
        // Compare as `JSON.stringify` prints: key order and JS number formatting count.
        if js::stringify(&actual) != js::stringify(expected) {
            failures.push(format!("{name}({})\n  expected: {expected}\n  actual:   {actual}", Value::Array(args)));
        }
    }
    assert!(failures.is_empty(), "{file}: {} of {} helper cases differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
}

//! Golden tests: `vision.rs` must answer exactly like the plugin's `lib/vision.js`.
//!
//! Fixtures come from `scripts/golden/vision.mjs` (run it again after changing
//! the plugin, then fix any difference here).

use serde_json::Value;
use studio_codex::vision::{parse_vision, vision_request, VISION_BATCH};

fn fixtures() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/vision.json");
    let text = std::fs::read_to_string(path).expect("fixture file (run scripts/golden/vision.mjs)");
    serde_json::from_str(&text).expect("fixture JSON")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_else(|| panic!("fixture field {key} is not a string"))
}

#[test]
fn batch_size_matches() {
    assert_eq!(fixtures()["visionBatch"].as_u64(), Some(VISION_BATCH as u64));
}

#[test]
fn requests_match_plugin() {
    let fixtures = fixtures();
    let requests = fixtures["requests"].as_array().expect("requests");
    assert!(requests.len() > 100);
    let mut failures = Vec::new();
    for case in requests {
        let slides = fixtures["slideSets"][text(case, "set")].as_array().expect("slide set");
        let (prompt, schema) = vision_request(text(case, "kind"), slides, text(case, "style"), text(case, "media"));
        if prompt != text(case, "prompt") {
            failures.push(format!("{}: prompt differs\n--- js\n{}\n--- rust\n{}", text(case, "name"), text(case, "prompt"), prompt));
        }
        // Compare the serialized schema so key order (written to --output-schema) matches too.
        let schema_text = serde_json::to_string(&schema).expect("schema JSON");
        if schema_text != text(case, "schema") {
            failures.push(format!("{}: schema differs\n--- js\n{}\n--- rust\n{}", text(case, "name"), text(case, "schema"), schema_text));
        }
    }
    assert!(failures.is_empty(), "{} of {} requests differ:\n{}", failures.len(), requests.len(), failures.join("\n\n"));
}

#[test]
fn parses_match_plugin() {
    let fixtures = fixtures();
    let parses = fixtures["parses"].as_array().expect("parses");
    assert!(parses.len() > 100);
    let mut failures = Vec::new();
    for case in parses {
        let count = case["count"].as_u64().expect("count") as usize;
        let got = parse_vision(text(case, "kind"), &case["answer"], count);
        let got_text = serde_json::to_string(&got).expect("result JSON");
        let want_text = serde_json::to_string(&case["result"]).expect("fixture JSON");
        if got_text != want_text {
            failures.push(format!("{} / count {} / {}\n--- js\n{want_text}\n--- rust\n{got_text}", text(case, "kind"), count, case["answer"]));
        }
    }
    assert!(failures.is_empty(), "{} of {} parses differ:\n{}", failures.len(), parses.len(), failures.join("\n\n"));
}

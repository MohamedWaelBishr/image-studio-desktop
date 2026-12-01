//! Import text from a web page or a PDF (port of `lib/importer.js`).
//!
//! "Outline from a document" turns a web page or a PDF into plain text the
//! text model can build a deck from. Web fetches only reach public hosts:
//! every hop's host is resolved first, private addresses are refused, and the
//! request is then pinned to the checked addresses so a second DNS answer
//! cannot point it somewhere else (DNS rebinding): its resolver knows only
//! the checked name and refuses any other.
//!
//! The plugin shelled out to poppler's `pdftotext`; this port uses the
//! pure-Rust `pdf-extract` crate instead (see [`pdf_text`] and `pdf.rs`).

use crate::jsstr::{js_trim, utf16_len, utf16_prefix, JS_SPACE_CLASS};
use base64::Engine as _;
use futures::StreamExt;
use regex::Regex;
use reqwest::header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, USER_AGENT};
use reqwest::Url;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;
use studio_core::{CancellationToken, StudioError, StudioResult};

/// Longest text returned, in UTF-16 code units like the plugin's `text.length`
/// (`MAX_IMPORT_CHARS`, importer.js:12).
pub const MAX_IMPORT_CHARS: usize = 120_000;
/// Largest page or PDF fetched (`MAX_FETCH_BYTES`, importer.js:13).
pub const MAX_FETCH_BYTES: u64 = 8 * 1024 * 1024;
/// Whole-import time limit (the route's `AbortSignal.timeout(30_000)`, index.js:1113).
pub const IMPORT_TIMEOUT: Duration = Duration::from_secs(30);
/// Time limit for reading one PDF (the `pdftotext` kill timer, importer.js:126).
pub const PDF_TIMEOUT: Duration = Duration::from_secs(60);
/// Redirects followed before giving up (importer.js:82).
const MAX_REDIRECTS: usize = 4;

const ACCEPT_VALUE: &str = "text/html,application/xhtml+xml,text/plain,application/pdf;q=0.9,*/*;q=0.5";
const USER_AGENT_VALUE: &str = "Mozilla/5.0 (Image Studio)";
/// Message of the `TimeoutError` the plugin's fetch rejected with.
const TIMEOUT_MESSAGE: &str = "The operation was aborted due to timeout";
/// Message of the `TypeError` the plugin's fetch rejected with on network errors.
const FETCH_FAILED: &str = "fetch failed";
const TOO_LARGE: &str = "The page is larger than 8 MB";
const NO_TEXT_LAYER: &str = "The PDF has no text layer (it may be scanned images)";

// ---------------------------------------------------------------------------
// Private addresses
// ---------------------------------------------------------------------------

/// `isPrivateAddress` (importer.js:16): true for loopback, private, link-local,
/// CGNAT, benchmark, multicast and other non-public addresses, and for
/// anything that is not an IP address at all. Square brackets are ignored.
pub fn is_private_address(address: &str) -> bool {
    let lower = address.to_ascii_lowercase();
    let ip = lower.strip_prefix('[').unwrap_or(&lower);
    let ip = ip.strip_suffix(']').unwrap_or(ip);
    match ip.parse::<IpAddr>() {
        Ok(ip) => is_private_ip(ip),
        Err(_) => true,
    }
}

/// [`is_private_address`] for a parsed address.
///
/// IPv4 uses the plugin's exact ranges. IPv6 is checked on the parsed value,
/// so an IPv4-mapped address is judged by its IPv4 part in every notation
/// (`::ffff:127.0.0.1` and `::ffff:7f00:1` alike; the plugin's string check
/// only caught the dotted form), as are IPv4-compatible (`::a.b.c.d`) and
/// NAT64 (`64:ff9b::a.b.c.d`) addresses.
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 0
                || a == 10
                || a == 127
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 224
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() {
                return true;
            }
            let segments = v6.segments();
            let embedded = || {
                let [.., hi, lo] = segments;
                Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
            };
            // ::ffff:a.b.c.d (mapped), ::a.b.c.d (compatible), 64:ff9b::a.b.c.d (NAT64).
            if segments[..5] == [0; 5] && (segments[5] == 0xffff || segments[5] == 0)
                || segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
            {
                return is_private_ip(IpAddr::V4(embedded()));
            }
            let first = segments[0];
            // fc00::/7 unique local, fe80::/10 link-local, ff00::/8 multicast.
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80 || (first & 0xff00) == 0xff00
        }
    }
}

// ---------------------------------------------------------------------------
// HTML to text
// ---------------------------------------------------------------------------

/// Title and readable text of an HTML page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlText {
    pub title: String,
    pub text: String,
}

/// Case-insensitive (ASCII only, like a non-Unicode JavaScript `/i`) pattern.
fn ci(pattern: &str) -> String {
    format!("(?i-u:{pattern})")
}

fn regex(pattern: &str) -> Regex {
    // Every pattern is a compile-time constant covered by the tests.
    Regex::new(pattern).unwrap_or_else(|error| panic!("invalid built-in regex {pattern}: {error}"))
}

static TITLE: LazyLock<Regex> = LazyLock::new(|| regex(&format!(r"<{}[^>]*>((?s:.)*?)</{}>", ci("title"), ci("title"))));
/// `<(script|style|...)[\s\S]*?<\/\1>`: the back-reference is expanded into one
/// alternative per tag, which matches the same text (leftmost-first, lazy).
static HIDDEN_BLOCKS: LazyLock<Regex> = LazyLock::new(|| {
    let tags = ["script", "style", "noscript", "svg", "template", "iframe", "title", "head"];
    let alternatives: Vec<String> = tags.iter().map(|tag| format!("<{}(?s:.)*?</{}>", ci(tag), ci(tag))).collect();
    regex(&alternatives.join("|"))
});
static COMMENTS: LazyLock<Regex> = LazyLock::new(|| regex(r"<!--(?s:.)*?-->"));
static BREAKS: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!("<{}[^>]*>", ci("br|/p|/div|/li|/h[1-6]|/tr|/section|/article"))));
static LIST_ITEMS: LazyLock<Regex> = LazyLock::new(|| regex(&format!("<{}[^>]*>", ci("li"))));
static TAGS: LazyLock<Regex> = LazyLock::new(|| regex(r"<[^>]+>"));
static ENTITIES: LazyLock<Regex> = LazyLock::new(|| regex(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);"));
static INLINE_SPACE: LazyLock<Regex> = LazyLock::new(|| regex(r"[ \t\x0C\x0B]+"));
static TABS_AND_SPACES: LazyLock<Regex> = LazyLock::new(|| regex(r"[ \t]+"));
static SPACED_NEWLINE: LazyLock<Regex> = LazyLock::new(|| regex(r" *\n *"));
static BLANK_LINES: LazyLock<Regex> = LazyLock::new(|| regex(r"\n{3,}"));
static ANY_SPACE: LazyLock<Regex> = LazyLock::new(|| regex(&format!("{JS_SPACE_CLASS}+")));
/// `/<html|<body|<p[\s>]/i` (importer.js:98).
static LOOKS_LIKE_HTML: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!("<{}|<{}|<{}(?:{JS_SPACE_CLASS}|>)", ci("html"), ci("body"), ci("p"))));
/// `/^localhost$|\.localhost$|\.local$|\.internal$/i` (importer.js:34).
static LOCAL_NAME: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!(r"^{}$|\.{}$|\.{}$|\.{}$", ci("localhost"), ci("localhost"), ci("local"), ci("internal"))));

/// `htmlToText` (importer.js:41): readable text of an HTML page with scripts,
/// styles and markup removed. Output is byte-identical to the plugin's
/// (checked against golden fixtures produced by the JavaScript function).
pub fn html_to_text(html: &str) -> HtmlText {
    let title = TITLE.captures(html).and_then(|c| c.get(1)).map(|m| js_trim(m.as_str())).unwrap_or("");
    let body = HIDDEN_BLOCKS.replace_all(html, " ");
    let body = COMMENTS.replace_all(&body, " ");
    let body = BREAKS.replace_all(&body, "\n");
    let body = LIST_ITEMS.replace_all(&body, "\n- ");
    let body = TAGS.replace_all(&body, " ");
    let text = decode_entities(&body);
    let text = INLINE_SPACE.replace_all(&text, " ");
    let text = SPACED_NEWLINE.replace_all(&text, "\n");
    let text = BLANK_LINES.replace_all(&text, "\n\n");
    let title = decode_entities(title);
    HtmlText { title: ANY_SPACE.replace_all(&title, " ").into_owned(), text: js_trim(&text).to_owned() }
}

/// `decodeEntities` (importer.js:53).
///
/// The result is assembled as UTF-16 so that two numeric entities forming a
/// surrogate pair (`&#xD83D;&#xDE00;`) decode to one character, as they do in
/// JavaScript. A lone surrogate, which JavaScript would keep, becomes U+FFFD.
fn decode_entities(text: &str) -> String {
    let mut out: Vec<u16> = Vec::with_capacity(text.len());
    let mut last = 0;
    for captures in ENTITIES.captures_iter(text) {
        let (Some(whole), Some(entity)) = (captures.get(0), captures.get(1)) else { continue };
        out.extend(text[last..whole.start()].encode_utf16());
        last = whole.end();
        let entity = entity.as_str();
        if let Some(number) = entity.strip_prefix('#') {
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => parse_code_point(hex, 16),
                None => parse_code_point(number, 10),
            };
            match code {
                Some(code) if code > 0 && code < 0x11_0000 => push_code_point(&mut out, code),
                _ => out.extend(whole.as_str().encode_utf16()),
            }
            continue;
        }
        match named_entity(&entity.to_ascii_lowercase()) {
            Some(replacement) => out.extend(replacement.encode_utf16()),
            None => out.extend(whole.as_str().encode_utf16()),
        }
    }
    out.extend(text[last..].encode_utf16());
    String::from_utf16_lossy(&out)
}

/// The value of a run of digits, or `None` when it is far beyond Unicode.
fn parse_code_point(digits: &str, radix: u32) -> Option<u32> {
    let significant = digits.trim_start_matches('0');
    if significant.len() > 8 {
        return None;
    }
    if significant.is_empty() {
        return Some(0);
    }
    u32::from_str_radix(significant, radix).ok()
}

/// `String.fromCodePoint(code)` appended as UTF-16 (surrogates kept as code units).
fn push_code_point(out: &mut Vec<u16>, code: u32) {
    match char::from_u32(code) {
        Some(c) => {
            let mut buffer = [0u16; 2];
            out.extend_from_slice(c.encode_utf16(&mut buffer));
        }
        // 0xD800..=0xDFFF: a single surrogate code unit.
        None => out.push(code as u16),
    }
}

/// The plugin's entity table, looked up on a plain JavaScript object: `constructor`
/// is inherited from `Object.prototype`, so `&constructor;` became the source text
/// of the `Object` function. Kept for byte-identical output.
fn named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "rsquo" => "\u{2019}",
        "lsquo" => "\u{2018}",
        "rdquo" => "\u{201D}",
        "ldquo" => "\u{201C}",
        "constructor" => "function Object() { [native code] }",
        _ => return None,
    })
}

/// `clip` (importer.js:64): at most [`MAX_IMPORT_CHARS`] UTF-16 code units.
fn clip(text: &str) -> (String, bool) {
    if utf16_len(text) > MAX_IMPORT_CHARS {
        (utf16_prefix(text, MAX_IMPORT_CHARS).to_owned(), true)
    } else {
        (text.to_owned(), false)
    }
}

// ---------------------------------------------------------------------------
// URL import
// ---------------------------------------------------------------------------

/// Test hooks for [`import_url_with`].
#[derive(Debug, Clone, Default)]
struct ImportOptions {
    /// Treat loopback addresses on this port as public (local test servers only).
    allow_loopback_port: Option<u16>,
}

impl ImportOptions {
    fn refuses(&self, ip: IpAddr, port: u16) -> bool {
        if self.allow_loopback_port == Some(port) && ip.is_loopback() {
            return false;
        }
        is_private_ip(ip)
    }
}

fn bad_request(message: impl Into<String>) -> StudioError {
    StudioError::status(400, message)
}

/// A domain and the checked addresses its request must connect to.
type Pin = (String, Vec<SocketAddr>);

/// `assertPublic` (importer.js:31). Returns the addresses to pin the request to
/// when the host is a name (an IP literal needs no lookup).
async fn assert_public(url: &Url, options: &ImportOptions) -> StudioResult<Option<Pin>> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad_request("Only http and https links can be imported"));
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let private = || bad_request("Local or private network addresses cannot be imported");
    match url.host() {
        Some(url::Host::Ipv4(ip)) => {
            if options.refuses(IpAddr::V4(ip), port) {
                return Err(private());
            }
            Ok(None)
        }
        Some(url::Host::Ipv6(ip)) => {
            if options.refuses(IpAddr::V6(ip), port) {
                return Err(private());
            }
            Ok(None)
        }
        Some(url::Host::Domain(domain)) => {
            if LOCAL_NAME.is_match(domain) {
                return Err(bad_request("Local addresses cannot be imported"));
            }
            let addresses: Vec<SocketAddr> = match tokio::net::lookup_host((domain, port)).await {
                Ok(found) => found.collect(),
                Err(error) => {
                    tracing::debug!("import: cannot resolve {domain}: {error}");
                    Vec::new()
                }
            };
            if addresses.is_empty() {
                return Err(bad_request(format!("Cannot find {domain}")));
            }
            if addresses.iter().any(|address| options.refuses(address.ip(), port)) {
                return Err(private());
            }
            Ok(Some((domain.to_owned(), addresses)))
        }
        None => Err(bad_request("Cannot find ")),
    }
}

/// The only DNS an import request may use: it answers the pinned name with
/// the addresses [`assert_public`] checked and refuses every other name, so
/// a request can never reach an address that was not checked (fails closed).
#[derive(Debug)]
struct PinnedDns(Option<Pin>);

impl reqwest::dns::Resolve for PinnedDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let answer: Result<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>> = match &self.0 {
            Some((domain, addresses)) if name.as_str().eq_ignore_ascii_case(domain) => {
                Ok(Box::new(addresses.clone().into_iter()))
            }
            _ => Err(format!("{} was not checked before the request", name.as_str()).into()),
        };
        Box::pin(std::future::ready(answer))
    }
}

/// One request that cannot follow redirects, cannot use a proxy, and connects
/// only to the pinned addresses.
async fn fetch_once(url: &Url, pin: Option<Pin>) -> StudioResult<reqwest::Response> {
    // Node's fetch refuses these before connecting (no status: the route answers 502).
    if !url.username().is_empty() || url.password().is_some() {
        return Err(StudioError::new(format!("Request cannot be constructed from a URL that includes credentials: {url}")));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(IMPORT_TIMEOUT)
        .dns_resolver(std::sync::Arc::new(PinnedDns(pin)))
        .build()
        .map_err(|error| StudioError::new(error.to_string()))?;
    client
        .get(url.clone())
        .header(ACCEPT, ACCEPT_VALUE)
        .header(USER_AGENT, USER_AGENT_VALUE)
        .send()
        .await
        .map_err(|error| {
            tracing::debug!("import: fetching {url} failed: {error}");
            StudioError::new(FETCH_FAILED)
        })
}

/// The body, refusing more than [`MAX_FETCH_BYTES`].
async fn read_capped(response: reqwest::Response) -> StudioResult<Vec<u8>> {
    let declared = header_text(&response, CONTENT_LENGTH).trim().parse::<u64>().unwrap_or(0);
    if declared > MAX_FETCH_BYTES {
        return Err(StudioError::status(413, TOO_LARGE));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            tracing::debug!("import: reading the body failed: {error}");
            StudioError::new(FETCH_FAILED)
        })?;
        if (body.len() + chunk.len()) as u64 > MAX_FETCH_BYTES {
            return Err(StudioError::status(413, TOO_LARGE));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn header_text(response: &reqwest::Response, name: reqwest::header::HeaderName) -> String {
    response.headers().get(name).map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()).unwrap_or_default()
}

/// `decodeURIComponent`: percent-decodes UTF-8, failing like JavaScript's
/// `URIError` on a broken escape or invalid UTF-8.
fn decode_uri_component(text: &str) -> StudioResult<String> {
    let malformed = || StudioError::new("URI malformed");
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3).ok_or_else(malformed)?;
            let hex = std::str::from_utf8(hex).map_err(|_| malformed())?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| malformed())?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| malformed())
}

/// `url.hostname` as JavaScript shows it (IPv6 in brackets).
fn hostname(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

async fn fetch_and_convert(raw: &str, cancel: &CancellationToken, options: &ImportOptions) -> StudioResult<Value> {
    let mut url = Url::parse(js_trim(raw)).map_err(|_| bad_request("That is not a valid link"))?;
    let mut hop = 0;
    let response = loop {
        let pin = assert_public(&url, options).await?;
        let response = fetch_once(&url, pin).await?;
        let status = response.status().as_u16();
        let location = response.headers().get(LOCATION).map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        // `if (status is 3xx && location)`: an empty Location is no redirect.
        match location.filter(|location| !location.is_empty()) {
            Some(location) if (300..400).contains(&status) => {
                if hop >= MAX_REDIRECTS {
                    return Err(bad_request("Too many redirects"));
                }
                url = url.join(&location).map_err(|_| StudioError::new("Invalid URL"))?;
                hop += 1;
            }
            _ => break response,
        }
    };
    let status = response.status();
    if !status.is_success() {
        return Err(StudioError::status(502, format!("The page answered {}", status.as_u16())));
    }
    let content_type = header_text(&response, CONTENT_TYPE).to_lowercase();
    let body = read_capped(response).await?;
    if content_type.contains("pdf") || body.starts_with(b"%PDF-") {
        let last = url.path().rsplit('/').next().unwrap_or_default();
        let title = decode_uri_component(last)?;
        let title = if title.is_empty() { hostname(&url) } else { title };
        let (text, truncated) = clip(&pdf_text(body, cancel.clone()).await?);
        return Ok(json!({ "title": title, "text": text, "truncated": truncated }));
    }
    let text = String::from_utf8_lossy(&body);
    if content_type.contains("html") || LOOKS_LIKE_HTML.is_match(utf16_prefix(&text, 4000)) {
        let page = html_to_text(&text);
        let title = if page.title.is_empty() { hostname(&url) } else { page.title };
        let (text, truncated) = clip(&page.text);
        return Ok(json!({ "title": title, "text": text, "truncated": truncated }));
    }
    let (text, truncated) = clip(js_trim(&text));
    Ok(json!({ "title": hostname(&url), "text": text, "truncated": truncated }))
}

async fn import_url_with(url: &str, cancel: CancellationToken, options: &ImportOptions) -> StudioResult<Value> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(StudioError::cancelled()),
        result = tokio::time::timeout(IMPORT_TIMEOUT, fetch_and_convert(url, &cancel, options)) => {
            result.unwrap_or_else(|_| Err(StudioError::new(TIMEOUT_MESSAGE)))
        }
    }
}

/// `importUrl(url)` (importer.js:69): fetch a public http(s) page or PDF and
/// return `{ title, text, truncated }`.
///
/// Errors (status, message) match the plugin: 400 for a bad or non-http(s)
/// link, local names, private addresses, unknown hosts and more than 4
/// redirects; 502 when the page answers non-2xx; 413 above 8 MB; 422 when a
/// PDF cannot be read. Network failures carry no status (the route answers
/// 502). The whole import is limited to [`IMPORT_TIMEOUT`]; cancelling
/// `cancel` (or dropping the future) stops it.
pub async fn import_url(url: &str, cancel: CancellationToken) -> StudioResult<Value> {
    import_url_with(url, cancel, &ImportOptions::default()).await
}

// ---------------------------------------------------------------------------
// PDF import
// ---------------------------------------------------------------------------

/// `Buffer.from(text, 'base64')`: lenient like Node (ignores characters outside
/// the alphabet, accepts the URL-safe alphabet and missing padding, stops at `=`).
fn decode_base64_lenient(text: &str) -> Vec<u8> {
    let mut clean: Vec<u8> = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'=' => break,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => clean.push(byte),
            b'-' => clean.push(b'+'),
            b'_' => clean.push(b'/'),
            _ => {}
        }
    }
    // A single leftover character carries no full byte.
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(&clean).unwrap_or_default()
}

/// `importPdf(base64)` (importer.js:149): extract the text of a PDF sent as
/// base64 or a data URL. Returns `{ text, truncated }`; 400 when the bytes are
/// not a PDF, 422 when it cannot be read or has no text layer.
pub async fn import_pdf(base64: &str, cancel: CancellationToken) -> StudioResult<Value> {
    let payload = match base64.strip_prefix("data:").and_then(|rest| rest.split_once(',')) {
        Some((_, data)) => data.to_owned(),
        None => base64.to_owned(),
    };
    let bytes = tokio::task::spawn_blocking(move || decode_base64_lenient(&payload))
        .await
        .map_err(|error| StudioError::new(error.to_string()))?;
    if !bytes.starts_with(b"%PDF-") {
        return Err(bad_request("That file is not a PDF"));
    }
    let (text, truncated) = clip(&pdf_text(bytes, cancel).await?);
    Ok(json!({ "text": text, "truncated": truncated }))
}

/// `pdfText` (importer.js:116): the text of a PDF, cleaned like the plugin's.
///
/// The plugin ran `pdftotext -layout`; this port uses the pure-Rust
/// `pdf-extract` crate behind a sanitizer, in a separate worker process when
/// the executable called [`crate::pdf_worker_entry`] (see `pdf.rs`). Reading
/// is limited to [`PDF_TIMEOUT`]; a worker is killed on timeout, cancel or
/// drop. Errors: 422 when the PDF cannot be read (`The PDF could not be
/// read[: detail]`) or has no text layer, 499 when cancelled.
///
/// Quality versus `pdftotext -layout`: words and paragraphs come out in content
/// stream order rather than laid out by position, so multi-column pages can
/// interleave and table columns are not aligned; text in fonts without a
/// usable Unicode mapping may come out wrong or empty. Ordinary text PDFs read
/// the same after the plugin's whitespace cleanup.
pub async fn pdf_text(bytes: Vec<u8>, cancel: CancellationToken) -> StudioResult<String> {
    let raw = crate::pdf::extract(bytes, &cancel, PDF_TIMEOUT).await?;
    let text = tokio::task::spawn_blocking(move || clean_pdf_text(&raw))
        .await
        .map_err(|error| StudioError::new(error.to_string()))?;
    if text.is_empty() {
        return Err(StudioError::status(422, NO_TEXT_LAYER));
    }
    Ok(text)
}

/// The plugin's cleanup of `pdftotext` output (importer.js:140).
fn clean_pdf_text(raw: &str) -> String {
    let text = raw.replace('\u{0C}', "\n");
    let text = TABS_AND_SPACES.replace_all(&text, " ");
    let text = SPACED_NEWLINE.replace_all(&text, "\n");
    let text = BLANK_LINES.replace_all(&text, "\n\n");
    js_trim(&text).to_owned()
}

#[cfg(test)]
mod tests;

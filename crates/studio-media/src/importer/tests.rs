use super::*;
use crate::test_support::{make_pdf, serve};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::get;
use axum::Router;

#[derive(serde::Deserialize)]
struct Golden {
    html: String,
    title: String,
    text: String,
}

/// Outputs of the plugin's JavaScript `htmlToText`, made by
/// `tests/fixtures/gen_html_fixtures.mjs`.
#[test]
fn html_to_text_matches_the_plugin_byte_for_byte() {
    let cases: Vec<Golden> = serde_json::from_str(include_str!("../../tests/fixtures/html_to_text.json")).unwrap();
    assert!(cases.len() > 100);
    for (index, case) in cases.iter().enumerate() {
        let got = html_to_text(&case.html);
        assert_eq!(got.title, case.title, "title of case {index}: {:?}", case.html);
        assert_eq!(got.text, case.text, "text of case {index}: {:?}", case.html);
    }
}

#[test]
fn lone_surrogate_entity_becomes_replacement_character() {
    assert_eq!(html_to_text("a&#xD800;b").text, "a\u{FFFD}b");
}

#[test]
fn private_address_table() {
    let table: &[(&str, bool)] = &[
        ("0.0.0.0", true),
        ("0.1.2.3", true),
        ("10.1.2.3", true),
        ("127.0.0.1", true),
        ("127.255.255.254", true),
        ("100.63.255.255", false),
        ("100.64.0.1", true),
        ("100.127.255.255", true),
        ("100.128.0.0", false),
        ("169.254.169.254", true),
        ("169.253.0.1", false),
        ("172.15.0.1", false),
        ("172.16.0.1", true),
        ("172.31.255.255", true),
        ("172.32.0.1", false),
        ("192.168.1.1", true),
        ("192.169.1.1", false),
        ("198.18.0.1", true),
        ("198.19.255.255", true),
        ("198.20.0.1", false),
        ("224.0.0.1", true),
        ("255.255.255.255", true),
        ("8.8.8.8", false),
        ("1.1.1.1", false),
        ("93.184.216.34", false),
        ("::", true),
        ("::1", true),
        ("[::1]", true),
        ("::ffff:127.0.0.1", true),
        ("::FFFF:127.0.0.1", true),
        ("[::ffff:10.0.0.1]", true),
        ("::ffff:7f00:1", true),
        ("::ffff:8.8.8.8", false),
        ("::ffff:808:808", false),
        ("::127.0.0.1", true),
        ("64:ff9b::7f00:1", true),
        ("64:ff9b::808:808", false),
        ("fc00::1", true),
        ("fd12:3456::1", true),
        ("fe80::1", true),
        ("febf::1", true),
        ("fec0::1", false),
        ("ff02::1", true),
        ("2001:4860:4860::8888", false),
        ("2606:4700::1111", false),
        ("localhost", true),
        ("example.com", true),
        ("", true),
        ("1.2.3", true),
        ("01.2.3.4", true),
        ("256.1.1.1", true),
    ];
    for (address, private) in table {
        assert_eq!(is_private_address(address), *private, "{address}");
    }
}

#[test]
fn uri_component_decoding() {
    assert_eq!(decode_uri_component("My%20Deck.pdf").unwrap(), "My Deck.pdf");
    assert_eq!(decode_uri_component("caf%C3%A9").unwrap(), "café");
    assert_eq!(decode_uri_component("%E0%A4%A").unwrap_err().message, "URI malformed");
    assert_eq!(decode_uri_component("%FF").unwrap_err().message, "URI malformed");
    assert_eq!(decode_uri_component("%zz").unwrap_err().message, "URI malformed");
}

#[test]
fn lenient_base64() {
    assert_eq!(decode_base64_lenient("JVBERi0="), b"%PDF-");
    assert_eq!(decode_base64_lenient("JVBE\nRi0"), b"%PDF-");
    assert_eq!(decode_base64_lenient("_-8"), vec![0xff, 0xef]);
    assert_eq!(decode_base64_lenient("QQ=junk"), b"A");
    assert!(decode_base64_lenient("").is_empty());
}

#[test]
fn clip_counts_utf16_units() {
    let short = "x".repeat(MAX_IMPORT_CHARS);
    assert_eq!(clip(&short), (short.clone(), false));
    let long = format!("{}😀", "x".repeat(MAX_IMPORT_CHARS - 1));
    let (text, truncated) = clip(&long);
    assert!(truncated);
    assert_eq!(text.len(), MAX_IMPORT_CHARS - 1);
}

#[test]
fn pdf_cleanup_matches_the_plugin() {
    assert_eq!(clean_pdf_text("  Title  \u{0C}\n\n\n\nBody\t\ttext \n more  "), "Title\n\nBody text\nmore");
}

async fn error_of(url: &str) -> StudioError {
    import_url(url, CancellationToken::new()).await.unwrap_err()
}

#[tokio::test]
async fn refuses_bad_and_private_links() {
    let cases = [
        ("not a link", "That is not a valid link"),
        ("ftp://example.com/file", "Only http and https links can be imported"),
        ("file:///etc/passwd", "Only http and https links can be imported"),
        ("http://localhost:8080/", "Local addresses cannot be imported"),
        ("http://app.LOCALHOST/", "Local addresses cannot be imported"),
        ("http://printer.local/", "Local addresses cannot be imported"),
        ("http://metadata.google.internal/", "Local addresses cannot be imported"),
        ("http://127.0.0.1/", "Local or private network addresses cannot be imported"),
        ("http://0x7f.1/", "Local or private network addresses cannot be imported"),
        ("http://2130706433/", "Local or private network addresses cannot be imported"),
        ("http://[::1]/", "Local or private network addresses cannot be imported"),
        ("http://[::ffff:127.0.0.1]/", "Local or private network addresses cannot be imported"),
        ("http://169.254.169.254/latest/meta-data", "Local or private network addresses cannot be imported"),
        ("https://192.168.0.1/", "Local or private network addresses cannot be imported"),
    ];
    for (url, message) in cases {
        let error = error_of(url).await;
        assert_eq!((error.status, error.message.as_str()), (Some(400), message), "{url}");
    }
    let error = error_of("http://no-such-host.invalid/").await;
    assert_eq!((error.status, error.message.as_str()), (Some(400), "Cannot find no-such-host.invalid"));
}

#[tokio::test]
async fn cancel_stops_the_import() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = import_url("https://example.com/", cancel).await.unwrap_err();
    assert!(error.is_cancelled());
}

/// A local site; loopback is allowed only for its own port.
async fn site() -> (String, ImportOptions) {
    let long = "word ".repeat(30_000);
    let router = Router::new()
        .route(
            "/page",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    "<html><head><title>My &amp; Page</title></head><body><p>Hello</p><ul><li>a</li></ul></body></html>",
                )
            }),
        )
        .route("/untitled", get(|| async { ([(header::CONTENT_TYPE, "text/html")], "<p>No title</p>") }))
        .route("/sniffed", get(|| async { ([(header::CONTENT_TYPE, "application/octet-stream")], "  <P>sniffed html</P> ") }))
        .route("/plain", get(|| async { ([(header::CONTENT_TYPE, "text/plain")], "  just text <b>kept</b>  \n") }))
        .route("/long", get(move || async move { ([(header::CONTENT_TYPE, "text/plain")], long) }))
        .route("/missing", get(|| async { StatusCode::NOT_FOUND }))
        .route("/redirect", get(|| async { Redirect::temporary("/page") }))
        .route("/loop", get(|| async { Redirect::temporary("/loop") }))
        .route("/empty-location", get(|| async { (StatusCode::FOUND, [(header::LOCATION, "")]) }))
        .route(
            "/latin1",
            get(|| async { ([(header::CONTENT_TYPE, "text/plain")], vec![b'c', b'a', b'f', 0xe9, b' ', 0xe2, 0x82, b'A', b' ', 0xf0, 0x80, 0x80, b'!']) }),
        )
        .route("/to-private", get(|| async { Redirect::temporary("http://10.0.0.1/") }))
        .route("/to-other-port", get(|| async { Redirect::temporary("http://127.0.0.1:1/") }))
        .route("/big", get(|| async { vec![b'a'; (MAX_FETCH_BYTES + 1) as usize] }))
        .route(
            "/big-chunked",
            get(|| async {
                let chunk = bytes::Bytes::from(vec![b'a'; 1024 * 1024]);
                let stream = futures::stream::iter((0..9).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
                axum::body::Body::from_stream(stream).into_response()
            }),
        )
        .route(
            "/files/My%20Deck.pdf",
            get(|| async { ([(header::CONTENT_TYPE, "application/pdf")], make_pdf("Hello PDF world")) }),
        )
        .route("/files/", get(|| async { make_pdf("Sniffed by magic") }))
        .route("/scan.pdf", get(|| async { ([(header::CONTENT_TYPE, "application/pdf")], make_pdf("")) }))
        .route("/broken.pdf", get(|| async { ([(header::CONTENT_TYPE, "application/pdf")], "%PDF-1.4 nonsense") }))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }),
        );
    let address = serve(router).await;
    (format!("http://{address}"), ImportOptions { allow_loopback_port: Some(address.port()) })
}

async fn fetch(base: &str, options: &ImportOptions, path: &str) -> StudioResult<Value> {
    import_url_with(&format!("{base}{path}"), CancellationToken::new(), options).await
}

#[tokio::test]
async fn imports_pages_text_and_pdfs() {
    let (base, options) = site().await;
    let host = base.trim_start_matches("http://").split(':').next().unwrap().to_owned();

    let page = fetch(&base, &options, "/page").await.unwrap();
    assert_eq!(page, json!({ "title": "My & Page", "text": "Hello\n\n- a", "truncated": false }));
    assert_eq!(serde_json::to_string(&page).unwrap(), r#"{"title":"My & Page","text":"Hello\n\n- a","truncated":false}"#);

    let untitled = fetch(&base, &options, "/untitled").await.unwrap();
    assert_eq!(untitled["title"], host.as_str());
    assert_eq!(untitled["text"], "No title");

    assert_eq!(fetch(&base, &options, "/sniffed").await.unwrap()["text"], "sniffed html");
    assert_eq!(
        fetch(&base, &options, "/plain").await.unwrap(),
        json!({ "title": host, "text": "just text <b>kept</b>", "truncated": false })
    );

    let long = fetch(&base, &options, "/long").await.unwrap();
    assert_eq!(long["truncated"], true);
    assert_eq!(long["text"].as_str().unwrap().len(), MAX_IMPORT_CHARS);

    let redirected = fetch(&base, &options, "/redirect").await.unwrap();
    assert_eq!(redirected["title"], "My & Page");

    let pdf = fetch(&base, &options, "/files/My%20Deck.pdf").await.unwrap();
    assert_eq!(pdf["title"], "My Deck.pdf");
    assert_eq!(pdf["text"], "Hello PDF world");
    assert_eq!(pdf["truncated"], false);

    let sniffed = fetch(&base, &options, "/files/").await.unwrap();
    assert_eq!(sniffed["title"], host.as_str());
    assert_eq!(sniffed["text"], "Sniffed by magic");
}

#[tokio::test]
async fn import_errors_match_the_plugin() {
    let (base, options) = site().await;
    let cases = [
        ("/missing", Some(502), "The page answered 404"),
        ("/loop", Some(400), "Too many redirects"),
        ("/to-private", Some(400), "Local or private network addresses cannot be imported"),
        ("/to-other-port", Some(400), "Local or private network addresses cannot be imported"),
        ("/big", Some(413), "The page is larger than 8 MB"),
        ("/big-chunked", Some(413), "The page is larger than 8 MB"),
        ("/scan.pdf", Some(422), NO_TEXT_LAYER),
    ];
    for (path, status, message) in cases {
        let error = fetch(&base, &options, path).await.unwrap_err();
        assert_eq!((error.status, error.message.as_str()), (status, message), "{path}");
    }
    let broken = fetch(&base, &options, "/broken.pdf").await.unwrap_err();
    assert_eq!(broken.status, Some(422));
    assert!(broken.message.starts_with("The PDF could not be read"), "{}", broken.message);

    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stopper.cancel();
    });
    let started = std::time::Instant::now();
    let error = import_url_with(&format!("{base}/slow"), cancel, &options).await.unwrap_err();
    assert!(error.is_cancelled());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn imports_base64_pdfs() {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(make_pdf("Base64 import"));
    let plain = import_pdf(&encoded, CancellationToken::new()).await.unwrap();
    assert_eq!(serde_json::to_string(&plain).unwrap(), r#"{"text":"Base64 import","truncated":false}"#);
    let data_url = import_pdf(&format!("data:application/pdf;base64,{encoded}"), CancellationToken::new()).await.unwrap();
    assert_eq!(data_url["text"], "Base64 import");

    let error = import_pdf("aGVsbG8=", CancellationToken::new()).await.unwrap_err();
    assert_eq!((error.status, error.message.as_str()), (Some(400), "That file is not a PDF"));
    let error = import_pdf(&base64::engine::general_purpose::STANDARD.encode(make_pdf("")), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!((error.status, error.message.as_str()), (Some(422), NO_TEXT_LAYER));
}


#[tokio::test]
async fn empty_location_is_not_a_redirect() {
    // JavaScript: `status is 3xx && location` is false for an empty header.
    let (base, options) = site().await;
    let error = fetch(&base, &options, "/empty-location").await.unwrap_err();
    assert_eq!((error.status, error.message.as_str()), (Some(502), "The page answered 302"));
}

#[tokio::test]
async fn links_with_credentials_are_refused_like_fetch() {
    let (base, options) = site().await;
    let url = base.replace("http://", "http://user:pw@");
    let error = import_url_with(&format!("{url}/page"), CancellationToken::new(), &options).await.unwrap_err();
    assert_eq!(error.status, None);
    assert_eq!(error.message, format!("Request cannot be constructed from a URL that includes credentials: {url}/page"));
}

#[tokio::test]
async fn invalid_utf8_is_replaced_like_node() {
    // Node's buffer.toString('utf8'): one U+FFFD per maximal invalid subpart.
    let (base, options) = site().await;
    let page = fetch(&base, &options, "/latin1").await.unwrap();
    assert_eq!(page["text"], "caf\u{FFFD} \u{FFFD}A \u{FFFD}\u{FFFD}\u{FFFD}!");
}

#[tokio::test]
async fn requests_only_resolve_the_checked_name() {
    let (base, _) = site().await;
    let address: SocketAddr = base.trim_start_matches("http://").parse().unwrap();
    let url = Url::parse(&format!("http://pinned.test:{}/page", address.port())).unwrap();

    let pinned = fetch_once(&url, Some(("pinned.test".to_owned(), vec![address]))).await.unwrap();
    assert_eq!(pinned.status(), 200);
    let other = fetch_once(&url, Some(("other.test".to_owned(), vec![address]))).await.unwrap_err();
    assert_eq!(other.message, FETCH_FAILED);
    let unpinned = fetch_once(&url, None).await.unwrap_err();
    assert_eq!(unpinned.message, FETCH_FAILED);
}

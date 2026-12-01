use super::*;
use crate::test_support::{build_pdf, make_pdf};

const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>";

fn stream(dict: &str, content: &str) -> String {
    format!("<< {dict} /Length {} >>\nstream\n{content}\nendstream", content.len())
}

fn form(content: &str) -> String {
    stream("/Type /XObject /Subtype /Form /BBox [0 0 612 792]", content)
}

fn show(text: &str, y: u32) -> String {
    format!("BT /F1 12 Tf 72 {y} Td ({text}) Tj ET")
}

/// Catalog (1), pages (2), page (3) with resources 4 and contents 5, font 6,
/// then `forms` as objects 7, 8, ... named /X0, /X1, ... in the page
/// resources (which forms without their own resources inherit).
fn pdf_with_forms(page_content: &str, forms: &[String]) -> Vec<u8> {
    let names: String = (0..forms.len()).map(|index| format!("/X{index} {} 0 R ", index + 7)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 4 0 R /Contents 5 0 R >>".to_owned(),
        format!("<< /Font << /F1 6 0 R >> /XObject << {names}>> >>"),
        stream("", page_content),
        FONT.to_owned(),
    ];
    objects.extend(forms.iter().cloned());
    build_pdf(&objects)
}

fn words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

#[test]
fn a_form_that_draws_itself_does_not_crash() {
    // Without the sanitizer this overflows the stack and aborts the process.
    let pdf = pdf_with_forms(&format!("{} /X0 Do", show("Page", 700)), &[form(&format!("{} /X0 Do", show("Form", 600)))]);
    let text = extract_text(&pdf).unwrap();
    assert_eq!(words(&text), ["Page", "Form"]);
}

#[test]
fn forms_that_draw_each_other_do_not_crash() {
    let pdf = pdf_with_forms(
        "/X0 Do",
        &[form(&format!("{} /X1 Do", show("A", 700))), form(&format!("{} /X0 Do", show("B", 600)))],
    );
    let text = extract_text(&pdf).unwrap();
    assert_eq!(words(&text), ["A", "B"]);
}

#[test]
fn a_parent_cycle_does_not_crash() {
    // No /Resources anywhere, so pdf-extract keeps climbing the /Parent chain.
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /Parent 3 0 R >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_owned(),
    ]);
    assert_eq!(extract_text(&pdf).unwrap().trim(), "");
}

#[test]
fn long_parent_chains_are_cut() {
    let depth = 5_000;
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 4 0 R /MediaBox [0 0 612 792] >>".to_owned(),
    ];
    for index in 0..depth {
        objects.push(format!("<< /Type /Pages /Parent {} 0 R >>", index + 5));
    }
    objects.push("<< /Type /Pages >>".to_owned());
    let mut doc = Document::load_mem(&build_pdf(&objects)).unwrap();
    sanitize(&mut doc);
    let mut node = doc.get_dictionary((3, 0)).unwrap();
    let mut steps = 0;
    while let Ok(parent) = node.get(b"Parent").and_then(Object::as_reference) {
        node = doc.get_dictionary(parent).unwrap();
        steps += 1;
    }
    assert!(steps <= MAX_PARENT_DEPTH + 1, "{steps} steps");
    assert_eq!(extract_text(&build_pdf(&objects)).unwrap().trim(), "");
}

#[test]
fn nested_forms_keep_their_text_up_to_the_depth_limit() {
    let count = MAX_FORM_DEPTH + 8;
    let forms: Vec<String> = (0..count)
        .map(|index| {
            let next = if index + 1 < count { format!(" /X{} Do", index + 1) } else { String::new() };
            form(&format!("{}{next}", show(&format!("L{index}"), 760 - 10 * index as u32)))
        })
        .collect();
    let text = extract_text(&pdf_with_forms("/X0 Do", &forms)).unwrap();
    let expected: Vec<String> = (0..MAX_FORM_DEPTH).map(|index| format!("L{index}")).collect();
    assert_eq!(words(&text), expected);
}

#[test]
fn forms_with_their_own_resources_are_untouched() {
    // Page -> X0 -> (own resources) /Inner -> text. Ordinary nesting stays.
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /X0 5 0 R >> >> /Contents 4 0 R >>"
            .to_owned(),
        stream("", "/X0 Do"),
        stream("/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /XObject << /X0 6 0 R >> >>", "/X0 Do"),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /Font << /F1 7 0 R >> >>",
            &show("Inner", 700),
        ),
        FONT.to_owned(),
    ]);
    assert_eq!(words(&extract_text(&pdf).unwrap()), ["Inner"]);
}

#[test]
fn exponential_form_fan_out_is_bounded() {
    // Each form draws the next one ten times: 10^9 draws without a budget.
    let levels = 9;
    let forms: Vec<String> = (0..=levels)
        .map(|index| {
            if index < levels {
                form(&format!("/X{} Do ", index + 1).repeat(10))
            } else {
                form(&show("Leaf", 700))
            }
        })
        .collect();
    let started = std::time::Instant::now();
    let text = extract_text(&pdf_with_forms("/X0 Do", &forms)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
    let leaves = words(&text).len();
    assert!(leaves > 0 && leaves <= MAX_FORM_CALLS, "{leaves} leaves");
}

#[test]
fn errors_and_panics_become_messages() {
    assert!(extract_text(b"%PDF-1.4 nonsense").is_err());
    // A page without /MediaBox makes pdf-extract panic.
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R >>".to_owned(),
    ]);
    assert_eq!(extract_text(&pdf).unwrap_err(), READER_STOPPED);
}

#[tokio::test]
async fn in_thread_extraction_reports_like_the_plugin() {
    let cancel = CancellationToken::new();
    let text = extract_in_thread(make_pdf("Thread text"), &cancel, Duration::from_secs(30)).await.unwrap();
    assert_eq!(words(&text), ["Thread", "text"]);
    let error = extract_in_thread(b"%PDF-1.4 nonsense".to_vec(), &cancel, Duration::from_secs(30)).await.unwrap_err();
    assert_eq!(error.status, Some(422));
    assert!(error.message.starts_with("The PDF could not be read: "), "{}", error.message);
    cancel.cancel();
    let error = extract_in_thread(make_pdf("x"), &cancel, Duration::from_secs(30)).await.unwrap_err();
    assert!(error.is_cancelled());
}

#[test]
fn unreadable_messages() {
    assert_eq!(unreadable("").message, "The PDF could not be read");
    assert_eq!(unreadable("first\nlast line\n").message, "The PDF could not be read: last line");
    assert_eq!(unreadable("x").status, Some(422));
}

// ---------------------------------------------------------------------------
// Worker process: the test binary itself plays the worker through the
// `worker_child` test below.
// ---------------------------------------------------------------------------

const CHILD_MODE: &str = "STUDIO_PDF_TEST_CHILD";

/// Entry point of the worker when this test binary is started as one. In a
/// normal test run the worker variables are unset and it does nothing.
#[test]
fn worker_child() {
    if std::env::var_os(WORKER_IN).is_none() {
        return;
    }
    match std::env::var(CHILD_MODE).as_deref() {
        Ok("abort") => std::process::abort(),
        Ok("hang") => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        _ => {}
    }
    if let Some(code) = run_worker_if_requested() {
        std::process::exit(code);
    }
}

fn test_worker(mode: Option<&str>) -> WorkerCommand {
    let args = ["pdf::tests::worker_child", "--exact", "--nocapture", "--test-threads=1", "-q"];
    WorkerCommand {
        program: std::env::current_exe().unwrap(),
        args: args.iter().map(OsString::from).collect(),
        envs: mode.map(|mode| vec![(OsString::from(CHILD_MODE), OsString::from(mode))]).unwrap_or_default(),
    }
}

#[tokio::test]
async fn worker_reads_pdfs_and_reports_errors() {
    let cancel = CancellationToken::new();
    let timeout = Duration::from_secs(60);
    let worker = test_worker(None);

    let text = extract_in_worker(&worker, make_pdf("Worker text"), &cancel, timeout).await.unwrap();
    assert_eq!(words(&text), ["Worker", "text"]);

    let hostile = pdf_with_forms("/X0 Do", &[form(&format!("{} /X0 Do", show("Loop", 600)))]);
    let text = extract_in_worker(&worker, hostile, &cancel, timeout).await.unwrap();
    assert_eq!(words(&text), ["Loop"]);

    let error = extract_in_worker(&worker, b"%PDF-1.4 nonsense".to_vec(), &cancel, timeout).await.unwrap_err();
    assert_eq!(error.status, Some(422));
    assert!(error.message.starts_with("The PDF could not be read: "), "{}", error.message);
    assert_ne!(error.message, unreadable(READER_STOPPED).message, "the worker's own message is passed on");
}

#[tokio::test]
async fn a_crashing_worker_is_a_422_not_a_crash() {
    let error = extract_in_worker(&test_worker(Some("abort")), make_pdf("x"), &CancellationToken::new(), Duration::from_secs(60))
        .await
        .unwrap_err();
    assert_eq!((error.status, error.message), (Some(422), unreadable(READER_STOPPED).message));
}

#[tokio::test]
async fn a_hanging_worker_is_killed_on_timeout_and_cancel() {
    let started = std::time::Instant::now();
    let error = extract_in_worker(&test_worker(Some("hang")), make_pdf("x"), &CancellationToken::new(), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert_eq!((error.status, error.message.as_str()), (Some(422), "The PDF could not be read: reading it took longer than 2 s"));
    assert!(started.elapsed() < Duration::from_secs(20));

    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        stopper.cancel();
    });
    let started = std::time::Instant::now();
    let error = extract_in_worker(&test_worker(Some("hang")), make_pdf("x"), &cancel, Duration::from_secs(60)).await.unwrap_err();
    assert!(error.is_cancelled());
    assert!(started.elapsed() < Duration::from_secs(20));
}

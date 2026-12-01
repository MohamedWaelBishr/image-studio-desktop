use super::*;
use crate::test_support::serve;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;

/// A PNG header (signature + IHDR) of the given size; enough for `image_size`.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

#[test]
fn image_sizes() {
    assert_eq!(image_size(&png(640, 480)), Some((640, 480)));
    assert_eq!(image_extension(&png(1, 1)), Some("png"));

    // JPEG: SOI, an APP0 segment, a DHT (0xc4, skipped), then SOF0.
    let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00];
    jpeg.extend_from_slice(&[0xff, 0xc4, 0x00, 0x04, 0x00, 0x00]);
    jpeg.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08, 0x01, 0xe0, 0x02, 0x80, 0x03, 0, 0, 0, 0, 0, 0]);
    assert_eq!(image_size(&jpeg), Some((640, 480)));
    assert_eq!(image_size(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0x12, 0x00, 0, 0, 0]), None);

    let webp = |chunk: &[u8; 4], body: &[u8]| {
        let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
        bytes.extend_from_slice(chunk);
        bytes.extend_from_slice(body);
        bytes.resize(30, 0);
        bytes
    };
    // VP8: width/height at 26/28, 14 bits.
    let mut lossy = webp(b"VP8 ", &[]);
    lossy[26..28].copy_from_slice(&(0xc000u16 | 800).to_le_bytes());
    lossy[28..30].copy_from_slice(&600u16.to_le_bytes());
    assert_eq!(image_size(&lossy), Some((800, 600)));
    // VP8L: 14-bit (width-1) and (height-1) packed from byte 21.
    let bits: u32 = (1023 - 1) | ((767 - 1) << 14);
    let mut lossless = webp(b"VP8L", &[]);
    lossless[21..25].copy_from_slice(&bits.to_le_bytes());
    assert_eq!(image_size(&lossless), Some((1023, 767)));
    // VP8X: 24-bit (width-1) at 24 and (height-1) at 27.
    let mut extended = webp(b"VP8X", &[]);
    extended[24..27].copy_from_slice(&[0xff, 0x0f, 0x00]);
    extended[27..30].copy_from_slice(&[0x00, 0x08, 0x00]);
    assert_eq!(image_size(&extended), Some((4096, 2049)));

    assert_eq!(image_size(b"GIF89a........"), None);
    assert_eq!(image_extension(b"RIFF\0\0\0\0WEBP"), Some("webp"));
    assert_eq!(image_extension(&[0xff, 0xd8]), None);
}

#[test]
fn pinned_releases() {
    let mac = release_for("darwin").unwrap();
    assert_eq!(mac.bytes, 51_817_124);
    assert!(mac.url.ends_with("realesrgan-ncnn-vulkan-20220424-macos.zip"));
    assert_eq!(release_for("win32").unwrap().sha256, "abc02804e17982a3be33675e4d471e91ea374e65b70167abc09e31acb412802d");
    assert_eq!(release_for("linux").unwrap().bytes, 46_931_474);
    assert!(release_for("freebsd").is_none());
    if cfg!(any(target_os = "macos", windows)) {
        assert!(release().is_some());
    }
}

/// A zip whose entries are `(name, contents)`.
fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, contents) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn release_archive() -> Vec<u8> {
    let bin = format!("realesrgan-ncnn-vulkan-20220424/{}", bin_name());
    zip_of(&[
        (&bin, b"#!/bin/sh\necho fake\n"),
        ("realesrgan-ncnn-vulkan-20220424/models/realesrgan-x4plus.param", b"p"),
        ("realesrgan-ncnn-vulkan-20220424/models/realesrgan-x4plus.bin", b"b"),
        ("realesrgan-ncnn-vulkan-20220424/models/realesrgan-x4plus-anime.param", b"p"),
        ("realesrgan-ncnn-vulkan-20220424/input.jpg", b"demo"),
        ("realesrgan-ncnn-vulkan-20220424/onepiece_demo.mp4", b"demo"),
        ("realesrgan-ncnn-vulkan-20220424/README_macos.md", b"readme"),
    ])
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A release pointing at `url` with this archive's real size and hash.
fn release_of(url: String, archive: &[u8]) -> Release {
    Release { url: Box::leak(url.into_boxed_str()), bytes: archive.len() as u64, sha256: Box::leak(sha256_hex(archive).into_boxed_str()) }
}

async fn release_server(archives: Vec<(&'static str, Vec<u8>)>) -> String {
    let mut router = Router::new().route("/missing.zip", get(|| async { StatusCode::NOT_FOUND }));
    for (path, archive) in archives {
        router = router.route(path, get(move || async move { archive.clone() }));
    }
    format!("http://{}", serve(router).await)
}

fn leftovers(data: &Path) -> Vec<String> {
    std::fs::read_dir(data)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("upscaler."))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn installs_a_verified_release() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::under(temp.path());
    let archive = release_archive();
    let base = release_server(vec![("/release.zip", archive.clone())]).await;
    let release = release_of(format!("{base}/release.zip"), &archive);
    let http = reqwest::Client::new();

    let result = install_release(&http, &paths, &release, CancellationToken::new()).await.unwrap();
    let bin = paths.upscaler_dir().join(bin_name());
    assert_eq!(result, json!({ "bin": bin.to_string_lossy() }));
    assert!(bin.is_file());
    assert!(!paths.upscaler_dir().join("input.jpg").exists());
    assert!(!paths.upscaler_dir().join("onepiece_demo.mp4").exists());
    assert!(paths.upscaler_dir().join("README_macos.md").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777, 0o755);
    }
    assert!(leftovers(&paths.data_dir).is_empty());

    let found = resolve(&paths, &Settings::default()).await.unwrap();
    assert_eq!(found.source, "installed");
    assert_eq!(found.bin, bin);
    assert_eq!(found.models, ["realesrgan-x4plus"], "the anime model has no .bin");

    // Installing again replaces the folder.
    std::fs::write(paths.upscaler_dir().join("stale.txt"), "old").unwrap();
    install_release(&http, &paths, &release, CancellationToken::new()).await.unwrap();
    assert!(!paths.upscaler_dir().join("stale.txt").exists());
    assert!(leftovers(&paths.data_dir).is_empty());
}

#[tokio::test]
async fn refuses_bad_downloads() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::under(temp.path());
    let archive = release_archive();
    let traversal = zip_of(&[("../evil.txt", b"x"), ("realesrgan-ncnn-vulkan", b"x")]);
    let no_bin = zip_of(&[("models/realesrgan-x4plus.param", b"p")]);
    let no_models = zip_of(&[(bin_name(), b"x")]);
    let base = release_server(vec![
        ("/release.zip", archive.clone()),
        ("/traversal.zip", traversal.clone()),
        ("/no-bin.zip", no_bin.clone()),
        ("/no-models.zip", no_models.clone()),
    ])
    .await;
    let http = reqwest::Client::new();
    let install = |release: Release| {
        let http = http.clone();
        let paths = paths.clone();
        async move { install_release(&http, &paths, &release, CancellationToken::new()).await.unwrap_err().message }
    };

    let mut wrong_hash = release_of(format!("{base}/release.zip"), &archive);
    wrong_hash.sha256 = "0000000000000000000000000000000000000000000000000000000000000000";
    assert_eq!(
        install(wrong_hash).await,
        "the download does not match the pinned Real-ESRGAN release (size or SHA-256 differ); nothing was installed"
    );
    let mut too_big = release_of(format!("{base}/release.zip"), &archive);
    too_big.bytes -= 1;
    assert_eq!(install(too_big).await, "download is larger than expected");
    let mut too_small = release_of(format!("{base}/release.zip"), &archive);
    too_small.bytes += 1;
    assert!(install(too_small).await.starts_with("the download does not match"));
    assert_eq!(install(release_of(format!("{base}/missing.zip"), &archive)).await, "download failed (404)");
    assert_eq!(install(release_of(format!("{base}/traversal.zip"), &traversal)).await, "the release archive has an unsafe path: ../evil.txt");
    assert_eq!(install(release_of(format!("{base}/no-bin.zip"), &no_bin)).await, "the release archive has no upscaler binary");
    assert_eq!(install(release_of(format!("{base}/no-models.zip"), &no_models)).await, "the release archive has no models");

    assert!(!paths.upscaler_dir().exists(), "nothing was installed");
    assert!(!temp.path().join("evil.txt").exists() && !paths.data_dir.join("evil.txt").exists());
    assert!(leftovers(&paths.data_dir).is_empty());

    let cancel = CancellationToken::new();
    cancel.cancel();
    let release = release_of(format!("{base}/release.zip"), &archive);
    assert!(install_release(&http, &paths, &release, cancel).await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn resolve_prefers_settings() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::under(temp.path());
    assert!(resolve(&paths, &Settings::default()).await.is_none());

    let custom = temp.path().join("custom");
    let models = temp.path().join("my-models");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::create_dir_all(&models).unwrap();
    std::fs::write(custom.join("esrgan"), "x").unwrap();
    for file in ["realesrgan-x4plus-anime.param", "realesrgan-x4plus-anime.bin"] {
        std::fs::write(models.join(file), "x").unwrap();
    }
    let mut settings = Settings { upscaler_bin: custom.join("esrgan").to_string_lossy().into_owned(), ..Settings::default() };
    assert!(resolve(&paths, &settings).await.is_none(), "no models next to the binary");
    settings.upscaler_models = models.to_string_lossy().into_owned();
    let found = resolve(&paths, &settings).await.unwrap();
    assert_eq!((found.source.as_str(), found.models.as_slice()), ("config", ["realesrgan-x4plus-anime".to_owned()].as_slice()));
    assert_eq!(found.models_dir, models);

    settings.upscaler_bin = "relative/esrgan".into();
    assert!(resolve(&paths, &settings).await.is_none(), "relative paths are ignored");
}

/// A fake Real-ESRGAN (like test-server.mjs:138-150): logs argv and cwd, then
/// copies the input to the output path.
#[cfg(unix)]
fn fake_upscaler(dir: &Path, script_body: &str) -> Upscaler {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("realesrgan-ncnn-vulkan");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(&bin, format!("#!/bin/sh\n{script_body}\n")).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    Upscaler {
        bin,
        models_dir: dir.join("models"),
        models: UPSCALE_MODELS.iter().map(|m| (*m).to_owned()).collect(),
        source: "config".into(),
    }
}

#[cfg(unix)]
const COPY_SCRIPT: &str = r#"log="$(dirname "$0")/calls.log"
printf '%s\n' "$PWD" "$@" > "$log"
while [ $# -gt 0 ]; do
  case "$1" in
    -i) input="$2"; shift ;;
    -o) output="$2"; shift ;;
  esac
  shift
done
cp "$input" "$output""#;

#[cfg(unix)]
#[tokio::test]
async fn runs_the_upscaler_with_the_plugin_argv() {
    let temp = tempfile::tempdir().unwrap();
    let upscaler = fake_upscaler(temp.path(), COPY_SCRIPT);
    let input = png(512, 256);
    let output = run(&upscaler, input.clone(), "realesrgan-x4plus-anime", CancellationToken::new()).await.unwrap();
    assert_eq!(output, input);

    let log = std::fs::read_to_string(temp.path().join("calls.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    let cwd = std::fs::canonicalize(lines[0]).unwrap();
    assert_eq!(cwd, std::fs::canonicalize(temp.path()).unwrap(), "runs in the binary's folder");
    let args = &lines[1..];
    assert_eq!(args.len(), 12);
    assert_eq!(args[0], "-i");
    assert!(args[1].ends_with("in.png") && args[1].contains("gipg-upscale-"));
    assert_eq!(args[2], "-o");
    assert!(args[3].ends_with("out.png"));
    assert_eq!(&args[4..10], ["-n", "realesrgan-x4plus-anime", "-s", "4", "-m", upscaler.models_dir.to_str().unwrap()]);
    assert_eq!(&args[10..], ["-f", "png"]);
    assert!(!Path::new(args[1]).parent().unwrap().exists(), "the temp folder is removed");
}

#[cfg(unix)]
#[tokio::test]
async fn upscale_errors_match_the_plugin() {
    let temp = tempfile::tempdir().unwrap();
    let upscaler = fake_upscaler(temp.path(), COPY_SCRIPT);
    let error = |result: StudioResult<Vec<u8>>| {
        let error = result.unwrap_err();
        (error.status, error.message)
    };
    let cancel = CancellationToken::new;

    assert_eq!(
        error(run(&upscaler, png(8, 8), "realesrgan-x2", cancel()).await),
        (Some(400), "unknown upscale model: realesrgan-x2".to_owned())
    );
    let limited = Upscaler { models: vec!["realesrgan-x4plus".into()], ..upscaler.clone() };
    assert_eq!(error(run(&limited, png(8, 8), "realesrgan-x4plus-anime", cancel()).await).0, Some(400));
    assert_eq!(
        error(run(&upscaler, b"GIF89a.......".to_vec(), "realesrgan-x4plus", cancel()).await),
        (Some(400), "send a PNG, JPEG or WebP image".to_owned())
    );
    assert_eq!(
        error(run(&upscaler, png(2049, 100), "realesrgan-x4plus", cancel()).await),
        (Some(413), "the image is 2049×100; the local upscaler takes images up to 2048 px on the long side".to_owned())
    );
    let mut huge = png(8, 8);
    huge.resize(MAX_UPSCALE_INPUT_BYTES + 1, 0);
    assert_eq!(error(run(&upscaler, huge, "realesrgan-x4plus", cancel()).await), (Some(413), "request body too large".to_owned()));

    let failing = fake_upscaler(&temp.path().join("failing"), "echo one; echo two >&2; echo three; echo four >&2; exit 3");
    let (status, message) = error(run(&failing, png(8, 8), "realesrgan-x4plus", cancel()).await);
    assert_eq!(status, None);
    assert!(message.starts_with("realesrgan-ncnn-vulkan exited with code 3: "), "{message}");
    assert_eq!(message.matches(' ').count(), 7, "last three lines joined: {message}");

    let silent = fake_upscaler(&temp.path().join("silent"), "exit 0");
    assert_eq!(
        error(run(&silent, png(8, 8), "realesrgan-x4plus", cancel()).await),
        (None, "the upscaler did not write an image (is a GPU with Vulkan or Metal support available?)".to_owned())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_kills_the_upscaler() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("finished");
    let upscaler = fake_upscaler(temp.path(), &format!("sleep 3\ntouch '{}'", marker.display()));
    let token = CancellationToken::new();
    let stopper = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        stopper.cancel();
    });
    let started = std::time::Instant::now();
    let error = run(&upscaler, png(8, 8), "realesrgan-x4plus", token).await.unwrap_err();
    assert!(error.is_cancelled());
    assert!(started.elapsed() < Duration::from_secs(2));
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!marker.exists(), "the process was killed");
}

#[test]
fn unpack_refuses_every_escape() {
    let temp = tempfile::tempdir().unwrap();
    let bin = bin_name();
    for name in ["/abs-evil.txt", "dir/../../evil.txt", "dir/../evil.txt", "../../evil.txt"] {
        let zip = temp.path().join("escape.zip");
        std::fs::write(&zip, zip_of(&[(bin, b"x"), (name, b"evil")])).unwrap();
        let dest = temp.path().join("dest");
        let error = unpack(&zip, &dest).unwrap_err();
        assert_eq!(error.message, format!("the release archive has an unsafe path: {name}"), "{name}");
        let _ = std::fs::remove_dir_all(&dest);
    }
    assert!(!temp.path().join("evil.txt").exists());

    // A symbolic link is skipped, so a later entry cannot write through it.
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        writer.add_symlink("link", temp.path().to_string_lossy(), options).unwrap();
        writer.start_file("link/through-link.txt", options).unwrap();
        writer.write_all(b"x").unwrap();
        writer.start_file(bin, options).unwrap();
        writer.write_all(b"x").unwrap();
        writer.finish().unwrap();
    }
    let zip = temp.path().join("link.zip");
    std::fs::write(&zip, cursor.into_inner()).unwrap();
    let dest = temp.path().join("dest-link");
    assert_eq!(unpack(&zip, &dest).unwrap(), dest);
    assert!(!temp.path().join("through-link.txt").exists());
    assert!(std::fs::symlink_metadata(dest.join("link")).unwrap().is_dir(), "a plain folder, not a link");
}

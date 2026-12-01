use crate::error::StudioResult;
use rand::RngCore;
use serde_json::Value;
use std::path::Path;

/// Lowercase hex of `bytes` random bytes.
pub fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    buffer.iter().map(|b| format!("{b:02x}")).collect()
}

/// Write pretty JSON (2-space indent + trailing newline, like the plugin) via a
/// uniquely named temp file and an atomic rename.
pub async fn write_json_atomic(file: &Path, value: &Value) -> StudioResult<()> {
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    let temp = file.with_extension(format!("{}.tmp", random_hex(6)));
    tokio::fs::write(&temp, text.as_bytes()).await?;
    if let Err(error) = replace_file(&temp, file).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(error.into());
    }
    Ok(())
}

/// Rename `from` over `to` (Windows `rename` fails when the target exists in
/// some sharing modes, so retry briefly).
async fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match tokio::fs::rename(from, to).await {
            Ok(()) => return Ok(()),
            Err(error) if cfg!(windows) && attempt < 5 => {
                attempt += 1;
                tracing::debug!("rename retry {attempt}: {error}");
                tokio::time::sleep(std::time::Duration::from_millis(20 * attempt)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Read JSON from `file`; a missing file or invalid JSON gives `fallback`
/// (other IO errors are returned), matching the plugin's `readJson`.
pub async fn read_json_or(file: &Path, fallback: Value) -> StudioResult<Value> {
    match tokio::fs::read(file).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or(fallback)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(fallback),
        Err(error) => Err(error.into()),
    }
}

/// MIME type from magic bytes (png, jpeg, webp, gif), else `application/octet-stream`.
pub fn sniff_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.len() > 8 && bytes[0] == 0x89 && bytes[1] == 0x50 {
        "image/png"
    } else if bytes.len() > 3 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        "image/jpeg"
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.len() > 6 && &bytes[0..3] == b"GIF" {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

/// File extension for an image MIME type (`bin` when unknown).
pub fn extension_for(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "bin",
    }
}

/// Seconds since the Unix epoch.
pub fn unix_seconds() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Milliseconds since the Unix epoch.
pub fn unix_millis() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_png_and_jpeg() {
        assert_eq!(sniff_image_mime(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0]), "image/png");
        assert_eq!(sniff_image_mime(&[0xff, 0xd8, 0xff, 0xe0]), "image/jpeg");
        assert_eq!(sniff_image_mime(b"hello"), "application/octet-stream");
    }

    #[tokio::test]
    async fn atomic_write_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/x.json");
        write_json_atomic(&file, &serde_json::json!({"a": [1, 2]})).await.unwrap();
        let text = tokio::fs::read_to_string(&file).await.unwrap();
        assert!(text.ends_with("}\n"));
        assert_eq!(read_json_or(&file, Value::Null).await.unwrap()["a"][1], 2);
        assert_eq!(read_json_or(&dir.path().join("missing.json"), serde_json::json!([])).await.unwrap(), serde_json::json!([]));
    }
}

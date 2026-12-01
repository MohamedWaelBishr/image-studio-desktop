use std::path::{Path, PathBuf};

/// Product name used for user-visible folders (Pictures/<name>/Backups).
pub const PRODUCT_NAME: &str = "Image Studio";

/// Where the app keeps its files.
///
/// The desktop shell builds this from Tauri's per-user app data directory
/// (`~/Library/Application Support/<id>` on macOS, `%APPDATA%\<id>` on Windows);
/// the headless dev server builds it from `STUDIO_DATA_DIR` or the same default.
#[derive(Debug, Clone)]
pub struct Paths {
    /// Private app data: settings.json, profiles.json, tasks.json, images/, upscaler/.
    pub data_dir: PathBuf,
    /// User-visible folder for library backups unless settings override it.
    pub default_backup_dir: PathBuf,
}

impl Paths {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self { data_dir: data_dir.into(), default_backup_dir: default_pictures_dir().join("Backups") }
    }

    /// Paths for a test or harness run where every folder lives under `root`.
    pub fn under(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self { data_dir: root.join("data"), default_backup_dir: root.join("backups") }
    }

    pub fn settings_file(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn profiles_file(&self) -> PathBuf {
        self.data_dir.join("profiles.json")
    }

    pub fn tasks_file(&self) -> PathBuf {
        self.data_dir.join("tasks.json")
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    pub fn inbox_file(&self) -> PathBuf {
        self.data_dir.join("chat-images.json")
    }

    /// Where the managed Real-ESRGAN install lives.
    pub fn upscaler_dir(&self) -> PathBuf {
        self.data_dir.join("upscaler")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
}

/// `~/Pictures/Image Studio` (macOS) or `%USERPROFILE%\Pictures\Image Studio` (Windows).
pub fn default_pictures_dir() -> PathBuf {
    dirs::picture_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Pictures")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join(PRODUCT_NAME)
}

/// Default data directory when no shell supplies one (headless dev server).
pub fn default_data_dir(identifier: &str) -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join(identifier)
}

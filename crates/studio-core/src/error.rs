use std::fmt;

/// Error returned by every subsystem.
///
/// `status` mirrors the `error.status` convention of the Node plugin: when set,
/// the HTTP layer answers with it; when `None`, the route picks its own default
/// (usually 502 for upstream failures, 500 for local ones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioError {
    pub status: Option<u16>,
    pub message: String,
}

pub type StudioResult<T> = Result<T, StudioError>;

impl StudioError {
    /// An error without a status; the route decides the status code.
    pub fn new(message: impl Into<String>) -> Self {
        Self { status: None, message: message.into() }
    }

    /// An error that carries the HTTP status the route must answer with.
    pub fn status(status: u16, message: impl Into<String>) -> Self {
        Self { status: Some(status), message: message.into() }
    }

    /// The error's status, or `fallback` when it has none.
    pub fn status_or(&self, fallback: u16) -> u16 {
        self.status.unwrap_or(fallback)
    }

    /// Error used when the caller went away or the work was cancelled.
    pub fn cancelled() -> Self {
        Self::status(499, "request cancelled")
    }

    pub fn is_cancelled(&self) -> bool {
        self.status == Some(499)
    }
}

impl fmt::Display for StudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StudioError {}

impl From<std::io::Error> for StudioError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<serde_json::Error> for StudioError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<String> for StudioError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for StudioError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

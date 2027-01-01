//! What the renderer says of its files: the backend scripts fetched for the
//! editor, the files of its own stores and how the uploads into them ended.

/// A backend script file fetched for the editor.
#[derive(Clone, Debug)]
#[allow(dead_code)] // read by the script editor, a later panel
pub struct BackendFile {
    pub backend: String,
    pub key: String,
    pub name: String,
    pub content: String,
}

/// Failure returned by the renderer for an editable backend file.
#[derive(Clone, Debug)]
pub struct BackendFileError {
    pub backend: String,
    pub key: String,
    pub failure: BackendFileFailure,
}
#[derive(Clone, Debug)]
pub enum BackendFileFailure {
    Renderer(String),
    TimedOut,
    ConnectionChanged,
}

/// A file of one of the engine's stores (`/state/file/list`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct EngineFile {
    pub name: String,
    #[serde(default)]
    pub bytes: u64,
}

/// How many upload outcomes are kept (`Live::file_uploads`).
pub(crate) const RECENT_FILE_UPLOADS: usize = 16;

/// How an upload into one of the engine's stores ended (`/state/file/upload`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUploadOutcome {
    pub store: String,
    pub name: String,
    pub stored: bool,
    pub message: String,
    /// The uploader's id for it, empty from an engine that echoes none.
    pub id: String,
}

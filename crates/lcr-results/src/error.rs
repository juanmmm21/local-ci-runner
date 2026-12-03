use std::io;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ResultsError {
    #[error("cannot use `{path}` for the results service: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the results service cannot listen on {addr}: {source}")]
    Bind {
        addr: String,
        #[source]
        source: io::Error,
    },
    #[error("the system random generator failed: {0}")]
    Random(String),
    #[error("cache entry `{path}` is unreadable: {reason}")]
    BadEntry { path: PathBuf, reason: String },
    #[error("the results service stopped: {0}")]
    Stopped(String),
}

impl ResultsError {
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}

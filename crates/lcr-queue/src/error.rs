use std::io;
use std::path::PathBuf;

use thiserror::Error;

use crate::groups::GroupHolder;
use crate::model::{JobId, RunId, Status};

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("cannot create the state directory {}: {source}", path.display())]
    CreateDir { path: PathBuf, source: io::Error },
    #[error("cannot open the state database {}: {source}", path.display())]
    Open {
        path: PathBuf,
        source: rusqlite::Error,
    },
    /// La base de datos la escribió un `lcr` más nuevo: tocarla podría romperla.
    #[error(
        "the state database {} has schema version {found}, newer than the {supported} this lcr understands; update lcr",
        path.display()
    )]
    NewerSchema {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    /// Existe el fichero pero no tiene el esquema de lcr (vacío o de otro programa).
    #[error("{} is not an lcr state database", path.display())]
    NotADatabase { path: PathBuf },
    #[error("state database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("run {0} does not exist")]
    UnknownRun(RunId),
    #[error("job {0} does not exist")]
    UnknownJob(JobId),
    #[error("job {job} is {status}, so it cannot {action}")]
    InvalidTransition {
        job: JobId,
        status: Status,
        action: &'static str,
    },
    #[error("run {run} is already completed, so it cannot {action}")]
    RunCompleted { run: RunId, action: &'static str },
    #[error("run {run} still has {pending} job(s) queued or in progress")]
    RunPending { run: RunId, pending: u64 },
    #[error("{holder} already waits or runs in the concurrency group {group:?}")]
    AlreadyInGroup { holder: GroupHolder, group: String },
    /// Un valor que no encaja en el esquema: la base de datos se tocó a mano o está dañada.
    #[error("unexpected value {value:?} in {column} of the state database")]
    Corrupt { column: &'static str, value: String },
}

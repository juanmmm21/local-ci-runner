//! Lado GitHub de `local-ci-runner` (ADR 0012): autenticación de la GitHub App (JWT firmado con
//! su clave privada → token de instalación renovado antes de caducar) y el token de cada job
//! (`GITHUB_TOKEN`), limitado a su repositorio y a los permisos que pide el workflow. Y el sondeo
//! de los repos con `ETag` (ADR 0013), que convierte sus cambios en eventos, y los check runs de
//! cada job (ADR 0014), y las re-ejecuciones que se piden desde GitHub (ADR 0015). Y los workflows de un commit,
//! leídos sin checkout para que el demonio sepa qué lanzar.

mod app;
mod checks;
mod contents;
mod error;
mod fetch;
mod jwt;
mod permissions;
mod poll;
mod reruns;
mod snapshot;
mod token;
mod tokens;

pub use app::{AppInfo, DEFAULT_API_URL, GithubApp, Installation, TokenRequest};
pub use checks::{
    ANNOTATIONS_PER_REQUEST, CheckAnnotation, CheckAnnotationLevel, CheckConclusion, CheckOutput,
    CheckRunRef, MAX_OUTPUT_CHARS, MAX_TITLE_CHARS, NewCheckRun, StepAnnotation, log_text,
};
pub use contents::{MergeCommit, WORKFLOWS_DIR, WorkflowFile};
pub use error::GithubError;
pub use jwt::{APP_JWT_LIFETIME_SECS, AppCredentials, Clock, system_clock};
pub use permissions::{
    Access, DEFAULT_JOB_PERMISSIONS, DropReason, DroppedPermission, JobTokenPermissions,
    job_token_permissions,
};
pub use poll::{PollReport, PolledEvent, RepoPoller};
pub use reruns::{
    LcrJobRef, MAX_WATCHED_COMMITS, RerunCheck, RerunReport, RerunRequest, RerunWatcher,
};
pub use snapshot::{PullRequest, PullRequestAction, RepoEvent, RepoSnapshot};
pub use token::{AccessToken, InstallationToken};
pub use tokens::{InstallationTokens, RENEW_MARGIN_SECS};

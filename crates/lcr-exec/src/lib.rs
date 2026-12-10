//! Ejecución de jobs de `local-ci-runner` en contenedores Docker desechables.
//!
//! Traduce las etiquetas de `runs-on` a imágenes (ADR 0002), gestiona el ciclo de vida del
//! contenedor de cada job y ejecuta dentro sus pasos `run` con el shell, el entorno y los
//! contextos que les daría GitHub, con el bucle del job (`if:`, `continue-on-error`,
//! `timeout-minutes`, cancelación y `outputs`).

pub mod actions;
pub mod container;
pub mod context;
pub mod dep_cache;
pub mod diagnosis;
pub mod docker_action;
pub mod file_commands;
mod hash_files;
pub mod image;
pub mod job;
pub mod network;
pub mod shell;
pub mod step;
pub mod workflow_commands;

pub use actions::{
    ActionError, ActionStore, FetchedRepo, MAX_ACTION_ARCHIVE_BYTES, Resolution, ResolvedAction,
    container_action_root, load_action, short_sha,
};
pub use container::{
    ACTIONS_DIR, ContainerSpec, DROPPED_CAPABILITIES, Engine, ExecError, ExecRequest, FileToWrite,
    ImageStatus, JobContainer, OutputLine, OutputStream, PruneReport, ReadOnlyMount,
    ResourceLimits, WORKSPACE_DIR, cpu_set,
};
pub use context::{
    ActionsRuntime, CheckoutSkip, DEFAULT_JOB_TIMEOUT, JobEnvironment, MatrixPosition, NodeRuntime,
    PreparedStep, RunInfo, StepConclusion, StepError, StepPhase, StepRecord, StepScript,
    StepsState,
};
pub use dep_cache::{
    CacheVolume, DEP_CACHE_LABEL, DepCacheError, DepCacheKind, DependencyCache, REPO_LABEL,
    UsageMarks, VolumeUsage, image_home, select_evictions,
};
pub use diagnosis::{FailureHint, FailureHints};
pub use docker_action::{ACTION_HOME_DIR, DockerRun, DockerStepImage, split_args};
pub use file_commands::{FileCommand, FileCommandError, FileCommands, PrependPath};
pub use image::{ImageMap, ImageMapError, UnsupportedRunner};
pub use job::{
    CANCEL_GRACE, CancelHandle, CancelToken, JobConclusion, JobError, JobEvent, JobResult,
    StepResult, run_job,
};
pub use network::{JOB_BRIDGE, JOB_NETWORK};
pub use shell::{ShellCommand, ShellError};
pub use step::{FILE_COMMANDS_READ_LIMIT, StepRun, kill_step, prepare_job_files, run_step};
pub use workflow_commands::{
    Annotation, AnnotationLevel, CommandProcessor, LogEntry, MASK, Masker,
};

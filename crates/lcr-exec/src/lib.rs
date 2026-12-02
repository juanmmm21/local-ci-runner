//! Ejecución de jobs de `local-ci-runner` en contenedores Docker desechables.
//!
//! Traduce las etiquetas de `runs-on` a imágenes (ADR 0002) y gestiona el ciclo de vida del
//! contenedor de cada job; la ejecución de los pasos llega en el siguiente incremento.

pub mod container;
pub mod image;
pub mod context;
pub mod shell;

pub use container::{
    ContainerSpec, Engine, ExecError, ImageStatus, JobContainer, ResourceLimits, WORKSPACE_DIR,
};
pub use context::{
    JobEnvironment, MatrixPosition, PreparedStep, RunInfo, StepConclusion, StepError, StepRecord,
    StepsState,
};
pub use image::{ImageMap, ImageMapError, UnsupportedRunner};
pub use shell::{ShellCommand, ShellError};

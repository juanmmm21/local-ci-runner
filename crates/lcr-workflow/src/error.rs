use thiserror::Error;

/// Por qué no se ha podido leer un workflow.
#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("invalid YAML: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("{path}: {message}")]
    Invalid { path: String, message: String },
}

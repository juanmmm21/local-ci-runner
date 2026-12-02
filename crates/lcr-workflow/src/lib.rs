//! Modelo de los workflows de GitHub Actions para `local-ci-runner`.
//!
//! Este crate es puro: no sabe nada de Docker ni de la red. Lee el YAML, y más adelante evalúa
//! expresiones, expande matrices y ordena los jobs.

mod error;
pub mod expr;
pub mod graph;
pub mod matrix;
pub mod model;
mod parse;
pub mod plan;

pub use error::WorkflowError;
pub use model::*;
pub use parse::{parse_action_ref, parse_workflow};

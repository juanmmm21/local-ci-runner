//! Modelo de los workflows de GitHub Actions para `local-ci-runner`.
//!
//! Este crate es puro: no sabe nada de Docker ni de la red. Lee el YAML, y más adelante evalúa
//! expresiones, expande matrices y ordena los jobs.

pub mod action;
pub mod cron;
pub mod dispatch;
mod error;
pub mod expr;
pub mod filter;
pub mod graph;
pub mod matrix;
pub mod model;
pub mod needs;
mod parse;
pub mod plan;
pub mod trigger;

pub use action::{
    ACTION_MANIFEST_NAMES, ActionInput, ActionManifest, ActionOutput, ActionRuns, CompositeAction,
    DockerAction, DockerImage, NodeAction, parse_action,
};
pub use cron::{CronError, CronSchedule, format_utc_minute};
pub use dispatch::{DispatchInputs, resolve_dispatch_inputs};
pub use error::WorkflowError;
pub use model::*;
pub use parse::{parse_action_ref, parse_workflow};
pub use trigger::{SkipReason, TriggerDecision, TriggerEvent, skip_instruction};

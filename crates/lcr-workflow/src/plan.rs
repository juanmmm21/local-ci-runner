//! Plan de una ejecución: los jobs en etapas, con la matriz expandida, el nombre que les daría
//! GitHub y dónde piden correr.

use thiserror::Error;

use crate::expr::{Contexts, EvalEnv, ExprError, ExprValue, evaluate_value, render};
use crate::graph::{GraphError, job_stages};
use crate::matrix::{Combination, MatrixError, combination_label, expand_matrix};
use crate::model::{Job, JobBody, Matrix, MatrixDimension, RunsOn, Workflow};

#[derive(Debug, Error, PartialEq)]
pub enum PlanError {
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error("jobs.{job}.strategy: {source}")]
    Matrix { job: String, source: MatrixError },
    #[error("jobs.{job}.{field}: {source}")]
    Expr {
        job: String,
        field: &'static str,
        source: ExprError,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub stages: Vec<Vec<PlanEntry>>,
}

impl Plan {
    pub fn jobs(&self) -> impl Iterator<Item = &PlanEntry> {
        self.stages.iter().flatten()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlanEntry {
    /// Un job (o una combinación de su matriz) listo para encolarse.
    Job(PlannedJob),
    /// Un job cuya matriz depende de las salidas de otro: se expande cuando éste termina.
    Deferred { job_id: String, reason: String },
    /// Un job que llama a un workflow reutilizable.
    Reusable { job_id: String, uses: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedJob {
    pub job_id: String,
    /// El nombre del check run, igual que el que pondría GitHub.
    pub name: String,
    pub matrix: Option<Combination>,
    pub runs_on: Vec<String>,
}

/// Planifica un workflow con los contextos conocidos antes de empezar (`github`, `inputs`,
/// `vars`). `needs` no existe todavía, así que lo que dependa de él queda aplazado.
pub fn plan_workflow(workflow: &Workflow, contexts: &Contexts) -> Result<Plan, PlanError> {
    let stages = job_stages(workflow)?;
    let mut planned = Vec::with_capacity(stages.len());
    for stage in stages {
        let mut entries = Vec::new();
        for job_id in stage {
            let Some(job) = workflow.jobs.get(&job_id) else {
                continue;
            };
            entries.extend(plan_job(job, contexts)?);
        }
        planned.push(entries);
    }
    Ok(Plan { stages: planned })
}

/// Expande un job concreto. También sirve para los aplazados: cuando sus `needs` terminan, se
/// vuelve a llamar con el contexto `needs` ya relleno.
pub fn plan_job(job: &Job, contexts: &Contexts) -> Result<Vec<PlanEntry>, PlanError> {
    if let JobBody::Reusable { uses, .. } = &job.body {
        return Ok(vec![PlanEntry::Reusable {
            job_id: job.id.clone(),
            uses: uses.clone(),
        }]);
    }
    let combinations = match &job.strategy {
        None => vec![None],
        Some(strategy) => {
            if contexts.get("needs").is_none() && matrix_reads_needs(&strategy.matrix) {
                return Ok(vec![PlanEntry::Deferred {
                    job_id: job.id.clone(),
                    reason: "its matrix depends on the outputs of `needs`".to_owned(),
                }]);
            }
            let env = EvalEnv::new(contexts);
            expand_matrix(&strategy.matrix, &env)
                .map_err(|source| PlanError::Matrix {
                    job: job.id.clone(),
                    source,
                })?
                .into_iter()
                .map(Some)
                .collect()
        }
    };

    let mut entries = Vec::with_capacity(combinations.len());
    for combination in combinations {
        let mut job_contexts = contexts.clone();
        if let Some(combination) = &combination {
            job_contexts.insert(
                "matrix",
                ExprValue::Object(
                    combination
                        .iter()
                        .map(|(key, value)| (key.clone(), ExprValue::from(value)))
                        .collect(),
                ),
            );
        }
        let env = EvalEnv::new(&job_contexts);
        entries.push(PlanEntry::Job(PlannedJob {
            job_id: job.id.clone(),
            name: job_name(job, combination.as_ref(), &env)?,
            runs_on: runs_on_labels(job, &env)?,
            matrix: combination,
        }));
    }
    Ok(entries)
}

fn matrix_reads_needs(matrix: &Matrix) -> bool {
    match matrix {
        Matrix::Expr(text) => text.contains("needs"),
        Matrix::Literal(literal) => literal.dimensions.values().any(
            |dimension| matches!(dimension, MatrixDimension::Expr(text) if text.contains("needs")),
        ),
    }
}

/// GitHub añade los valores de la matriz entre paréntesis salvo que el `name` ya use alguna
/// expresión (se supone que el autor ha puesto lo que quería ver).
fn job_name(
    job: &Job,
    combination: Option<&Combination>,
    env: &EvalEnv<'_>,
) -> Result<String, PlanError> {
    let base = match &job.name {
        Some(name) => render(name, env).map_err(|source| PlanError::Expr {
            job: job.id.clone(),
            field: "name",
            source,
        })?,
        None => job.id.clone(),
    };
    let has_expression = job.name.as_deref().is_some_and(|name| name.contains("${{"));
    match combination {
        Some(combination) if !has_expression && !combination.is_empty() => {
            Ok(format!("{base} ({})", combination_label(combination)))
        }
        _ => Ok(base),
    }
}

fn runs_on_labels(job: &Job, env: &EvalEnv<'_>) -> Result<Vec<String>, PlanError> {
    let expr_error = |source| PlanError::Expr {
        job: job.id.clone(),
        field: "runs-on",
        source,
    };
    match &job.runs_on {
        RunsOn::Labels(labels) | RunsOn::Group { labels, .. } => labels
            .iter()
            .map(|label| render(label, env).map_err(expr_error))
            .collect(),
        RunsOn::Expr(text) => match evaluate_value(text, env).map_err(expr_error)? {
            ExprValue::Array(items) => Ok(items.iter().map(ExprValue::to_display_string).collect()),
            other => Ok(vec![other.to_display_string()]),
        },
    }
}

//! Plan de una ejecución: los jobs en etapas, con la matriz expandida, el nombre que les daría
//! GitHub y dónde piden correr.

use thiserror::Error;

use crate::expr::{
    Contexts, EvalEnv, ExprError, ExprValue, JobStatus, evaluate_condition, evaluate_value, render,
};
use crate::graph::{GraphError, job_stages};
use crate::matrix::{Combination, MatrixError, combination_label, expand_matrix};
use crate::model::{
    BoolOrExpr, Concurrency, ConcurrencyQueue, Job, JobBody, Matrix, MatrixDimension, NumberOrExpr,
    RunsOn, Workflow,
};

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
    #[error("jobs.{job}.{field}: {message}")]
    Invalid {
        job: String,
        field: &'static str,
        message: String,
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
    /// `concurrency` del job ya evaluada (grupo con su matriz dentro), si la tiene.
    pub concurrency: Option<ResolvedConcurrency>,
}

/// El bloque `concurrency` de un job o workflow ya evaluado: el grupo como texto plano, si una
/// entrada nueva cancela lo que ya corre en ese grupo (`cancel-in-progress`) y cuántos pueden
/// esperar (`queue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConcurrency {
    /// Tal como sale de evaluarlo, para enseñarlo; para comparar, [`Self::key`].
    pub group: String,
    pub cancel_in_progress: bool,
    pub queue: ConcurrencyQueue,
}

impl ResolvedConcurrency {
    /// El grupo para comparar: GitHub no distingue mayúsculas (`prod` y `Prod` son el mismo).
    pub fn key(&self) -> String {
        group_key(&self.group)
    }
}

/// Forma canónica de un nombre de grupo de `concurrency` (sin distinguir mayúsculas).
pub fn group_key(group: &str) -> String {
    group.to_lowercase()
}

/// Evalúa el bloque `concurrency` con los contextos que haya: en un workflow son
/// `github`/`inputs`/`vars`; en un job, además `needs` y `matrix`. `where_` ubica el error
/// (`concurrency` del workflow o `jobs.<id>.concurrency`).
pub fn resolve_concurrency(
    concurrency: &Concurrency,
    contexts: &Contexts,
    where_: &str,
) -> Result<ResolvedConcurrency, PlanError> {
    let env = EvalEnv::new(contexts);
    let expr_error = |field: &'static str| {
        move |source| PlanError::Expr {
            job: where_.to_owned(),
            field,
            source,
        }
    };
    let group = render(&concurrency.group, &env).map_err(expr_error("concurrency.group"))?;
    if group.trim().is_empty() {
        return Err(PlanError::Invalid {
            job: where_.to_owned(),
            field: "concurrency.group",
            message: "the concurrency group evaluates to an empty string".to_owned(),
        });
    }
    let cancel_in_progress = match &concurrency.cancel_in_progress {
        BoolOrExpr::Literal(flag) => *flag,
        BoolOrExpr::Expr(text) => evaluate_value(text, &env)
            .map_err(expr_error("concurrency.cancel-in-progress"))?
            .is_truthy(),
    };
    if cancel_in_progress && concurrency.queue == ConcurrencyQueue::Max {
        return Err(PlanError::Invalid {
            job: where_.to_owned(),
            field: "concurrency.queue",
            message: "`queue: max` cannot be combined with `cancel-in-progress: true`".to_owned(),
        });
    }
    Ok(ResolvedConcurrency {
        group,
        cancel_in_progress,
        queue: concurrency.queue,
    })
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
        let concurrency = match &job.concurrency {
            Some(concurrency) => Some(resolve_concurrency(concurrency, &job_contexts, &job.id)?),
            None => None,
        };
        let env = EvalEnv::new(&job_contexts);
        entries.push(PlanEntry::Job(PlannedJob {
            job_id: job.id.clone(),
            name: job_name(job, combination.as_ref(), &env)?,
            runs_on: runs_on_labels(job, &env)?,
            matrix: combination,
            concurrency,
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

/// Evalúa el `if:` de un job. A ese nivel solo existen `github`, `needs`, `vars` e `inputs`
/// (nada de `matrix`): se evalúa una vez por job, antes de expandir la matriz, con `status`
/// sacado de los jobs anteriores (ver [`crate::needs::Needs::status_from`]).
pub fn job_condition(job: &Job, contexts: &Contexts, status: JobStatus) -> Result<bool, PlanError> {
    let env = EvalEnv {
        status,
        ..EvalEnv::new(contexts)
    };
    evaluate_condition(job.if_condition.as_deref(), &env).map_err(|source| PlanError::Expr {
        job: job.id.clone(),
        field: "if",
        source,
    })
}

/// `fail-fast` y `max-parallel` de un job ya evaluados.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrategySettings {
    /// Si una combinación falla, se cancelan las demás. Por defecto, sí.
    pub fail_fast: bool,
    /// Combinaciones a la vez como mucho; `None` es sin límite.
    pub max_parallel: Option<usize>,
}

impl Default for StrategySettings {
    fn default() -> Self {
        Self {
            fail_fast: true,
            max_parallel: None,
        }
    }
}

pub fn strategy_settings(job: &Job, contexts: &Contexts) -> Result<StrategySettings, PlanError> {
    let Some(strategy) = &job.strategy else {
        return Ok(StrategySettings::default());
    };
    let env = EvalEnv::new(contexts);
    let expr_error = |field| {
        move |source| PlanError::Expr {
            job: job.id.clone(),
            field,
            source,
        }
    };
    let fail_fast = match &strategy.fail_fast {
        BoolOrExpr::Literal(flag) => *flag,
        BoolOrExpr::Expr(text) => evaluate_value(text, &env)
            .map_err(expr_error("strategy.fail-fast"))?
            .is_truthy(),
    };
    let max_parallel = match &strategy.max_parallel {
        None => None,
        Some(value) => {
            let number = match value {
                NumberOrExpr::Literal(number) => *number,
                NumberOrExpr::Expr(text) => evaluate_value(text, &env)
                    .map_err(expr_error("strategy.max-parallel"))?
                    .to_number(),
            };
            if !number.is_finite() || number < 1.0 {
                return Err(PlanError::Invalid {
                    job: job.id.clone(),
                    field: "strategy.max-parallel",
                    message: format!("must be a number of jobs, 1 or more; got {number}"),
                });
            }
            // Ya es finito y al menos 1: el truncado es lo que se quiere.
            Some(number.trunc() as usize)
        }
    };
    Ok(StrategySettings {
        fail_fast,
        max_parallel,
    })
}

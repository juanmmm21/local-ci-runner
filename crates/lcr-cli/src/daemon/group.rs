//! El `concurrency` del workflow entre ejecuciones del demonio (ADR 0010, ADR 0019): de qué
//! grupo es una ejecución y qué se cuenta cuando el grupo la deja esperando o la cancela.
//! Lógica pura; quién corre y quién espera lo decide el almacén (`Store::claim_group`).

use lcr_exec::RunInfo;
use lcr_queue::GroupHolder;
use lcr_workflow::plan::{PlanError, ResolvedConcurrency, resolve_concurrency};
use lcr_workflow::{DispatchInputs, Workflow};

use crate::execute::base_contexts;

/// El grupo del `concurrency` de nivel de workflow, evaluado con los contextos que GitHub da ahí
/// (`github`, `inputs`, `vars`). `None` si el workflow no lo tiene. El error lleva la ruta del
/// campo (`concurrency.group: …`), no la de un job.
pub fn workflow_group(
    workflow: &Workflow,
    run: &RunInfo,
) -> Result<Option<ResolvedConcurrency>, String> {
    let Some(concurrency) = &workflow.concurrency else {
        return Ok(None);
    };
    // El demonio no lanza `workflow_dispatch` (ADR 0015): no hay entradas que dar.
    let contexts = base_contexts(run, &DispatchInputs::default());
    resolve_concurrency(concurrency, &contexts, "workflow")
        .map(Some)
        .map_err(|problem| match problem {
            PlanError::Expr { field, source, .. } => format!("{field}: {source}"),
            PlanError::Invalid { field, message, .. } => format!("{field}: {message}"),
            other => other.to_string(),
        })
}

/// Por qué se cierra sin correr una ejecución que esperaba en el grupo y otra más nueva ha
/// ocupado su sitio (`queue: single`).
pub fn displaced_reason(group: &ResolvedConcurrency, newer: u64) -> String {
    format!(
        "cancelled before it started: run {newer} is newer in the concurrency group `{}` and \
         takes its place",
        group.group
    )
}

/// Por qué se cierra sin correr una ejecución que no cabe en la fila del grupo (`queue: max`).
pub fn rejected_reason(group: &ResolvedConcurrency) -> String {
    format!(
        "cancelled before it started: the concurrency group `{}` already has {} runs waiting",
        group.group,
        lcr_workflow::ConcurrencyQueue::MAX_PENDING
    )
}

/// Por qué se cierra sin correr una ejecución que esperaba cuando el demonio se para.
pub const STOPPED_REASON: &str = "cancelled before it started: lcr daemon stopped";

/// Por qué no corre una ejecución cuyo grupo no se puede apuntar en la base de datos: sin él
/// podría correr a la vez que otra del mismo grupo, y eso no se finge.
pub fn unclaimed_reason(group: &ResolvedConcurrency, problem: &str) -> String {
    format!(
        "not run: the concurrency group `{}` could not be claimed in the state database: {problem}",
        group.group
    )
}

/// La ejecución de un dueño de grupo, si es una ejecución entera (los de job llegan con la
/// porción del `concurrency` de job entre ejecuciones).
pub fn run_holder(holder: GroupHolder) -> Option<i64> {
    match holder {
        GroupHolder::Run(run) => Some(run.0),
        GroupHolder::Job(_) => None,
    }
}

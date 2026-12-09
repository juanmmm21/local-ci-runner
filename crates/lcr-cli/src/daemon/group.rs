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

#[cfg(test)]
mod tests {
    use lcr_queue::{JobId, RunId};
    use lcr_workflow::{ConcurrencyQueue, parse_workflow};
    use serde_json::json;

    use super::*;

    fn run_on(git_ref: &str) -> RunInfo {
        RunInfo {
            repository: "juanmmm21/demo".into(),
            sha: "a".repeat(40),
            git_ref: git_ref.into(),
            event_name: "push".into(),
            event: json!({}),
            actor: "juanmmm21".into(),
            workflow: "CI".into(),
            run_id: 7,
            run_number: 7,
            run_attempt: 1,
            head_ref: None,
            base_ref: None,
            server_url: "https://github.com".into(),
        }
    }

    fn workflow(concurrency: &str) -> Result<Workflow, String> {
        parse_workflow(&format!(
            "on: push\n{concurrency}jobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n"
        ))
        .map_err(|problem| problem.to_string())
    }

    #[test]
    fn the_group_is_evaluated_with_the_run_contexts() -> Result<(), String> {
        let ci = workflow(
            "concurrency:\n  group: ci-${{ github.ref }}\n  cancel-in-progress: ${{ github.event_name == 'push' }}\n",
        )?;
        let group = workflow_group(&ci, &run_on("refs/heads/main"))?;
        assert_eq!(
            group,
            Some(ResolvedConcurrency {
                group: "ci-refs/heads/main".into(),
                cancel_in_progress: true,
                queue: ConcurrencyQueue::Single,
            })
        );
        let short = workflow("concurrency: deploy\n")?;
        let group = workflow_group(&short, &run_on("refs/heads/main"))?;
        assert_eq!(group.map(|group| group.cancel_in_progress), Some(false));
        assert_eq!(workflow_group(&workflow("")?, &run_on("x"))?, None);
        Ok(())
    }

    #[test]
    fn a_bad_group_says_which_field_of_the_workflow() -> Result<(), String> {
        let empty = workflow("concurrency:\n  group: ${{ github.head_ref }}\n")?;
        let problem = workflow_group(&empty, &run_on("refs/heads/main")).err();
        assert!(
            problem
                .as_deref()
                .is_some_and(|text| text.starts_with("concurrency.group: ")),
            "{problem:?}"
        );
        let broken = workflow("concurrency:\n  group: ${{ fromJSON('{') }}\n")?;
        let problem = workflow_group(&broken, &run_on("refs/heads/main")).err();
        assert!(
            problem
                .as_deref()
                .is_some_and(|text| text.starts_with("concurrency.group: ")),
            "{problem:?}"
        );
        Ok(())
    }

    #[test]
    fn reasons_name_the_group_and_only_runs_are_handled_for_now() {
        let group = ResolvedConcurrency {
            group: "ci-refs/heads/main".into(),
            cancel_in_progress: false,
            queue: ConcurrencyQueue::Single,
        };
        assert!(displaced_reason(&group, 9).contains("run 9 is newer"));
        assert!(rejected_reason(&group).contains("100 runs waiting"));
        assert!(unclaimed_reason(&group, "disk I/O error").ends_with("disk I/O error"));
        assert_eq!(run_holder(GroupHolder::Run(RunId(3))), Some(3));
        assert_eq!(run_holder(GroupHolder::Job(JobId(3))), None);
    }
}

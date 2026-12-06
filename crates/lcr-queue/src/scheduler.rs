//! Planificador de una ejecución: decide qué jobs arrancan, cuáles esperan y cuáles se cierran
//! sin correr, con las reglas de GitHub para `needs`, `if:`, `fail-fast`, `max-parallel` y la
//! cancelación.
//!
//! Es una máquina de estados sin Docker, red ni base de datos: quien la usa le pide decisiones
//! con [`Scheduler::decide`], las ejecuta (arrancar un job, cancelarlo, apuntarlo en el
//! historial) y le devuelve cada job terminado con [`Scheduler::finished`].

use std::collections::VecDeque;

use indexmap::{IndexMap, IndexSet};
use lcr_exec::{JobConclusion, MatrixPosition};
use lcr_workflow::expr::{Contexts, EvalEnv, render};
use lcr_workflow::graph::{GraphError, job_stages, transitive_needs};
use lcr_workflow::needs::{NeedOutcome, NeedResult, Needs};
use lcr_workflow::plan::{
    PlanEntry, ResolvedConcurrency, StrategySettings, job_condition, plan_job, strategy_settings,
};
use lcr_workflow::{Job, Workflow};
use thiserror::Error;

use crate::model::conclude_run;

#[derive(Debug, Error, PartialEq)]
pub enum ScheduleError {
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error("job `{job}` does not exist; this workflow has: {}", .available.join(", "))]
    UnknownJob { job: String, available: Vec<String> },
}

/// Límites de toda la ejecución.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Jobs corriendo a la vez como mucho, sumando todos los del workflow (al menos 1).
    pub max_jobs: usize,
}

/// Un job concreto (una combinación de la matriz, si la tiene) dentro de la ejecución.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitId(pub usize);

/// Lo que hay que saber para lanzar (o enseñar) un job concreto.
#[derive(Debug, Clone, PartialEq)]
pub struct Unit {
    pub id: UnitId,
    /// La clave del job bajo `jobs:`.
    pub job_id: String,
    /// El nombre del check, como lo pondría GitHub.
    pub name: String,
    pub runs_on: Vec<String>,
    pub matrix: Option<MatrixPosition>,
    /// Contexto `needs` y estado de los anteriores, para `JobEnvironment::with_needs`.
    pub needs: Needs,
    /// Grupo de `concurrency` del job (con su matriz dentro), si lo tiene: dentro de una
    /// ejecución sirve para serializar los que lo comparten.
    pub concurrency: Option<ResolvedConcurrency>,
    state: UnitState,
}

impl Unit {
    pub fn conclusion(&self) -> Option<(JobConclusion, bool)> {
        match self.state {
            UnitState::Done {
                conclusion,
                continue_on_error,
            } => Some((conclusion, continue_on_error)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitState {
    Queued,
    Running,
    Done {
        conclusion: JobConclusion,
        continue_on_error: bool,
    },
}

/// Lo que el planificador pide hacer, en orden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Hay un job nuevo en cola: al principio y cada vez que un job tiene ya sus `needs`.
    Queued(UnitId),
    /// Arrancarlo.
    Start(UnitId),
    /// Cancelarlo (está corriendo): `fail-fast`, `cancel-in-progress` de su grupo o la ejecución
    /// cancelada. Su resultado llega después por [`Scheduler::finished`], como el de cualquier otro.
    Cancel(UnitId),
    /// Se cierra sin llegar a correr; `reason` va a su log.
    Concluded {
        unit: UnitId,
        conclusion: JobConclusion,
        reason: String,
    },
}

#[derive(Debug)]
enum JobState {
    /// Esperando a sus `needs`.
    Waiting,
    Active {
        units: Vec<UnitId>,
        settings: StrategySettings,
        /// Las de las combinaciones según acaban: la última que da un valor no vacío gana.
        outputs: IndexMap<String, String>,
    },
    Done(NeedOutcome),
}

pub struct Scheduler<'w> {
    workflow: &'w Workflow,
    /// `github`, `inputs` y `vars`: lo que se sabe antes de empezar.
    base: Contexts,
    jobs: IndexMap<String, JobState>,
    units: Vec<Unit>,
    pending: VecDeque<Decision>,
    limits: Limits,
    cancelled: bool,
}

impl<'w> Scheduler<'w> {
    /// Prepara la ejecución de todo el workflow o, con `only`, de ese job y de todos los que
    /// necesita (directa o indirectamente), que son los que le dan su contexto `needs`.
    pub fn new(
        workflow: &'w Workflow,
        base: Contexts,
        only: Option<&str>,
        limits: Limits,
    ) -> Result<Self, ScheduleError> {
        // También comprueba que no haya ciclos ni `needs` a jobs que no existen.
        job_stages(workflow)?;
        let selected: Option<IndexSet<String>> = match only {
            None => None,
            Some(job) if workflow.jobs.contains_key(job) => {
                let mut selected = transitive_needs(workflow, job);
                selected.insert(job.to_owned());
                Some(selected)
            }
            Some(job) => {
                return Err(ScheduleError::UnknownJob {
                    job: job.to_owned(),
                    available: workflow.jobs.keys().cloned().collect(),
                });
            }
        };
        let jobs = workflow
            .jobs
            .keys()
            .filter(|id| {
                selected
                    .as_ref()
                    .is_none_or(|selected| selected.contains(*id))
            })
            .map(|id| (id.clone(), JobState::Waiting))
            .collect();
        Ok(Self {
            workflow,
            base,
            jobs,
            units: Vec::new(),
            pending: VecDeque::new(),
            limits: Limits {
                max_jobs: limits.max_jobs.max(1),
            },
            cancelled: false,
        })
    }

    pub fn unit(&self, id: UnitId) -> Option<&Unit> {
        self.units.get(id.0)
    }

    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// Todos los jobs elegidos han terminado (o se han cerrado sin correr).
    pub fn is_finished(&self) -> bool {
        self.pending.is_empty()
            && self
                .jobs
                .values()
                .all(|state| matches!(state, JobState::Done(_)))
    }

    /// Cómo acabó un job entero (todas sus combinaciones), si ya acabó.
    pub fn outcome(&self, job_id: &str) -> Option<&NeedOutcome> {
        match self.jobs.get(job_id) {
            Some(JobState::Done(outcome)) => Some(outcome),
            _ => None,
        }
    }

    /// Conclusión de la ejecución con lo que ha terminado hasta ahora.
    pub fn conclusion(&self) -> JobConclusion {
        conclude_run(self.units.iter().filter_map(Unit::conclusion))
    }

    /// Lo siguiente que hay que hacer: cierres y cancelaciones pendientes, jobs que ya tienen
    /// sus `needs` (en cola, o cerrados si su `if:` da falso) y los que caben para arrancar.
    /// Vacío si solo queda esperar a que termine algo.
    pub fn decide(&mut self) -> Vec<Decision> {
        loop {
            let ready: Vec<String> = self
                .jobs
                .iter()
                .filter(|(id, state)| matches!(state, JobState::Waiting) && self.needs_done(id))
                .map(|(id, _)| id.clone())
                .collect();
            if ready.is_empty() {
                break;
            }
            for job_id in ready {
                self.activate(&job_id);
            }
        }
        let mut decisions: Vec<Decision> = self.pending.drain(..).collect();
        decisions.extend(self.launch());
        decisions
    }

    /// Un job que corría ha terminado. `outputs` son las suyas ya sin secretos.
    pub fn finished(
        &mut self,
        id: UnitId,
        conclusion: JobConclusion,
        continue_on_error: bool,
        outputs: IndexMap<String, String>,
    ) {
        let Some(unit) = self.units.get_mut(id.0) else {
            return;
        };
        if unit.state != UnitState::Running {
            return;
        }
        unit.state = UnitState::Done {
            conclusion,
            continue_on_error,
        };
        let job_id = unit.job_id.clone();
        let name = unit.name.clone();
        let failed = matches!(conclusion, JobConclusion::Failure | JobConclusion::TimedOut)
            && !continue_on_error;
        let has_matrix = unit.matrix.is_some();

        if let Some(JobState::Active {
            units,
            settings,
            outputs: job_outputs,
        }) = self.jobs.get_mut(&job_id)
        {
            for (key, value) in outputs {
                if !value.is_empty() {
                    job_outputs.insert(key, value);
                }
            }
            if failed && has_matrix && settings.fail_fast {
                let siblings = units.clone();
                for sibling in siblings {
                    self.stop_unit(sibling, &format!("cancelled by fail-fast: `{name}` failed"));
                }
            }
        }
        self.close_job_if_done(&job_id);
    }

    /// Cancela la ejecución (Ctrl+C, `cancel-in-progress`): lo que corre se cancela, lo que
    /// esperaba en cola se cierra como cancelado y los jobs que aún esperan a sus `needs` solo
    /// correrán si su `if:` lo pide con `always()` o `cancelled()`.
    pub fn cancel(&mut self) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        let all: Vec<UnitId> = self.units.iter().map(|unit| unit.id).collect();
        for id in all {
            self.stop_unit(id, "cancelled before it started: the run was cancelled");
        }
        let job_ids: Vec<String> = self.jobs.keys().cloned().collect();
        for job_id in job_ids {
            self.close_job_if_done(&job_id);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    fn needs_done(&self, job_id: &str) -> bool {
        self.workflow.jobs.get(job_id).is_some_and(|job| {
            job.needs
                .iter()
                .all(|needed| matches!(self.jobs.get(needed), Some(JobState::Done(_))))
        })
    }

    /// El job ya tiene sus `needs`: evalúa su `if:` y expande su matriz.
    fn activate(&mut self, job_id: &str) {
        let Some(job) = self.workflow.jobs.get(job_id) else {
            return;
        };
        let needs = self.needs_of(job);
        let mut contexts = self.base.clone();
        contexts.insert("needs", needs.context());

        let plan = job_condition(job, &contexts, needs.status).and_then(|run| {
            if !run {
                return Ok(None);
            }
            let settings = strategy_settings(job, &contexts)?;
            Ok(Some((settings, plan_job(job, &contexts)?)))
        });
        match plan {
            Ok(None) if self.cancelled => self.conclude_job(
                job,
                &contexts,
                needs,
                JobConclusion::Cancelled,
                "cancelled before it started: the run was cancelled".to_owned(),
            ),
            Ok(None) => self.conclude_job(
                job,
                &contexts,
                needs,
                JobConclusion::Skipped,
                skip_reason(job),
            ),
            Ok(Some((settings, entries))) => self.queue_entries(job, needs, settings, entries),
            Err(error) => self.conclude_job(
                job,
                &contexts,
                needs,
                JobConclusion::Failure,
                error.to_string(),
            ),
        }
    }

    fn queue_entries(
        &mut self,
        job: &Job,
        needs: Needs,
        settings: StrategySettings,
        entries: Vec<PlanEntry>,
    ) {
        let total = entries.len();
        let mut planned = Vec::with_capacity(total);
        for entry in entries {
            match entry {
                PlanEntry::Job(job) => planned.push(job),
                // Lo no soportado se dice: el job no se da por bueno.
                PlanEntry::Reusable { uses, .. } => {
                    let reason = format!(
                        "unsupported: jobs.{}.uses calls the reusable workflow `{uses}`, which lcr does not run yet",
                        job.id
                    );
                    return self.conclude_job(
                        job,
                        &self.base.clone(),
                        needs,
                        JobConclusion::Failure,
                        reason,
                    );
                }
                PlanEntry::Deferred { reason, .. } => {
                    let reason = format!("jobs.{}.strategy: cannot be expanded: {reason}", job.id);
                    return self.conclude_job(
                        job,
                        &self.base.clone(),
                        needs,
                        JobConclusion::Failure,
                        reason,
                    );
                }
            }
        }
        let mut ids = Vec::with_capacity(total);
        for (index, planned) in planned.into_iter().enumerate() {
            let id = UnitId(self.units.len());
            self.units.push(Unit {
                id,
                job_id: job.id.clone(),
                name: planned.name,
                runs_on: planned.runs_on,
                matrix: planned.matrix.map(|combination| MatrixPosition {
                    combination,
                    index,
                    total,
                }),
                needs: needs.clone(),
                concurrency: planned.concurrency,
                state: UnitState::Queued,
            });
            self.pending.push_back(Decision::Queued(id));
            ids.push(id);
        }
        self.jobs.insert(
            job.id.clone(),
            JobState::Active {
                units: ids,
                settings,
                outputs: IndexMap::new(),
            },
        );
    }

    /// Cierra un job entero sin correrlo, como un único job con su nombre sin matriz.
    fn conclude_job(
        &mut self,
        job: &Job,
        contexts: &Contexts,
        needs: Needs,
        conclusion: JobConclusion,
        reason: String,
    ) {
        let id = UnitId(self.units.len());
        self.units.push(Unit {
            id,
            job_id: job.id.clone(),
            name: plain_name(job, contexts),
            runs_on: Vec::new(),
            matrix: None,
            needs,
            concurrency: None,
            state: UnitState::Done {
                conclusion,
                continue_on_error: false,
            },
        });
        self.pending.push_back(Decision::Queued(id));
        self.pending.push_back(Decision::Concluded {
            unit: id,
            conclusion,
            reason,
        });
        self.jobs.insert(
            job.id.clone(),
            JobState::Done(NeedOutcome {
                result: need_result(conclude_run([(conclusion, false)])),
                outputs: IndexMap::new(),
            }),
        );
    }

    /// Cancela una unidad que no ha terminado: si corre, se pide cancelarla; si esperaba, se
    /// cierra ya.
    fn stop_unit(&mut self, id: UnitId, reason: &str) {
        let Some(unit) = self.units.get_mut(id.0) else {
            return;
        };
        match unit.state {
            UnitState::Running => self.pending.push_back(Decision::Cancel(id)),
            UnitState::Queued => {
                unit.state = UnitState::Done {
                    conclusion: JobConclusion::Cancelled,
                    continue_on_error: false,
                };
                self.pending.push_back(Decision::Concluded {
                    unit: id,
                    conclusion: JobConclusion::Cancelled,
                    reason: reason.to_owned(),
                });
            }
            UnitState::Done { .. } => {}
        }
    }

    fn close_job_if_done(&mut self, job_id: &str) {
        let Some(JobState::Active { units, outputs, .. }) = self.jobs.get(job_id) else {
            return;
        };
        let conclusions: Option<Vec<(JobConclusion, bool)>> = units
            .iter()
            .map(|id| self.units.get(id.0).and_then(Unit::conclusion))
            .collect();
        let Some(conclusions) = conclusions else {
            return;
        };
        let outcome = NeedOutcome {
            result: need_result(conclude_run(conclusions)),
            outputs: outputs.clone(),
        };
        self.jobs.insert(job_id.to_owned(), JobState::Done(outcome));
    }

    fn needs_of(&self, job: &Job) -> Needs {
        let direct = job
            .needs
            .iter()
            .filter_map(|needed| match self.jobs.get(needed) {
                Some(JobState::Done(outcome)) => Some((needed.clone(), outcome.clone())),
                _ => None,
            })
            .collect();
        let previous: Vec<NeedResult> = transitive_needs(self.workflow, &job.id)
            .iter()
            .filter_map(|needed| match self.jobs.get(needed) {
                Some(JobState::Done(outcome)) => Some(outcome.result),
                _ => None,
            })
            .collect();
        Needs {
            direct,
            status: Needs::status_from(&previous, self.cancelled),
        }
    }

    /// Decide qué arrancar y qué cancelar por `concurrency`, en dos pasadas: primero arranca, en
    /// el orden en que entraron en cola, los que caben en el límite global y en el `max-parallel`
    /// de su job, con un job por grupo a la vez; después, ya con los recién arrancados a la vista,
    /// cancela el que corre en un grupo si otro en cola pide entrar con `cancel-in-progress` (el
    /// nuevo arranca cuando aquel termine). La cancelación no depende del límite global: es justo
    /// cuando está lleno (p. ej. `--max-jobs 1`) cuando hace falta cancelar para dejar sitio.
    fn launch(&mut self) -> Vec<Decision> {
        let mut running = self.count_running(None);
        let mut decisions = Vec::new();
        // Grupos con un job ya arrancado en esta misma ronda: solo uno por grupo a la vez.
        let mut claimed: Vec<String> = Vec::new();
        for index in 0..self.units.len() {
            if running >= self.limits.max_jobs {
                break;
            }
            if self.units[index].state != UnitState::Queued {
                continue;
            }
            let job_id = self.units[index].job_id.clone();
            let max_parallel = match self.jobs.get(&job_id) {
                Some(JobState::Active { settings, .. }) => settings.max_parallel,
                _ => continue,
            };
            if max_parallel.is_some_and(|limit| self.count_running(Some(&job_id)) >= limit) {
                continue;
            }
            if let Some(key) = self.units[index].concurrency.as_ref().map(|c| c.key()) {
                if self.group_holder(&key, UnitId(index)).is_some() {
                    continue;
                }
                if claimed.contains(&key) {
                    continue;
                }
                claimed.push(key);
            }
            self.units[index].state = UnitState::Running;
            running += 1;
            decisions.push(Decision::Start(UnitId(index)));
        }
        // Grupos a cuyo job en curso ya se le ha pedido cancelar en esta ronda (evita duplicar).
        let mut cancelling: Vec<String> = Vec::new();
        for index in 0..self.units.len() {
            if self.units[index].state != UnitState::Queued {
                continue;
            }
            let Some(group) = self.units[index].concurrency.clone() else {
                continue;
            };
            let key = group.key();
            if !group.cancel_in_progress || cancelling.contains(&key) {
                continue;
            }
            if let Some(holder) = self.group_holder(&key, UnitId(index)) {
                cancelling.push(key);
                decisions.push(Decision::Cancel(holder));
            }
        }
        decisions
    }

    /// Un job en curso (distinto de `except`) que ocupa el grupo de clave `key`, si lo hay.
    fn group_holder(&self, key: &str, except: UnitId) -> Option<UnitId> {
        self.units.iter().find_map(|unit| {
            (unit.id != except
                && unit.state == UnitState::Running
                && unit
                    .concurrency
                    .as_ref()
                    .is_some_and(|concurrency| concurrency.key() == key))
            .then_some(unit.id)
        })
    }

    fn count_running(&self, job_id: Option<&str>) -> usize {
        self.units
            .iter()
            .filter(|unit| unit.state == UnitState::Running)
            .filter(|unit| job_id.is_none_or(|job_id| unit.job_id == job_id))
            .count()
    }
}

/// Lo que ve un job de otro por `needs.<job>.result`: un fallo tolerado con `continue-on-error`
/// cuenta como éxito, porque no hace fallar la ejecución.
fn need_result(conclusion: JobConclusion) -> NeedResult {
    match conclusion {
        JobConclusion::Success => NeedResult::Success,
        JobConclusion::Failure | JobConclusion::TimedOut => NeedResult::Failure,
        JobConclusion::Cancelled => NeedResult::Cancelled,
        JobConclusion::Skipped => NeedResult::Skipped,
    }
}

fn skip_reason(job: &Job) -> String {
    match &job.if_condition {
        Some(condition) => format!("skipped: `if: {}` is false", condition.trim()),
        None => "skipped: a job it needs did not succeed (no `if:` means `success()`)".to_owned(),
    }
}

/// Nombre de un job que no se expande: su `name` si se puede pintar sin matriz, si no su id.
fn plain_name(job: &Job, contexts: &Contexts) -> String {
    match &job.name {
        Some(name) => render(name, &EvalEnv::new(contexts)).unwrap_or_else(|_| job.id.clone()),
        None => job.id.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcr_workflow::expr::ExprValue;
    use lcr_workflow::parse_workflow;

    fn workflow(yaml: &str) -> Workflow {
        parse_workflow(yaml).expect("valid workflow")
    }

    fn scheduler<'w>(workflow: &'w Workflow, max_jobs: usize) -> Scheduler<'w> {
        let mut base = Contexts::new();
        base.insert(
            "github",
            ExprValue::from(serde_json::json!({ "event_name": "push", "ref": "refs/heads/main" })),
        );
        Scheduler::new(workflow, base, None, Limits { max_jobs }).expect("scheduler")
    }

    fn started(decisions: &[Decision]) -> Vec<UnitId> {
        decisions
            .iter()
            .filter_map(|decision| match decision {
                Decision::Start(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    fn names(scheduler: &Scheduler<'_>, ids: &[UnitId]) -> Vec<String> {
        ids.iter()
            .map(|id| scheduler.unit(*id).expect("unit").name.clone())
            .collect()
    }

    fn started_names(scheduler: &mut Scheduler<'_>) -> Vec<String> {
        let ids = started(&scheduler.decide());
        names(scheduler, &ids)
    }

    fn concluded(decisions: &[Decision]) -> Vec<(UnitId, JobConclusion)> {
        decisions
            .iter()
            .filter_map(|decision| match decision {
                Decision::Concluded {
                    unit, conclusion, ..
                } => Some((*unit, *conclusion)),
                _ => None,
            })
            .collect()
    }

    fn finish(scheduler: &mut Scheduler<'_>, id: UnitId, conclusion: JobConclusion) {
        scheduler.finished(id, conclusion, false, IndexMap::new());
    }

    const PIPELINE: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    outputs:
      version: ${{ steps.v.outputs.version }}
    steps:
      - id: v
        run: echo version=1.2.0 >> "$GITHUB_OUTPUT"
  test:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ needs.build.outputs.version }}
  deploy:
    needs: test
    runs-on: ubuntu-latest
    steps:
      - run: echo deploy
  report:
    needs: [build, test]
    if: always()
    runs-on: ubuntu-latest
    steps:
      - run: echo report
  rescue:
    needs: test
    if: failure()
    runs-on: ubuntu-latest
    steps:
      - run: echo rescue
"#;

    #[test]
    fn jobs_wait_for_needs_and_see_their_result_and_outputs() {
        let workflow = workflow(PIPELINE);
        let mut scheduler = scheduler(&workflow, 4);
        let first = scheduler.decide();
        assert_eq!(names(&scheduler, &started(&first)), ["build"]);
        assert!(scheduler.decide().is_empty(), "nothing else is ready");

        scheduler.finished(
            started(&first)[0],
            JobConclusion::Success,
            false,
            IndexMap::from([("version".to_owned(), "1.2.0".to_owned())]),
        );
        let second = scheduler.decide();
        let test = started(&second);
        assert_eq!(names(&scheduler, &test), ["test"]);
        let needs = &scheduler.unit(test[0]).expect("unit").needs;
        assert_eq!(
            needs.context().to_json(),
            serde_json::json!({ "build": { "result": "success", "outputs": { "version": "1.2.0" } } })
        );
        assert_eq!(needs.status, lcr_workflow::expr::JobStatus::Success);

        finish(&mut scheduler, test[0], JobConclusion::Success);
        let third = scheduler.decide();
        assert_eq!(names(&scheduler, &started(&third)), ["deploy", "report"]);
        // `rescue` solo corre si algo falla: se cierra como saltado sin arrancar.
        let skipped = concluded(&third);
        assert_eq!(skipped.len(), 1);
        assert_eq!(names(&scheduler, &[skipped[0].0]), ["rescue"]);
        assert_eq!(skipped[0].1, JobConclusion::Skipped);

        for id in started(&third) {
            finish(&mut scheduler, id, JobConclusion::Success);
        }
        assert!(scheduler.decide().is_empty());
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.conclusion(), JobConclusion::Success);
    }

    #[test]
    fn a_failure_skips_dependents_unless_their_if_asks_for_it() {
        let workflow = workflow(PIPELINE);
        let mut scheduler = scheduler(&workflow, 4);
        let build = started(&scheduler.decide());
        finish(&mut scheduler, build[0], JobConclusion::Success);
        let test = started(&scheduler.decide());
        finish(&mut scheduler, test[0], JobConclusion::Failure);

        let after = scheduler.decide();
        assert_eq!(names(&scheduler, &started(&after)), ["report", "rescue"]);
        let skipped = concluded(&after);
        assert_eq!(names(&scheduler, &[skipped[0].0]), ["deploy"]);
        assert_eq!(skipped[0].1, JobConclusion::Skipped);
        let report = scheduler.unit(started(&after)[0]).expect("report");
        assert_eq!(
            report.needs.context().to_json()["test"]["result"],
            serde_json::json!("failure")
        );
        for id in started(&after) {
            finish(&mut scheduler, id, JobConclusion::Success);
        }
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.conclusion(), JobConclusion::Failure);
    }

    #[test]
    fn a_skipped_need_is_neither_success_nor_failure() {
        let workflow = workflow(
            r#"
on: push
jobs:
  gate:
    if: github.event_name == 'release'
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
  after:
    needs: gate
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
  on-failure:
    needs: gate
    if: failure()
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
  anyway:
    needs: after
    if: ${{ always() && needs.after.result == 'skipped' }}
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
"#,
        );
        let mut scheduler = scheduler(&workflow, 4);
        let decisions = scheduler.decide();
        let skipped: Vec<String> = concluded(&decisions)
            .into_iter()
            .map(|(id, conclusion)| {
                assert_eq!(conclusion, JobConclusion::Skipped);
                scheduler.unit(id).expect("unit").job_id.clone()
            })
            .collect();
        assert_eq!(skipped, ["gate", "after", "on-failure"]);
        assert_eq!(names(&scheduler, &started(&decisions)), ["anyway"]);
    }

    #[test]
    fn a_matrix_from_needs_outputs_is_expanded_when_they_arrive() {
        let workflow = workflow(
            r#"
on: push
jobs:
  setup:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.m.outputs.matrix }}
    steps:
      - id: m
        run: echo 'matrix={"os":["a","b","c"]}' >> "$GITHUB_OUTPUT"
  build:
    needs: setup
    runs-on: ubuntu-latest
    strategy:
      matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}
    steps: [{ run: "true" }]
"#,
        );
        let mut scheduler = scheduler(&workflow, 8);
        let setup = started(&scheduler.decide());
        scheduler.finished(
            setup[0],
            JobConclusion::Success,
            false,
            IndexMap::from([("matrix".to_owned(), r#"{"os":["a","b","c"]}"#.to_owned())]),
        );
        let builds = started(&scheduler.decide());
        assert_eq!(
            names(&scheduler, &builds),
            ["build (a)", "build (b)", "build (c)"]
        );
        let position = scheduler.unit(builds[2]).expect("unit").matrix.clone();
        assert_eq!(position.map(|p| (p.index, p.total)), Some((2, 3)));
    }

    const MATRIX: &str = r#"
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      max-parallel: 2
      matrix:
        n: [1, 2, 3, 4]
    steps: [{ run: "true" }]
  lint:
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
"#;

    #[test]
    fn max_parallel_and_the_global_limit_hold_jobs_back() {
        let workflow = workflow(MATRIX);
        let mut scheduler = scheduler(&workflow, 3);
        let first = started(&scheduler.decide());
        // Dos combinaciones por `max-parallel` y `lint` para llegar a 3.
        assert_eq!(names(&scheduler, &first), ["test (1)", "test (2)", "lint"]);
        finish(&mut scheduler, first[2], JobConclusion::Success);
        assert!(
            started(&scheduler.decide()).is_empty(),
            "test is at max-parallel"
        );
        finish(&mut scheduler, first[0], JobConclusion::Success);
        assert_eq!(started_names(&mut scheduler), ["test (3)"]);

        let mut limited = self::scheduler(&workflow, 1);
        assert_eq!(started_names(&mut limited), ["test (1)"]);
    }

    #[test]
    fn fail_fast_cancels_the_rest_of_the_matrix_only() {
        let workflow = workflow(MATRIX);
        let mut scheduler = scheduler(&workflow, 3);
        let first = started(&scheduler.decide());
        finish(&mut scheduler, first[0], JobConclusion::Failure);
        let after = scheduler.decide();
        // La otra combinación en curso se cancela, las que esperaban se cierran y `lint` sigue.
        assert!(after.contains(&Decision::Cancel(first[1])));
        assert!(!after.contains(&Decision::Cancel(first[2])));
        let cancelled = concluded(&after);
        assert_eq!(
            names(
                &scheduler,
                &cancelled.iter().map(|(id, _)| *id).collect::<Vec<_>>()
            ),
            ["test (3)", "test (4)"]
        );
        assert!(started(&after).is_empty());
        finish(&mut scheduler, first[1], JobConclusion::Cancelled);
        finish(&mut scheduler, first[2], JobConclusion::Success);
        assert!(scheduler.decide().is_empty());
        assert!(scheduler.is_finished());
        assert_eq!(
            scheduler.outcome("test").map(|outcome| outcome.result),
            Some(NeedResult::Failure)
        );
    }

    #[test]
    fn without_fail_fast_or_with_continue_on_error_the_matrix_goes_on() {
        let no_fail_fast = workflow(&MATRIX.replace("max-parallel: 2", "fail-fast: false"));
        let mut scheduler = scheduler(&no_fail_fast, 8);
        let first = started(&scheduler.decide());
        finish(&mut scheduler, first[0], JobConclusion::Failure);
        assert!(scheduler.decide().is_empty());

        let workflow = workflow(MATRIX);
        let mut scheduler = self::scheduler(&workflow, 8);
        let first = started(&scheduler.decide());
        scheduler.finished(first[0], JobConclusion::Failure, true, IndexMap::new());
        let third = started(&scheduler.decide());
        assert_eq!(names(&scheduler, &third), ["test (3)"]);
        for id in [first[1], first[2], third[0]] {
            finish(&mut scheduler, id, JobConclusion::Success);
        }
        let fourth = started(&scheduler.decide());
        assert_eq!(names(&scheduler, &fourth), ["test (4)"]);
        finish(&mut scheduler, fourth[0], JobConclusion::Success);
        assert!(scheduler.is_finished());
        // Un fallo tolerado no hace fallar ni el job (para `needs`) ni la ejecución.
        assert_eq!(
            scheduler.outcome("test").map(|outcome| outcome.result),
            Some(NeedResult::Success)
        );
        assert_eq!(scheduler.conclusion(), JobConclusion::Success);
    }

    #[test]
    fn matrix_outputs_are_merged_with_the_last_value_winning() {
        let workflow = workflow(&MATRIX.replace("max-parallel: 2", "max-parallel: 4"));
        let mut scheduler = scheduler(&workflow, 8);
        let units = started(&scheduler.decide());
        let outputs = |value: &str| IndexMap::from([("v".to_owned(), value.to_owned())]);
        scheduler.finished(units[1], JobConclusion::Success, false, outputs("second"));
        scheduler.finished(units[0], JobConclusion::Success, false, outputs("first"));
        scheduler.finished(units[2], JobConclusion::Success, false, outputs(""));
        scheduler.finished(units[3], JobConclusion::Success, false, IndexMap::new());
        assert_eq!(
            scheduler
                .outcome("test")
                .map(|outcome| outcome.outputs.clone()),
            Some(outputs("first"))
        );
    }

    #[test]
    fn cancelling_stops_everything_but_always_jobs() {
        let workflow = workflow(PIPELINE);
        let mut scheduler = scheduler(&workflow, 4);
        let build = started(&scheduler.decide());
        scheduler.cancel();
        let decisions = scheduler.decide();
        assert_eq!(decisions, [Decision::Cancel(build[0])]);
        finish(&mut scheduler, build[0], JobConclusion::Cancelled);

        let after = scheduler.decide();
        let closed: Vec<(String, JobConclusion)> = concluded(&after)
            .into_iter()
            .map(|(id, conclusion)| (scheduler.unit(id).expect("unit").job_id.clone(), conclusion))
            .collect();
        assert_eq!(
            closed,
            [
                ("test".to_owned(), JobConclusion::Cancelled),
                ("deploy".to_owned(), JobConclusion::Cancelled),
                ("rescue".to_owned(), JobConclusion::Cancelled),
            ]
        );
        // `if: always()` corre aunque se haya cancelado, como en GitHub.
        let report = started(&after);
        assert_eq!(names(&scheduler, &report), ["report"]);
        assert_eq!(
            scheduler.unit(report[0]).expect("unit").needs.status,
            lcr_workflow::expr::JobStatus::Cancelled
        );
        finish(&mut scheduler, report[0], JobConclusion::Success);
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.conclusion(), JobConclusion::Cancelled);
    }

    const SERIAL: &str = r#"
on: push
jobs:
  deploy-staging:
    runs-on: ubuntu-latest
    concurrency:
      group: deploy
    steps: [{ run: "true" }]
  deploy-prod:
    runs-on: ubuntu-latest
    concurrency:
      group: deploy
    steps: [{ run: "true" }]
"#;

    #[test]
    fn concurrency_serialises_jobs_that_share_a_group() {
        let workflow = workflow(SERIAL);
        let mut scheduler = scheduler(&workflow, 4);
        let first = started(&scheduler.decide());
        // Hay sitio de sobra, pero solo uno del grupo corre a la vez.
        assert_eq!(names(&scheduler, &first), ["deploy-staging"]);
        assert!(
            scheduler.decide().is_empty(),
            "the other waits behind the group"
        );
        finish(&mut scheduler, first[0], JobConclusion::Success);
        let second = started(&scheduler.decide());
        assert_eq!(names(&scheduler, &second), ["deploy-prod"]);
        finish(&mut scheduler, second[0], JobConclusion::Success);
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.conclusion(), JobConclusion::Success);
    }

    #[test]
    fn group_names_ignore_case() {
        // GitHub trata `deploy` y `Deploy` como el mismo grupo.
        let workflow = workflow(&SERIAL.replacen("group: deploy", "group: Deploy", 1));
        let mut scheduler = scheduler(&workflow, 4);
        let first = started(&scheduler.decide());
        assert_eq!(names(&scheduler, &first), ["deploy-staging"]);
        assert!(scheduler.decide().is_empty(), "same group, different case");
    }

    #[test]
    fn cancel_in_progress_lets_a_newer_job_cancel_the_running_one() {
        let workflow = workflow(&SERIAL.replace(
            "group: deploy\n    steps",
            "group: deploy\n      cancel-in-progress: true\n    steps",
        ));
        let mut scheduler = scheduler(&workflow, 4);
        let decisions = scheduler.decide();
        let first = started(&decisions);
        assert_eq!(names(&scheduler, &first), ["deploy-staging"]);
        // El segundo pide cancelar al que acaba de arrancar en su mismo grupo.
        assert!(decisions.contains(&Decision::Cancel(first[0])));
        finish(&mut scheduler, first[0], JobConclusion::Cancelled);
        let second = started(&scheduler.decide());
        assert_eq!(names(&scheduler, &second), ["deploy-prod"]);
        finish(&mut scheduler, second[0], JobConclusion::Success);
        assert!(scheduler.is_finished());
        // Un job cancelado deja la ejecución en cancelada, como en GitHub.
        assert_eq!(scheduler.conclusion(), JobConclusion::Cancelled);
    }

    #[test]
    fn cancel_in_progress_works_even_with_the_global_limit_full() {
        // Con `--max-jobs 1` el que corre ocupa el único hueco: `cancel-in-progress` tiene que
        // cancelarlo igualmente para dejar sitio al nuevo, no esperar a que termine.
        let workflow = workflow(&SERIAL.replace(
            "group: deploy\n    steps",
            "group: deploy\n      cancel-in-progress: true\n    steps",
        ));
        let mut scheduler = scheduler(&workflow, 1);
        let decisions = scheduler.decide();
        let first = started(&decisions);
        assert_eq!(names(&scheduler, &first), ["deploy-staging"]);
        assert!(
            decisions.contains(&Decision::Cancel(first[0])),
            "the newer job cancels the running one even at max-jobs 1: {decisions:?}"
        );
        finish(&mut scheduler, first[0], JobConclusion::Cancelled);
        let second = started(&scheduler.decide());
        assert_eq!(names(&scheduler, &second), ["deploy-prod"]);
        finish(&mut scheduler, second[0], JobConclusion::Success);
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.conclusion(), JobConclusion::Cancelled);
    }

    #[test]
    fn a_group_with_a_matrix_value_does_not_serialise_distinct_combinations() {
        let independent = workflow(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        region: [eu, us]
    concurrency:
      group: deploy-${{ matrix.region }}
    steps: [{ run: "true" }]
"#,
        );
        let mut scheduler = scheduler(&independent, 4);
        // Cada combinación cae en su propio grupo, así que corren a la vez.
        assert_eq!(started_names(&mut scheduler), ["build (eu)", "build (us)"]);

        let shared = workflow(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        region: [eu, us]
    concurrency:
      group: deploy
    steps: [{ run: "true" }]
"#,
        );
        let mut scheduler = self::scheduler(&shared, 4);
        // Mismo grupo para toda la matriz: se serializa.
        assert_eq!(started_names(&mut scheduler), ["build (eu)"]);
    }

    #[test]
    fn only_runs_a_job_and_what_it_needs() {
        let workflow = workflow(PIPELINE);
        let mut scheduler = Scheduler::new(
            &workflow,
            Contexts::new(),
            Some("deploy"),
            Limits { max_jobs: 4 },
        )
        .expect("scheduler");
        let mut ran = Vec::new();
        while !scheduler.is_finished() {
            let decisions = scheduler.decide();
            let ids = started(&decisions);
            assert!(!ids.is_empty(), "stuck: {decisions:?}");
            for id in ids {
                ran.push(scheduler.unit(id).expect("unit").job_id.clone());
                finish(&mut scheduler, id, JobConclusion::Success);
            }
        }
        assert_eq!(ran, ["build", "test", "deploy"]);
        assert!(matches!(
            Scheduler::new(
                &workflow,
                Contexts::new(),
                Some("nope"),
                Limits { max_jobs: 1 }
            ),
            Err(ScheduleError::UnknownJob { .. })
        ));
    }

    #[test]
    fn errors_and_reusable_workflows_fail_the_job_with_the_reason() {
        let workflow = workflow(
            r#"
on: push
jobs:
  broken:
    if: ${{ fromJSON('{') }}
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
  reusable:
    uses: octo/repo/.github/workflows/ci.yml@main
  bad-parallel:
    runs-on: ubuntu-latest
    strategy:
      max-parallel: 0
      matrix:
        n: [1]
    steps: [{ run: "true" }]
"#,
        );
        let mut scheduler = scheduler(&workflow, 4);
        let decisions = scheduler.decide();
        let reasons: Vec<(String, String)> = decisions
            .iter()
            .filter_map(|decision| match decision {
                Decision::Concluded {
                    unit,
                    conclusion: JobConclusion::Failure,
                    reason,
                } => Some((
                    scheduler.unit(*unit).expect("unit").job_id.clone(),
                    reason.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(reasons.len(), 3, "{decisions:?}");
        assert!(reasons[0].1.starts_with("jobs.broken.if:"), "{reasons:?}");
        assert!(reasons[1].1.starts_with("unsupported:"), "{reasons:?}");
        assert!(
            reasons[2]
                .1
                .starts_with("jobs.bad-parallel.strategy.max-parallel:"),
            "{reasons:?}"
        );
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.conclusion(), JobConclusion::Failure);
    }
}

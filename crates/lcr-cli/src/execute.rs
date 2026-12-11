//! El motor de una ejecución, común a `lcr run` y a `lcr daemon`: hace lo que pide el
//! planificador de `lcr-queue`, corre cada job en Docker, lo guarda en el historial, lo publica
//! como check run y pinta su log.
//!
//! Lo único que cambia entre los dos es de dónde sale el workspace de cada job ([`JobWorkspace`])
//! y si el job lleva su propio `GITHUB_TOKEN` ([`JobTokens`]).

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, ActionsRuntime, Annotation, AnnotationLevel, CancelHandle, CancelToken,
    ContainerSpec, DependencyCache, Engine, ImageMap, ImageStatus, JobConclusion, JobEnvironment,
    JobEvent, JobResult, LogEntry, OutputStream, RunInfo, StepConclusion, StepResult, UsageMarks,
    run_job,
};
use lcr_github::{GithubApp, GithubError, Installation, InstallationToken, job_token_permissions};
use lcr_queue::{Decision, JobId, NewJob, RunId, Scheduler, Unit, UnitId};
use lcr_results::{JobGrant, RESULTS_PORTS, ResultsServer};
use lcr_workflow::expr::{Contexts, ExprValue};
use lcr_workflow::{DispatchInputs, Workflow};
use serde_json::json;
use tokio::sync::{Semaphore, watch};

use crate::checkout::{Checkout, copy_checkout};
use crate::checks::{CheckReporter, JobLog, check_conclusion, job_output, not_run_output};
use crate::history::History;
use crate::job_groups::{Claimant, Entry, JobGroups, Turn};
use crate::secrets::Secrets;
use crate::size::format_size;

/// De dónde sale la carpeta que ve cada job en `/github/workspace`.
pub enum JobWorkspace<'a> {
    /// Una copia desechable del checkout local por job (`lcr run`).
    Copy(&'a Checkout),
    /// La propia carpeta (`lcr run --bind`).
    Bind(&'a Path),
    /// Una carpeta vacía por job, como en GitHub: el `actions/checkout` del workflow baja el
    /// código con el token del job (`lcr daemon`, ADR 0008). `name` da nombre a la carpeta.
    Empty { name: String },
}

impl JobWorkspace<'_> {
    /// Sobre el checkout local un `actions/checkout` del mismo repo se salta (ADR 0008).
    fn is_local(&self) -> bool {
        !matches!(self, JobWorkspace::Empty { .. })
    }
}

/// Con qué se da a cada job su `GITHUB_TOKEN` (ADR 0012).
pub struct JobTokens {
    pub app: Arc<GithubApp>,
    pub installation: Installation,
    /// Nombre del repo sin dueño: el token solo vale para él.
    pub repository: String,
    /// Código del que no se fía (fork o Dependabot): token de solo lectura, como en GitHub.
    pub read_only: bool,
}

/// Secretos que reciben los jobs de una ejecución (ADR 0026).
pub struct RunSecrets {
    pub values: Secrets,
    /// Línea para el log y el check de cada job: cuántos hay o por qué no llegan.
    pub note: Option<String>,
}

/// Lo que comparten todos los jobs de una ejecución.
pub struct Shared<'a> {
    pub workflow: &'a Workflow,
    pub image_map: &'a ImageMap,
    pub engine: &'a Engine,
    pub actions: &'a ActionStore,
    pub run: &'a RunInfo,
    pub workspace: JobWorkspace<'a>,
    pub results: Option<&'a ResultsServer>,
    pub history: Option<&'a History>,
    pub dep_cache: Option<&'a DependencyCache>,
    pub checks: Option<&'a CheckReporter>,
    pub job_tokens: Option<&'a JobTokens>,
    /// `None`: ningún secreto, como un repo sin secretos en GitHub.
    pub secrets: Option<&'a RunSecrets>,
    /// Plazas de jobs de todo el proceso: el demonio corre varias ejecuciones a la vez y el
    /// límite de jobs es para todas juntas.
    pub slots: Option<&'a Semaphore>,
    /// Grupos de `concurrency` de job compartidos con otras ejecuciones (solo el demonio):
    /// cada job con grupo pide sitio antes de arrancar (ADR 0020).
    pub job_groups: Option<&'a JobGroups>,
    pub debug: bool,
    /// Delante de cada línea del log (el demonio pone el repo y la ejecución).
    pub log_prefix: String,
    /// Con varios jobs a la vez sus logs se mezclan: cada línea lleva el nombre del job.
    pub prefixed: bool,
}

/// Cómo acabó un job que se lanzó.
enum UnitEnd {
    Ran(JobResult),
    /// No se pudo correr; el motivo ya está en su log y va al check.
    NotRun(String),
    /// Se canceló antes de arrancar (su grupo de `concurrency`); el motivo ya está en su log.
    Cancelled(String),
    /// Docker o el runner fallaron: el job cuenta como fallido y se avisa al final.
    RunnerError(String),
}

/// Bucle de la ejecución: hace lo que pide el planificador y le devuelve cada job que acaba,
/// hasta que no queda nada. `cancel` a `true` cancela la ejecución (los `always()` siguen).
/// Devuelve los errores del runner (Docker, historial…) para el final.
pub async fn drive(
    scheduler: &mut Scheduler<'_>,
    shared: &Shared<'_>,
    cancel: &mut watch::Receiver<bool>,
) -> Vec<String> {
    let mut running = FuturesUnordered::new();
    let mut handles: HashMap<UnitId, CancelHandle> = HashMap::new();
    let mut records: HashMap<UnitId, JobId> = HashMap::new();
    let mut runner_errors = Vec::new();
    if *cancel.borrow() {
        scheduler.cancel();
    }
    loop {
        for decision in scheduler.decide() {
            match decision {
                Decision::Queued(id) => {
                    if let (Some(history), Some(unit)) = (shared.history, scheduler.unit(id))
                        && let Some(record) = history.add_job(&NewJob {
                            job_key: unit.job_id.clone(),
                            name: unit.name.clone(),
                            runs_on: unit.runs_on.join(", "),
                        })
                    {
                        records.insert(id, record);
                    }
                    if let (Some(checks), Some(unit)) = (shared.checks, scheduler.unit(id)) {
                        checks.queued(id, &unit.name).await;
                    }
                }
                Decision::Start(id) => {
                    let Some(unit) = scheduler.unit(id).cloned() else {
                        continue;
                    };
                    let (handle, token) = CancelHandle::new();
                    let group_cancel = handle.clone();
                    handles.insert(id, handle);
                    let record = records.get(&id).copied();
                    running.push(async move {
                        let end = run_unit(shared, &unit, group_cancel, token, record).await;
                        (unit.id, end)
                    });
                }
                Decision::Cancel(id) => {
                    if let Some(handle) = handles.get(&id) {
                        handle.cancel();
                    }
                }
                Decision::Concluded {
                    unit,
                    conclusion,
                    reason,
                } => {
                    if let Some(name) = scheduler.unit(unit).map(|unit| unit.name.as_str()) {
                        let mark = match conclusion {
                            JobConclusion::Skipped => "–",
                            _ => "✗",
                        };
                        let prefix = &shared.log_prefix;
                        println!(
                            "\n{prefix}▶ {name}\n{prefix}  {reason}\n{prefix}  {mark} {}",
                            conclusion.as_str()
                        );
                    }
                    if let (Some(history), Some(record)) = (shared.history, records.get(&unit)) {
                        history.not_started(*record, conclusion, &reason);
                    }
                    if let (Some(checks), Some(name)) = (
                        shared.checks,
                        scheduler.unit(unit).map(|unit| unit.name.clone()),
                    ) {
                        checks
                            .completed(
                                unit,
                                &name,
                                check_conclusion(conclusion),
                                &not_run_output(conclusion, &reason),
                            )
                            .await;
                    }
                }
            }
        }
        if running.is_empty() {
            if !scheduler.is_finished() {
                // No debería pasar: sin nada corriendo, el planificador siempre puede avanzar.
                runner_errors.push("the scheduler has jobs left but none can start".to_owned());
            }
            return runner_errors;
        }
        tokio::select! {
            Some((id, end)) = running.next() => {
                handles.remove(&id);
                match end {
                    UnitEnd::Ran(result) => scheduler.finished(
                        id,
                        result.conclusion,
                        result.continue_on_error,
                        result.outputs,
                    ),
                    UnitEnd::NotRun(_) => {
                        scheduler.finished(id, JobConclusion::Failure, false, IndexMap::new());
                    }
                    UnitEnd::Cancelled(_) => {
                        scheduler.finished(id, JobConclusion::Cancelled, false, IndexMap::new());
                    }
                    UnitEnd::RunnerError(error) => {
                        runner_errors.push(error);
                        scheduler.finished(id, JobConclusion::Failure, false, IndexMap::new());
                    }
                }
            }
            Ok(()) = cancel.changed(), if !scheduler.is_cancelled() => {
                if *cancel.borrow() {
                    scheduler.cancel();
                }
            }
        }
    }
}

/// Corre un job y, con checks, lleva su check run de en curso a resultado. Si el job tiene un
/// grupo de `concurrency` compartido con otras ejecuciones, antes espera su turno en él y al
/// acabar lo deja libre.
async fn run_unit(
    shared: &Shared<'_>,
    unit: &Unit,
    cancel: CancelHandle,
    token: CancelToken,
    record: Option<JobId>,
) -> UnitEnd {
    let (Some(groups), Some(group)) = (shared.job_groups, unit.concurrency.as_ref()) else {
        return run_unit_admitted(shared, unit, token, record).await;
    };
    let entered = match record {
        Some(job) => {
            let run = shared
                .history
                .map_or(RunId(0), crate::history::History::run_id);
            wait_for_group(groups, group, unit, job, run, cancel, token.clone()).await
        }
        // Sin historial no hay id con el que apuntar el job en el grupo.
        None => Err(NotStarted::Failed(format!(
            "not run: the concurrency group `{}` could not be claimed: the job is not in the \
             history",
            group.group
        ))),
    };
    let end = match entered {
        Ok(()) => run_unit_admitted(shared, unit, token, record).await,
        Err(not_started) => close_not_started(shared, unit, record, not_started).await,
    };
    if let Some(job) = record {
        groups.leave(job);
    }
    end
}

/// Por qué un job con grupo no llega a correr.
enum NotStarted {
    /// Sustituido por otro más nuevo, fila llena o ejecución cancelada mientras esperaba.
    Cancelled(String),
    /// El grupo no se pudo apuntar.
    Failed(String),
}

/// Pide sitio en el grupo y, si otro lo tiene, espera su turno.
async fn wait_for_group(
    groups: &JobGroups,
    group: &lcr_workflow::plan::ResolvedConcurrency,
    unit: &Unit,
    job: JobId,
    run: RunId,
    cancel: CancelHandle,
    mut token: CancelToken,
) -> Result<(), NotStarted> {
    let claimant = Claimant {
        job,
        run,
        name: &unit.name,
        cancel,
    };
    let turn = match groups.claim(claimant, group) {
        Entry::Admitted => return Ok(()),
        Entry::Refused {
            cancelled: true,
            reason,
        } => return Err(NotStarted::Cancelled(reason)),
        Entry::Refused { reason, .. } => return Err(NotStarted::Failed(reason)),
        Entry::Waiting(turn) => turn,
    };
    if token.is_cancelled() {
        return Err(NotStarted::Cancelled(WAIT_CANCELLED.to_owned()));
    }
    tokio::select! {
        turn = turn => match turn {
            Ok(Turn::Go) => Ok(()),
            Ok(Turn::Cancelled(reason)) => Err(NotStarted::Cancelled(reason)),
            Err(_) => Err(NotStarted::Failed(format!(
                "not run: lcr lost track of the concurrency group `{}` while waiting",
                group.group
            ))),
        },
        () = token.cancelled() => Err(NotStarted::Cancelled(WAIT_CANCELLED.to_owned())),
    }
}

const WAIT_CANCELLED: &str =
    "cancelled before it started: the run was cancelled while it waited for its concurrency group";

/// Un job que se queda sin correr por su grupo: log, historial y check.
async fn close_not_started(
    shared: &Shared<'_>,
    unit: &Unit,
    record: Option<JobId>,
    not_started: NotStarted,
) -> UnitEnd {
    let (conclusion, reason) = match &not_started {
        NotStarted::Cancelled(reason) => (JobConclusion::Cancelled, reason),
        NotStarted::Failed(reason) => (JobConclusion::Failure, reason),
    };
    let prefix = &shared.log_prefix;
    println!(
        "\n{prefix}▶ {}\n{prefix}  {reason}\n{prefix}  ✗ {}",
        unit.name,
        conclusion.as_str()
    );
    if let (Some(history), Some(record)) = (shared.history, record) {
        history.not_started(record, conclusion, reason);
    }
    if let Some(checks) = shared.checks {
        checks
            .completed(
                unit.id,
                &unit.name,
                check_conclusion(conclusion),
                &not_run_output(conclusion, reason),
            )
            .await;
    }
    match not_started {
        NotStarted::Cancelled(reason) => UnitEnd::Cancelled(reason),
        NotStarted::Failed(reason) => UnitEnd::NotRun(reason),
    }
}

/// Corre un job que ya puede arrancar y, con checks, lleva su check run de en curso a resultado.
async fn run_unit_admitted(
    shared: &Shared<'_>,
    unit: &Unit,
    token: CancelToken,
    record: Option<JobId>,
) -> UnitEnd {
    // La plaza se espera antes de marcar el check en curso: en cola es donde está de verdad.
    let _slot = match shared.slots {
        Some(slots) => slots.acquire().await.ok(),
        None => None,
    };
    let Some(checks) = shared.checks else {
        return run_unit_inner(shared, unit, token, record, None).await;
    };
    checks.started(unit.id, &unit.name).await;
    let mut log = JobLog::default();
    let end = run_unit_inner(shared, unit, token, record, Some(&mut log)).await;
    let (conclusion, output) = match &end {
        UnitEnd::Ran(result) => (
            check_conclusion(result.conclusion),
            job_output(result, &log, checks.workflow_path()),
        ),
        UnitEnd::NotRun(reason) | UnitEnd::RunnerError(reason) => (
            check_conclusion(JobConclusion::Failure),
            not_run_output(JobConclusion::Failure, reason),
        ),
        UnitEnd::Cancelled(reason) => (
            check_conclusion(JobConclusion::Cancelled),
            not_run_output(JobConclusion::Cancelled, reason),
        ),
    };
    checks
        .completed(unit.id, &unit.name, conclusion, &output)
        .await;
    end
}

/// Corre un job concreto: imagen, workspace, entorno con su `needs` y su token, servicio de
/// resultados e historial.
async fn run_unit_inner(
    shared: &Shared<'_>,
    unit: &Unit,
    token: CancelToken,
    record: Option<JobId>,
    mut check_log: Option<&mut JobLog>,
) -> UnitEnd {
    let printer = Printer {
        debug: shared.debug,
        prefix: if shared.prefixed {
            format!("{}{} | ", shared.log_prefix, unit.name)
        } else {
            shared.log_prefix.clone()
        },
    };
    println!("\n{}▶ {}", shared.log_prefix, unit.name);
    let not_run = |conclusion: JobConclusion, reason: &str| {
        printer.line(&format!("  {reason}"));
        if let (Some(history), Some(record)) = (shared.history, record) {
            history.not_started(record, conclusion, reason);
        }
    };
    let image = match shared.image_map.resolve(&unit.runs_on) {
        Ok(image) => image.to_owned(),
        Err(reason) => {
            let reason = format!("unsupported: {reason}");
            not_run(JobConclusion::Failure, &reason);
            return UnitEnd::NotRun(reason);
        }
    };
    printer.line(&format!("  image {image}"));
    if lcr_exec::image::builtin_dockerfile(&image).is_some()
        && !shared.engine.has_image(&image).await.unwrap_or(true)
    {
        printer.line("  building the lcr image from its recipe (first time only, a few minutes)");
    }
    match shared.engine.ensure_image(&image).await {
        Ok(ImageStatus::Pulled) => printer.line(&format!("  pulled {image}")),
        Ok(ImageStatus::Built) => printer.line(&format!("  built {image}")),
        Ok(ImageStatus::Present) => {}
        Err(error) => {
            let error = format!("{}: {error}", unit.name);
            not_run(JobConclusion::Failure, &error);
            return UnitEnd::RunnerError(error);
        }
    }

    let mut environment = match JobEnvironment::with_needs(
        shared.workflow,
        &unit.job_id,
        unit.matrix.as_ref(),
        shared.run,
        &IndexMap::new(),
        &unit.needs,
    ) {
        Ok(environment) => environment,
        Err(error) => {
            let reason = error.to_string();
            not_run(JobConclusion::Failure, &reason);
            return UnitEnd::NotRun(reason);
        }
    };
    // El workspace es el checkout local: un `actions/checkout` del mismo repo no se corre
    // (ADR 0008), porque bajaría lo que ya está y sin token ni siquiera podría.
    environment.set_local_checkout(shared.workspace.is_local());

    let (job_dir, disposable) = match prepare_workspace(shared, unit) {
        Ok(prepared) => prepared,
        Err(error) => {
            not_run(JobConclusion::Failure, &error);
            return UnitEnd::RunnerError(error);
        }
    };
    let mut spec = ContainerSpec::new(image, unit.name.clone(), job_dir.clone());
    spec.dependency_cache = shared.dep_cache.cloned();
    match std::fs::metadata(&job_dir) {
        Ok(owner) => spec.workspace_owner = Some((owner.uid(), owner.gid())),
        Err(error) => {
            let error = format!("{}: {error}", job_dir.display());
            remove_disposable(disposable.as_deref());
            not_run(JobConclusion::Failure, &error);
            return UnitEnd::RunnerError(error);
        }
    }

    let job_token = match shared.job_tokens {
        Some(tokens) => match issue_job_token(tokens, shared.workflow, &unit.job_id).await {
            Ok((issued, notes)) => {
                for note in notes {
                    printer.line(&format!("  [lcr] {note}"));
                    if let Some(log) = check_log.as_deref_mut() {
                        log.note(&note);
                    }
                }
                if let Err(error) =
                    environment.set_github_token(Some(issued.token.expose().to_owned()))
                {
                    let error = error.to_string();
                    remove_disposable(disposable.as_deref());
                    not_run(JobConclusion::Failure, &error);
                    return UnitEnd::RunnerError(error);
                }
                Some(issued)
            }
            Err(error) => {
                let error = format!("cannot create the GITHUB_TOKEN of the job: {error}");
                remove_disposable(disposable.as_deref());
                not_run(JobConclusion::Failure, &error);
                return UnitEnd::RunnerError(error);
            }
        },
        None => None,
    };
    if let Some(secrets) = shared.secrets {
        if let Err(error) = environment.set_secrets(secrets.values.to_map()) {
            let error = error.to_string();
            remove_disposable(disposable.as_deref());
            not_run(JobConclusion::Failure, &error);
            return UnitEnd::RunnerError(error);
        }
        if let Some(note) = &secrets.note {
            printer.line(&format!("  [lcr] {note}"));
            if let Some(log) = check_log.as_deref_mut() {
                log.note(note);
            }
        }
    }
    // Se revoca al soltarlo, al acabar el job.
    let access = match shared.results {
        Some(server) => match server.grant(job_grant(shared.run)) {
            Ok(access) => Some(access),
            Err(error) => {
                printer.line(&format!(
                    "  [lcr] no cache or artifacts for this job: {error}"
                ));
                None
            }
        },
        None => None,
    };
    environment.set_actions_runtime(access.as_ref().map(|access| ActionsRuntime {
        results_url: access.results_url().to_owned(),
        token: access.token().to_owned(),
    }));

    let started = Instant::now();
    let mut live = shared
        .history
        .zip(record)
        .and_then(|(history, record)| history.start(record));
    let result = run_job(
        shared.engine,
        &spec,
        shared.actions,
        &mut environment,
        token,
        |event| {
            if let Some(live) = live.as_mut() {
                live.record(&event);
            }
            if let Some(log) = check_log.as_deref_mut() {
                log.record(&event);
            }
            printer.event(event);
        },
    )
    .await;
    remove_disposable(disposable.as_deref());
    drop(access);
    if let (Some(tokens), Some(issued)) = (shared.job_tokens, job_token)
        && let Err(error) = tokens.app.revoke_installation_token(&issued.token).await
    {
        // Caduca solo en una hora; mientras, no ha salido del contenedor ya borrado.
        eprintln!(
            "warning: could not revoke the GITHUB_TOKEN of `{}`: {error}",
            unit.name
        );
    }
    let result = result.map_err(|error| format!("{}: {error}", unit.name));
    if let (Some(history), Some(record)) = (shared.history, record) {
        history.finish(record, live, result.as_ref().map_err(String::as_str));
    }
    match result {
        Ok(result) => {
            printer.summary(&result, started.elapsed().as_secs_f64());
            UnitEnd::Ran(result)
        }
        Err(error) => UnitEnd::RunnerError(error),
    }
}

/// La carpeta del job y, si es desechable, la ruta que hay que borrar al acabar.
fn prepare_workspace(
    shared: &Shared<'_>,
    unit: &Unit,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    match &shared.workspace {
        JobWorkspace::Bind(path) => Ok((path.to_path_buf(), None)),
        JobWorkspace::Copy(checkout) => {
            let name = checkout
                .root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repo".to_owned());
            let dest = work_dir(&name, shared.run.run_id, unit.id);
            copy_checkout(checkout, &dest)?;
            Ok((dest.clone(), Some(dest)))
        }
        JobWorkspace::Empty { name } => {
            let dest = work_dir(name, shared.run.run_id, unit.id);
            if dest.exists() {
                std::fs::remove_dir_all(&dest)
                    .map_err(|error| format!("cannot clean {}: {error}", dest.display()))?;
            }
            std::fs::create_dir_all(&dest)
                .map_err(|error| format!("cannot create {}: {error}", dest.display()))?;
            Ok((dest.clone(), Some(dest)))
        }
    }
}

fn remove_disposable(dir: Option<&Path>) {
    if let Some(dir) = dir
        && let Err(error) = std::fs::remove_dir_all(dir)
    {
        eprintln!(
            "warning: could not remove the job directory {}: {error}",
            dir.display()
        );
    }
}

/// El `GITHUB_TOKEN` del job con los permisos de su `permissions:` y lo que se le ha quitado,
/// para contarlo en el log y en el check.
async fn issue_job_token(
    tokens: &JobTokens,
    workflow: &Workflow,
    job_id: &str,
) -> Result<(InstallationToken, Vec<String>), GithubError> {
    let job = workflow.jobs.get(job_id);
    let mut permissions = job_token_permissions(
        workflow.permissions.as_ref(),
        job.and_then(|job| job.permissions.as_ref()),
        &tokens.installation.permissions,
    );
    if tokens.read_only {
        permissions.restrict_to_read();
    }
    let notes = permissions
        .dropped
        .iter()
        .map(|dropped| format!("GITHUB_TOKEN: {dropped}"))
        .collect();
    let issued = tokens
        .app
        .create_job_token(&tokens.installation, &tokens.repository, &permissions)
        .await?;
    Ok((issued, notes))
}

/// `success 3 · failure 1 · skipped 2` de la ejecución.
pub fn summary_line(units: &[Unit]) -> String {
    let mut counts: IndexMap<&'static str, usize> = IndexMap::new();
    for unit in units {
        let label = match unit.conclusion() {
            Some((JobConclusion::Failure | JobConclusion::TimedOut, true)) => "allowed failure",
            Some((conclusion, _)) => conclusion.as_str(),
            None => "unfinished",
        };
        *counts.entry(label).or_default() += 1;
    }
    let parts: Vec<String> = counts
        .iter()
        .map(|(label, count)| format!("{label} {count}"))
        .collect();
    format!("({})", parts.join(" · "))
}

/// Cuántos jobs no acabaron bien (sin contar los fallos permitidos por `continue-on-error`).
pub fn failed_units(units: &[Unit]) -> usize {
    units
        .iter()
        .filter(|unit| {
            !unit
                .conclusion()
                .is_some_and(|(conclusion, continue_on_error)| {
                    continue_on_error
                        || matches!(conclusion, JobConclusion::Success | JobConclusion::Skipped)
                })
        })
        .count()
}

/// Cachés de dependencias de un repo. Sin carpeta para las marcas de uso se usan igual: la
/// limpieza solo las verá como antiguas.
pub fn dependency_cache(repository: &str, marks: Option<UsageMarks>) -> Option<DependencyCache> {
    match DependencyCache::new(repository) {
        Ok(cache) => Some(match marks {
            Some(marks) => cache.with_marks(marks),
            None => {
                println!(
                    "[lcr] cannot find a cache directory (set HOME): dependency caches will look unused to the cleanup"
                );
                cache
            }
        }),
        Err(error) => {
            println!("[lcr] no dependency caches: {error}");
            None
        }
    }
}

/// Borra los volúmenes de caché usados hace más tiempo si entre todos pasan de `max_bytes`. Una
/// limpieza que falla no cambia el resultado de la ejecución: se avisa y ya.
pub async fn prune_dependency_caches(engine: &Engine, marks: Option<&UsageMarks>, max_bytes: u64) {
    match engine.prune_dependency_volumes(marks, max_bytes).await {
        Ok(report) => {
            if !report.removed.is_empty() {
                println!(
                    "\nremoved {} dependency cache volume(s), {} freed; {} left (limit {})",
                    report.removed.len(),
                    format_size(report.freed_bytes),
                    format_size(report.total_bytes),
                    format_size(max_bytes)
                );
            }
            if !report.in_use.is_empty() {
                println!(
                    "dependency caches over the limit but in use by another job: {}",
                    report.in_use.join(", ")
                );
            }
            for warning in report.warnings {
                eprintln!("warning: {warning}");
            }
        }
        Err(error) => eprintln!("warning: cannot clean the dependency caches: {error}"),
    }
}

/// Borra las entradas de `actions/cache` usadas hace más tiempo si pasan de `max_bytes`.
pub fn prune_actions_cache(server: &ResultsServer, max_bytes: u64) {
    match server.prune_cache(max_bytes) {
        Ok(report) if report.removed > 0 => println!(
            "removed {} actions/cache entr{}, {} freed; {} left (limit {})",
            report.removed,
            if report.removed == 1 { "y" } else { "ies" },
            format_size(report.freed_bytes),
            format_size(report.total_bytes),
            format_size(max_bytes)
        ),
        Ok(_) => {}
        Err(error) => eprintln!("warning: cannot clean the actions/cache entries: {error}"),
    }
}

/// Arranca el servicio de resultados (caché y artefactos, ADR 0007) en la pasarela de la red de
/// los jobs (ADR 0024) y en uno de los puertos que abre su cortafuegos (ADR 0025). Si no se puede, los jobs corren igual y sus acciones de caché avisan de que no hay servicio.
pub async fn start_results(engine: &Engine) -> Option<ResultsServer> {
    let Some(root) = cache_dir().map(|cache| cache.join("lcr").join("results")) else {
        println!("[lcr] no cache or artifacts: cannot find a cache directory (set HOME)");
        return None;
    };
    let gateway = match engine.job_network().await {
        Ok(gateway) => gateway,
        Err(error) => {
            println!("[lcr] no cache or artifacts: {error}");
            return None;
        }
    };
    match ResultsServer::start(gateway.into(), RESULTS_PORTS, &root).await {
        Ok(server) => Some(server),
        Err(error) => {
            println!("[lcr] no cache or artifacts: {error}");
            None
        }
    }
}

fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
}

/// Dónde guarda y busca cachés un job: su ref, luego la base de un pull request y la rama por
/// defecto, como GitHub.
fn job_grant(run: &RunInfo) -> JobGrant {
    let mut fallback_refs = Vec::new();
    if let Some(base) = &run.base_ref {
        fallback_refs.push(format!("refs/heads/{base}"));
    }
    if let Some(default) = run.event["repository"]["default_branch"].as_str() {
        fallback_refs.push(format!("refs/heads/{default}"));
    }
    JobGrant {
        repository: run.repository.clone(),
        git_ref: run.git_ref.clone(),
        fallback_refs,
        run_id: run.run_id,
    }
}

/// Los contextos que se conocen antes de empezar (`github`, `inputs`, `vars`): con ellos el
/// planificador evalúa el `if:` de cada job y expande su matriz.
pub fn base_contexts(run: &RunInfo, inputs: &DispatchInputs) -> Contexts {
    let mut contexts = Contexts::new();
    contexts.insert(
        "github",
        ExprValue::from(json!({
            "event_name": run.event_name,
            "ref": run.git_ref,
            "ref_name": run.git_ref
                .strip_prefix("refs/heads/")
                .or_else(|| run.git_ref.strip_prefix("refs/tags/"))
                .unwrap_or(&run.git_ref),
            "repository": run.repository,
            "sha": run.sha,
            "event": run.event,
            "head_ref": run.head_ref.clone().unwrap_or_default(),
            "base_ref": run.base_ref.clone().unwrap_or_default(),
        })),
    );
    contexts.insert("inputs", ExprValue::from(json!(inputs.context)));
    contexts.insert("vars", ExprValue::Object(IndexMap::new()));
    contexts
}

/// Carpeta de un job, en la caché del usuario: así suele estar en el mismo disco que el repo y
/// `git clone --local` usa enlaces duros en vez de copiar `.git`.
fn work_dir(name: &str, run_id: u64, unit: UnitId) -> PathBuf {
    cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("lcr")
        .join("work")
        .join(format!("{name}-{}-{run_id}-{}", std::process::id(), unit.0))
}

/// Pinta el log de un job en la terminal; con varios jobs a la vez, cada línea con su nombre.
struct Printer {
    debug: bool,
    prefix: String,
}

impl Printer {
    fn line(&self, text: &str) {
        println!("{}{text}", self.prefix);
    }

    fn event(&self, event: JobEvent<'_>) {
        match event {
            JobEvent::StepStarted { name, .. } => self.line(&format!("  ── {name}")),
            JobEvent::StepLog { entry, .. } => self.entry(entry, "     "),
            JobEvent::StepFinished(step) => self.line(&step_end(step)),
            JobEvent::JobLog(entry) => self.entry(entry, "  "),
        }
    }

    fn entry(&self, entry: &LogEntry, indent: &str) {
        match entry {
            LogEntry::Output(line) => match line.stream {
                OutputStream::Stdout => self.line(&format!("{indent}{}", line.text)),
                OutputStream::Stderr => eprintln!("{}{indent}{}", self.prefix, line.text),
            },
            LogEntry::GroupStart(title) => self.line(&format!("{indent}▸ {title}")),
            LogEntry::GroupEnd => {}
            LogEntry::Annotation(annotation) => {
                self.line(&format!("{indent}{}", annotation_text(annotation)));
            }
            LogEntry::Debug(text) => {
                if self.debug {
                    self.line(&format!("{indent}debug: {text}"));
                }
            }
            LogEntry::Runner(text) => self.line(&format!("{indent}[lcr] {text}")),
        }
    }

    fn summary(&self, result: &JobResult, seconds: f64) {
        let mark = match result.conclusion {
            JobConclusion::Success => "✓",
            JobConclusion::Skipped => "–",
            JobConclusion::Failure | JobConclusion::Cancelled | JobConclusion::TimedOut => "✗",
        };
        let tolerated = if result.continue_on_error && !passed_strict(result) {
            " (allowed by continue-on-error)"
        } else {
            ""
        };
        self.line(&format!(
            "  {mark} {}{tolerated} in {seconds:.1}s",
            result.conclusion.as_str()
        ));
        for (step, reason) in result.unsupported() {
            self.line(&format!(
                "  unsupported: step {} `{}`: {reason}",
                step.index + 1,
                step.name
            ));
        }
        for (key, value) in &result.outputs {
            self.line(&format!("  output {key}={value}"));
        }
    }
}

fn annotation_text(annotation: &Annotation) -> String {
    let level = match annotation.level {
        AnnotationLevel::Error => "error",
        AnnotationLevel::Warning => "warning",
        AnnotationLevel::Notice => "notice",
    };
    let mut text = format!("{level}: ");
    if let Some(title) = &annotation.title {
        text.push_str(title);
        text.push_str(": ");
    }
    text.push_str(&annotation.message);
    if let Some(file) = &annotation.file {
        let position = match (annotation.line, annotation.column) {
            (Some(line), Some(column)) => format!("{file}:{line}:{column}"),
            (Some(line), None) => format!("{file}:{line}"),
            _ => file.clone(),
        };
        text.push_str(&format!(" ({position})"));
    }
    text
}

fn step_end(step: &StepResult) -> String {
    match (step.outcome, step.conclusion) {
        (StepConclusion::Skipped, _) => format!("  ── {}  (skipped)", step.name),
        (StepConclusion::Success, _) => "     ✓ success".to_owned(),
        (StepConclusion::Failure, StepConclusion::Success) => {
            "     ✗ failure (allowed by continue-on-error)".to_owned()
        }
        (StepConclusion::Failure, _) => "     ✗ failure".to_owned(),
        (StepConclusion::Cancelled, _) => "     ⊘ cancelled".to_owned(),
    }
}

fn passed_strict(result: &JobResult) -> bool {
    matches!(
        result.conclusion,
        JobConclusion::Success | JobConclusion::Skipped
    )
}

#[cfg(test)]
#[path = "execute_groups_tests.rs"]
mod groups;

//! `lcr run`: ejecuta un workflow (o un job y los que necesita) sobre el checkout local, en
//! Docker, con el planificador de `lcr-queue` decidiendo qué corre y cuándo, y pintando el log
//! en directo.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, ActionsRuntime, Annotation, AnnotationLevel, CancelHandle, CancelToken,
    ContainerSpec, DependencyCache, Engine, ImageMap, ImageStatus, JobConclusion, JobEnvironment,
    JobEvent, JobResult, LogEntry, OutputStream, RunInfo, StepConclusion, StepResult, UsageMarks,
    run_job,
};
use lcr_queue::{Decision, JobId, Limits, NewJob, NewRun, Scheduler, Unit, UnitId};
use lcr_results::{JobGrant, ResultsServer};
use lcr_workflow::expr::{Contexts, ExprValue};
use lcr_workflow::{DispatchInputs, Workflow, resolve_dispatch_inputs};
use serde_json::{Value as JsonValue, json};

use crate::checkout::{Checkout, copy_checkout, inspect};
use crate::checks::{
    CheckReporter, CheckTarget, JobLog, check_conclusion, job_output, not_run_output,
};
use crate::history::History;
use crate::size::format_size;

const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

/// Opciones de `lcr run` ya leídas de la línea de órdenes.
#[derive(Debug, Clone)]
pub struct RunArgs {
    pub file: PathBuf,
    /// `None` para el workflow entero; si no, ese job y los que necesita.
    pub job: Option<String>,
    pub event: String,
    pub git_ref: Option<String>,
    pub images: Vec<String>,
    pub workspace: PathBuf,
    pub bind: bool,
    pub debug: bool,
    pub inputs: Vec<String>,
    /// Jobs a la vez como mucho; `None` para el valor por defecto ([`default_max_jobs`]).
    pub max_jobs: Option<usize>,
    /// `None` para no guardar historial.
    pub history: Option<HistoryTarget>,
    /// Tope de las cachés de dependencias en volúmenes (ADR 0011); `None` para no usarlas.
    pub dep_cache_max: Option<u64>,
    /// Tope de las entradas de `actions/cache` del servicio de resultados (ADR 0011).
    pub actions_cache_max: u64,
    /// Publicar cada job como check run de la GitHub App (ADR 0014).
    pub checks: Option<CheckTarget>,
}

/// Dónde va el historial: la base de datos por defecto o una dada con `--state-db`.
#[derive(Debug, Clone)]
pub enum HistoryTarget {
    Default,
    Path(PathBuf),
}

/// Cada job tiene 4 CPU, como el runner de GitHub: de serie van a la vez los que caben en la mitad
/// de los núcleos (2 en un PC de 16), así el PC sigue siendo de uso diario.
pub fn default_max_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|cores| (cores.get() / 8).clamp(1, 4))
        .unwrap_or(1)
}

pub fn run(workflow: &Workflow, args: &RunArgs) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    runtime.block_on(run_async(workflow, args))
}

/// Lo que comparten todos los jobs de la ejecución.
struct Shared<'a> {
    workflow: &'a Workflow,
    args: &'a RunArgs,
    image_map: &'a ImageMap,
    engine: &'a Engine,
    actions: &'a ActionStore,
    run: &'a RunInfo,
    workspace: &'a Path,
    checkout: Option<&'a Checkout>,
    results: Option<&'a ResultsServer>,
    history: Option<&'a History>,
    dep_cache: Option<&'a DependencyCache>,
    checks: Option<&'a CheckReporter>,
    /// Con varios jobs a la vez sus logs se mezclan: cada línea lleva el nombre del job.
    prefixed: bool,
}

/// Cómo acabó un job que se lanzó.
enum UnitEnd {
    Ran(JobResult),
    /// No se pudo correr; el motivo ya está en su log y va al check.
    NotRun(String),
    /// Docker o el runner fallaron: el job cuenta como fallido y se avisa al final.
    RunnerError(String),
}

async fn run_async(workflow: &Workflow, args: &RunArgs) -> Result<(), String> {
    let mut image_map = ImageMap::github_hosted();
    for spec in &args.images {
        image_map
            .apply_override(spec)
            .map_err(|error| format!("--image: {error}"))?;
    }

    let workspace = args
        .workspace
        .canonicalize()
        .map_err(|error| format!("{}: {error}", args.workspace.display()))?;
    let checkout = match inspect(&workspace) {
        Ok(checkout) => Some(checkout),
        Err(_) if args.bind => None,
        Err(error) => {
            return Err(format!(
                "{error}\n`lcr run` copies a git checkout for each job; use --bind to run on {} directly",
                workspace.display()
            ));
        }
    };
    let inputs = dispatch_inputs(workflow, &args.event, &args.inputs)?;
    let run = run_info(workflow, args, &workspace, checkout.as_ref(), &inputs);
    let checks = match &args.checks {
        Some(target) => {
            let reporter = CheckReporter::connect(target, &run, &workspace, &args.file).await?;
            println!("[lcr] reporting checks on {}", reporter.commit_url());
            Some(reporter)
        }
        None => None,
    };
    let max_jobs = args.max_jobs.unwrap_or_else(default_max_jobs);
    if args.bind && max_jobs > 1 && workflow_runs_several(workflow, args.job.as_deref()) {
        // Con `--bind` todos los jobs escriben en la misma carpeta: a la vez se pisarían.
        println!("[lcr] --bind: jobs run one at a time on the same directory");
    }
    let max_jobs = if args.bind { 1 } else { max_jobs };
    let mut scheduler = Scheduler::new(
        workflow,
        base_contexts(&run, &inputs),
        args.job.as_deref(),
        Limits { max_jobs },
    )
    .map_err(|error| error.to_string())?;

    let actions_root = ActionStore::default_root()
        .ok_or_else(|| "cannot find a cache directory for actions: set HOME".to_owned())?;
    let actions = ActionStore::new(actions_root).map_err(|error| error.to_string())?;
    let engine = Engine::connect().await.map_err(|error| error.to_string())?;
    let orphans = engine
        .remove_orphans()
        .await
        .map_err(|error| error.to_string())?;
    if orphans > 0 {
        println!("removed {orphans} container(s) left behind by an earlier lcr run");
    }
    let history = args.history.as_ref().and_then(|target| {
        let path = match target {
            HistoryTarget::Default => None,
            HistoryTarget::Path(path) => Some(path.as_path()),
        };
        History::open(path, &new_run(&run, &args.file, &workspace))
    });
    let results = start_results(&engine).await;
    let marks = UsageMarks::default_dir().map(UsageMarks::new);
    let dep_cache = args
        .dep_cache_max
        .and_then(|_| dependency_cache(&run.repository, marks.clone()));

    let (interrupt_tx, mut interrupts) = tokio::sync::mpsc::unbounded_channel::<()>();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!(
                "\ncancelling: steps and jobs with always() or cancelled() still run (Ctrl+C again to quit now)"
            );
            let _ = interrupt_tx.send(());
            if tokio::signal::ctrl_c().await.is_ok() {
                // Los contenedores que queden los borra `remove_orphans` en la siguiente ejecución.
                std::process::exit(130);
            }
        }
    });

    let shared = Shared {
        workflow,
        args,
        image_map: &image_map,
        engine: &engine,
        actions: &actions,
        run: &run,
        workspace: &workspace,
        checkout: checkout.as_ref(),
        results: results.as_ref(),
        history: history.as_ref(),
        dep_cache: dep_cache.as_ref(),
        checks: checks.as_ref(),
        prefixed: max_jobs > 1 && workflow_runs_several(workflow, args.job.as_deref()),
    };
    let runner_errors = drive(&mut scheduler, &shared, &mut interrupts).await;

    let units = scheduler.units();
    let failed = units
        .iter()
        .filter(|unit| {
            !unit
                .conclusion()
                .is_some_and(|(conclusion, continue_on_error)| {
                    continue_on_error
                        || matches!(conclusion, JobConclusion::Success | JobConclusion::Skipped)
                })
        })
        .count();
    println!(
        "\n{} {}",
        scheduler.conclusion().as_str(),
        summary_line(units)
    );
    if let Some(history) = history {
        history.complete();
    }
    if let Some(server) = results {
        print_artifacts(&server, run.run_id);
        match server.prune_cache(args.actions_cache_max) {
            Ok(report) if report.removed > 0 => println!(
                "removed {} actions/cache entr{}, {} freed; {} left (limit {})",
                report.removed,
                if report.removed == 1 { "y" } else { "ies" },
                format_size(report.freed_bytes),
                format_size(report.total_bytes),
                format_size(args.actions_cache_max)
            ),
            Ok(_) => {}
            Err(error) => eprintln!("warning: cannot clean the actions/cache entries: {error}"),
        }
        if let Err(error) = server.shutdown().await {
            eprintln!("warning: {error}");
        }
    }
    if let Some(max_bytes) = args.dep_cache_max {
        prune_dependency_caches(&engine, marks.as_ref(), max_bytes).await;
    }
    for error in &runner_errors {
        eprintln!("error: {error}");
    }
    if failed == 0 && runner_errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{failed} of {} job(s) did not succeed",
            units.len()
        ))
    }
}

/// Bucle de la ejecución: hace lo que pide el planificador y le devuelve cada job que acaba,
/// hasta que no queda nada. Devuelve los errores del runner (Docker, historial…) para el final.
async fn drive(
    scheduler: &mut Scheduler<'_>,
    shared: &Shared<'_>,
    interrupts: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) -> Vec<String> {
    let mut running = FuturesUnordered::new();
    let mut handles: HashMap<UnitId, CancelHandle> = HashMap::new();
    let mut records: HashMap<UnitId, JobId> = HashMap::new();
    let mut runner_errors = Vec::new();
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
                    handles.insert(id, handle);
                    let record = records.get(&id).copied();
                    running.push(async move {
                        let end = run_unit(shared, &unit, token, record).await;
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
                        println!("\n▶ {name}\n  {reason}\n  {mark} {}", conclusion.as_str());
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
                    UnitEnd::RunnerError(error) => {
                        runner_errors.push(error);
                        scheduler.finished(id, JobConclusion::Failure, false, IndexMap::new());
                    }
                }
            }
            Some(()) = interrupts.recv(), if !scheduler.is_cancelled() => scheduler.cancel(),
        }
    }
}

/// Corre un job y, con `--checks`, lleva su check run de en curso a resultado.
async fn run_unit(
    shared: &Shared<'_>,
    unit: &Unit,
    token: CancelToken,
    record: Option<JobId>,
) -> UnitEnd {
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
    };
    checks
        .completed(unit.id, &unit.name, conclusion, &output)
        .await;
    end
}

/// Corre un job concreto: imagen, copia del checkout, entorno con su `needs`, servicio de
/// resultados e historial.
async fn run_unit_inner(
    shared: &Shared<'_>,
    unit: &Unit,
    token: CancelToken,
    record: Option<JobId>,
    mut check_log: Option<&mut JobLog>,
) -> UnitEnd {
    let printer = Printer {
        debug: shared.args.debug,
        prefix: if shared.prefixed {
            format!("{} | ", unit.name)
        } else {
            String::new()
        },
    };
    println!("\n▶ {}", unit.name);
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
    // El workspace es el checkout local: un `actions/checkout` del mismo repo no se corre
    // (ADR 0008), porque bajaría lo que ya está y sin token ni siquiera podría.
    environment.set_local_checkout(true);
    environment.set_actions_runtime(access.as_ref().map(|access| ActionsRuntime {
        results_url: access.results_url().to_owned(),
        token: access.token().to_owned(),
    }));

    let copy = match shared.checkout {
        Some(checkout) if !shared.args.bind => {
            let dest = work_dir(checkout, unit.id);
            if let Err(error) = copy_checkout(checkout, &dest) {
                not_run(JobConclusion::Failure, &error);
                return UnitEnd::RunnerError(error);
            }
            Some(dest)
        }
        _ => None,
    };
    let job_dir = copy.clone().unwrap_or_else(|| shared.workspace.to_owned());
    let mut spec = ContainerSpec::new(image, unit.name.clone(), job_dir.clone());
    spec.dependency_cache = shared.dep_cache.cloned();
    match std::fs::metadata(&job_dir) {
        Ok(owner) => spec.workspace_owner = Some((owner.uid(), owner.gid())),
        Err(error) => {
            let error = format!("{}: {error}", job_dir.display());
            not_run(JobConclusion::Failure, &error);
            return UnitEnd::RunnerError(error);
        }
    }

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
    if let Some(copy) = copy
        && let Err(error) = std::fs::remove_dir_all(&copy)
    {
        eprintln!(
            "warning: could not remove the job copy {}: {error}",
            copy.display()
        );
    }
    drop(access);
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

/// Si la ejecución puede tener más de un job (varios jobs o una matriz).
fn workflow_runs_several(workflow: &Workflow, only: Option<&str>) -> bool {
    let selected: Vec<&lcr_workflow::Job> = match only {
        None => workflow.jobs.values().collect(),
        Some(job) => {
            let mut ids = lcr_workflow::graph::transitive_needs(workflow, job);
            ids.insert(job.to_owned());
            ids.iter().filter_map(|id| workflow.jobs.get(id)).collect()
        }
    };
    selected.len() > 1 || selected.iter().any(|job| job.strategy.is_some())
}

/// `success 3 · failure 1 · skipped 2` de la ejecución.
fn summary_line(units: &[Unit]) -> String {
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

/// Los artefactos se quedan en disco como en GitHub (hasta que caducan): se dice dónde.
fn print_artifacts(server: &ResultsServer, run_id: u64) {
    match server.artifacts(run_id) {
        Ok(artifacts) if artifacts.is_empty() => {}
        Ok(artifacts) => {
            println!(
                "\nartifacts of this run in {}:",
                server.artifacts_dir(run_id).display()
            );
            for artifact in artifacts {
                println!(
                    "  {}/archive  {} ({} bytes, {})",
                    artifact.id, artifact.name, artifact.size_bytes, artifact.mime_type
                );
            }
        }
        Err(error) => eprintln!("warning: cannot list the artifacts of this run: {error}"),
    }
}

/// Cachés de dependencias del repo de la ejecución. Sin carpeta para las marcas de uso se usan
/// igual: la limpieza solo las verá como antiguas.
fn dependency_cache(repository: &str, marks: Option<UsageMarks>) -> Option<DependencyCache> {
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
async fn prune_dependency_caches(engine: &Engine, marks: Option<&UsageMarks>, max_bytes: u64) {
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

/// Arranca el servicio de resultados (caché y artefactos, ADR 0007) en la pasarela de Docker. Si
/// no se puede, los jobs corren igual y sus acciones de caché avisan de que no hay servicio.
async fn start_results(engine: &Engine) -> Option<ResultsServer> {
    let Some(root) = results_root() else {
        println!("[lcr] no cache or artifacts: cannot find a cache directory (set HOME)");
        return None;
    };
    let gateway = match engine.bridge_gateway().await {
        Ok(gateway) => gateway,
        Err(error) => {
            println!("[lcr] no cache or artifacts: {error}");
            return None;
        }
    };
    match ResultsServer::start(gateway.into(), &root).await {
        Ok(server) => Some(server),
        Err(error) => {
            println!("[lcr] no cache or artifacts: {error}");
            None
        }
    }
}

fn results_root() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map(|cache| cache.join("lcr").join("results"))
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

/// Las entradas de un lanzamiento manual, comprobadas como lo hace GitHub (ADR 0015). Sin
/// webhooks el botón «Run workflow» de GitHub no llega a lcr: `lcr run --event
/// workflow_dispatch` es la forma de lanzarlo, y tiene que rechazar lo mismo que GitHub.
fn dispatch_inputs(
    workflow: &Workflow,
    event: &str,
    specs: &[String],
) -> Result<DispatchInputs, String> {
    let given = parse_inputs(specs)?;
    if event != lcr_workflow::dispatch::DISPATCH_EVENT {
        if given.is_empty() {
            return Ok(DispatchInputs::default());
        }
        return Err(format!(
            "--input only applies to --event workflow_dispatch (the event is `{event}`)"
        ));
    }
    resolve_dispatch_inputs(&workflow.on, &given).map_err(|error| error.to_string())
}

/// `--input NAME=VALUE` de `workflow_dispatch`.
fn parse_inputs(specs: &[String]) -> Result<IndexMap<String, String>, String> {
    specs
        .iter()
        .map(|spec| {
            spec.split_once('=')
                .filter(|(name, _)| !name.trim().is_empty())
                .map(|(name, value)| (name.trim().to_owned(), value.to_owned()))
                .ok_or_else(|| format!("--input `{spec}`: expected NAME=VALUE"))
        })
        .collect()
}

/// La ejecución tal como se guarda en el historial. Muere con este proceso: si `lcr run` se
/// corta, el siguiente da por perdido lo que quedara pendiente.
fn new_run(run: &RunInfo, file: &Path, workspace: &Path) -> NewRun {
    let workflow_path = file
        .canonicalize()
        .ok()
        .and_then(|file| file.strip_prefix(workspace).ok().map(Path::to_owned))
        .unwrap_or_else(|| file.to_owned());
    NewRun {
        repository: run.repository.clone(),
        workflow_path: workflow_path.display().to_string(),
        workflow_name: run.workflow.clone(),
        event: run.event_name.clone(),
        git_ref: run.git_ref.clone(),
        sha: run.sha.clone(),
        tied_to_process: true,
    }
}

fn run_info(
    workflow: &Workflow,
    args: &RunArgs,
    workspace: &Path,
    checkout: Option<&Checkout>,
    inputs: &DispatchInputs,
) -> RunInfo {
    let git_ref = args
        .git_ref
        .clone()
        .or_else(|| checkout.and_then(|checkout| checkout.git_ref.clone()))
        .unwrap_or_else(|| "refs/heads/main".to_owned());
    let sha = checkout.map_or_else(|| ZERO_SHA.to_owned(), |checkout| checkout.sha.clone());
    let repository = checkout
        .and_then(|checkout| checkout.repository.clone())
        .unwrap_or_else(|| {
            let name = workspace
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "workspace".to_owned());
            format!("local/{name}")
        });
    let (owner, name) = repository
        .split_once('/')
        .map_or(("local", repository.as_str()), |(owner, name)| {
            (owner, name)
        });
    let default_branch = checkout
        .and_then(|checkout| checkout.default_branch.clone())
        .unwrap_or_else(|| "main".to_owned());
    let mut event = json!({
        "ref": git_ref,
        "repository": {
            "full_name": repository,
            "name": name,
            "owner": { "login": owner },
            "default_branch": default_branch,
        },
    });
    match args.event.as_str() {
        "push" => {
            event["before"] = JsonValue::String(ZERO_SHA.to_owned());
            event["after"] = JsonValue::String(sha.clone());
            event["head_commit"] = json!({ "id": sha });
        }
        "workflow_dispatch" => {
            event["inputs"] = json!(inputs.event);
        }
        _ => {}
    }
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |elapsed| elapsed.as_secs());
    RunInfo {
        repository: repository.clone(),
        sha,
        git_ref,
        event_name: args.event.clone(),
        event,
        actor: owner.to_owned(),
        // Sin `name:` GitHub enseña la ruta del fichero del workflow.
        workflow: workflow
            .name
            .clone()
            .unwrap_or_else(|| args.file.display().to_string()),
        run_id,
        run_number: 1,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".to_owned(),
    }
}

/// Los contextos que se conocen antes de empezar (`github`, `inputs`, `vars`): con ellos el
/// planificador evalúa el `if:` de cada job y expande su matriz.
fn base_contexts(run: &RunInfo, inputs: &DispatchInputs) -> Contexts {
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
        })),
    );
    contexts.insert("inputs", ExprValue::from(json!(inputs.context)));
    contexts.insert("vars", ExprValue::Object(IndexMap::new()));
    contexts
}

/// Directorio de la copia del checkout de un job, en la caché del usuario: así suele estar en el
/// mismo disco que el repo y `git clone --local` usa enlaces duros en vez de copiar `.git`.
fn work_dir(checkout: &Checkout, unit: UnitId) -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let name = checkout
        .root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_owned());
    cache
        .join("lcr")
        .join("work")
        .join(format!("{name}-{}-{}", std::process::id(), unit.0))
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
mod tests {
    use super::*;

    fn workflow(yaml: &str) -> Workflow {
        lcr_workflow::parse_workflow(yaml).expect("the test workflow parses")
    }

    const DISPATCHABLE: &str = "\
on:
  workflow_dispatch:
    inputs:
      debug:
        type: boolean
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: echo
";

    #[test]
    fn dispatch_inputs_reach_both_views() {
        let inputs = dispatch_inputs(
            &workflow(DISPATCHABLE),
            "workflow_dispatch",
            &["debug=true".to_owned()],
        )
        .expect("valid inputs");
        assert_eq!(inputs.context["debug"], json!(true));
        assert_eq!(inputs.event["debug"], "true");
    }

    #[test]
    fn inputs_outside_a_dispatch_are_refused() {
        let error = dispatch_inputs(&workflow(DISPATCHABLE), "push", &["debug=true".to_owned()])
            .expect_err("--input with push");
        assert!(error.contains("workflow_dispatch"), "{error}");
        assert_eq!(
            dispatch_inputs(&workflow(DISPATCHABLE), "push", &[]).expect("no inputs"),
            DispatchInputs::default()
        );
    }

    #[test]
    fn a_dispatch_of_a_workflow_without_the_trigger_is_refused() {
        let error = dispatch_inputs(
            &workflow("on: push\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n"),
            "workflow_dispatch",
            &[],
        )
        .expect_err("no workflow_dispatch trigger");
        assert!(error.starts_with("on: "), "{error}");
    }
}

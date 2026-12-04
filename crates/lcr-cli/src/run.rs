//! `lcr run`: ejecuta un job de un workflow sobre el checkout local, en Docker, pintando su log
//! en directo.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, ActionsRuntime, Annotation, AnnotationLevel, CancelHandle, ContainerSpec, Engine,
    ImageMap, ImageStatus, JobConclusion, JobEnvironment, JobEvent, JobResult, LogEntry,
    MatrixPosition, OutputStream, RunInfo, StepConclusion, StepResult, run_job,
};
use lcr_queue::{NewJob, NewRun};
use lcr_results::{JobGrant, ResultsServer};
use lcr_workflow::Workflow;
use lcr_workflow::expr::{Contexts, ExprValue};
use lcr_workflow::plan::{PlanEntry, PlannedJob, plan_job};
use serde_json::{Value as JsonValue, json};

use crate::checkout::{Checkout, copy_checkout, inspect};
use crate::history::History;

const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

/// Opciones de `lcr run` ya leídas de la línea de órdenes.
#[derive(Debug, Clone)]
pub struct RunArgs {
    pub file: PathBuf,
    pub job: String,
    pub event: String,
    pub git_ref: Option<String>,
    pub images: Vec<String>,
    pub workspace: PathBuf,
    pub bind: bool,
    pub debug: bool,
    pub inputs: Vec<String>,
    /// `None` para no guardar historial.
    pub history: Option<HistoryTarget>,
}

/// Dónde va el historial: la base de datos por defecto o una dada con `--state-db`.
#[derive(Debug, Clone)]
pub enum HistoryTarget {
    Default,
    Path(PathBuf),
}

pub fn run(workflow: &Workflow, args: &RunArgs) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    runtime.block_on(run_async(workflow, args))
}

async fn run_async(workflow: &Workflow, args: &RunArgs) -> Result<(), String> {
    let mut image_map = ImageMap::github_hosted();
    for spec in &args.images {
        image_map
            .apply_override(spec)
            .map_err(|error| format!("--image: {error}"))?;
    }
    let job = workflow.jobs.get(&args.job).ok_or_else(|| {
        let ids: Vec<&str> = workflow.jobs.keys().map(String::as_str).collect();
        format!(
            "job `{}` does not exist; this workflow has: {}",
            args.job,
            ids.join(", ")
        )
    })?;
    // Sin planificador no hay `needs` de verdad (resultados y salidas): correrlo con el contexto
    // vacío sería fingir.
    if !job.needs.is_empty() {
        return Err(format!(
            "job `{}` needs {}: jobs that depend on other jobs run with the scheduler, not alone",
            args.job,
            job.needs
                .iter()
                .map(|need| format!("`{need}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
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
    let inputs = parse_inputs(&args.inputs)?;
    let run = run_info(workflow, args, &workspace, checkout.as_ref(), &inputs);

    let planned = planned_jobs(job, &run, &inputs)?;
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
        let jobs: Vec<NewJob> = planned
            .iter()
            .map(|planned| NewJob {
                job_key: args.job.clone(),
                name: planned.name.clone(),
                runs_on: planned.runs_on.join(", "),
            })
            .collect();
        History::open(path, &new_run(&run, &args.file, &workspace), &jobs)
    });
    let results = start_results(&engine).await;

    let (handle, token) = CancelHandle::new();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!(
                "\ncancelling: steps with always() or cancelled() still run (Ctrl+C again to quit now)"
            );
            handle.cancel();
            if tokio::signal::ctrl_c().await.is_ok() {
                // Los contenedores que queden los borra `remove_orphans` en la siguiente ejecución.
                std::process::exit(130);
            }
        }
    });

    let total = planned.len();
    let mut failed = 0usize;
    for (index, planned) in planned.into_iter().enumerate() {
        if token.is_cancelled() {
            println!("\n▶ {}  not started: the run was cancelled", planned.name);
            if let Some(history) = &history {
                history.not_started(
                    index,
                    JobConclusion::Cancelled,
                    "not started: the run was cancelled",
                );
            }
            failed += 1;
            continue;
        }
        println!("\n▶ {}", planned.name);
        let image = match image_map.resolve(&planned.runs_on) {
            Ok(image) => image.to_owned(),
            Err(reason) => {
                println!("  unsupported: {reason}");
                if let Some(history) = &history {
                    history.not_started(
                        index,
                        JobConclusion::Failure,
                        &format!("unsupported: {reason}"),
                    );
                }
                failed += 1;
                continue;
            }
        };
        println!("  image {image}");
        if engine
            .ensure_image(&image)
            .await
            .map_err(|error| error.to_string())?
            == ImageStatus::Pulled
        {
            println!("  pulled {image}");
        }

        let position = planned.matrix.clone().map(|combination| MatrixPosition {
            combination,
            index,
            total,
        });
        let mut environment = JobEnvironment::new(
            workflow,
            &args.job,
            position.as_ref(),
            &run,
            &IndexMap::new(),
        )
        .map_err(|error| error.to_string())?;
        // Se revoca al soltarlo, al acabar el job.
        let access = match &results {
            Some(server) => match server.grant(job_grant(&run)) {
                Ok(access) => Some(access),
                Err(error) => {
                    println!("  [lcr] no cache or artifacts for this job: {error}");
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

        let copy = match &checkout {
            Some(checkout) if !args.bind => {
                let dest = work_dir(checkout, index);
                copy_checkout(checkout, &dest)?;
                Some(dest)
            }
            _ => None,
        };
        let job_dir = copy.clone().unwrap_or_else(|| workspace.clone());
        let mut spec = ContainerSpec::new(image, planned.name.clone(), job_dir.clone());
        let owner = std::fs::metadata(&job_dir)
            .map_err(|error| format!("{}: {error}", job_dir.display()))?;
        spec.workspace_owner = Some((owner.uid(), owner.gid()));

        let started = Instant::now();
        let mut printer = Printer { debug: args.debug };
        let mut live = history.as_ref().and_then(|history| history.start(index));
        let result = run_job(
            &engine,
            &spec,
            &actions,
            &mut environment,
            token.clone(),
            |event| {
                if let Some(live) = live.as_mut() {
                    live.record(&event);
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
        let result = result.map_err(|error| error.to_string());
        if let Some(history) = &history {
            history.finish(index, live, result.as_ref().map_err(String::as_str));
        }
        let result = result?;
        print_summary(&result, started.elapsed().as_secs_f64());
        if !passed(&result) {
            failed += 1;
        }
    }

    if let Some(history) = history {
        history.complete();
    }
    if let Some(server) = results {
        print_artifacts(&server, run.run_id);
        if let Err(error) = server.shutdown().await {
            eprintln!("warning: {error}");
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(format!("{failed} of {total} job(s) did not succeed"))
    }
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

fn passed(result: &JobResult) -> bool {
    result.continue_on_error || passed_strict(result)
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
    inputs: &IndexMap<String, String>,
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
            event["inputs"] = json!(inputs);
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

/// Expande la matriz del job con los contextos que se conocen antes de empezar.
fn planned_jobs(
    job: &lcr_workflow::Job,
    run: &RunInfo,
    inputs: &IndexMap<String, String>,
) -> Result<Vec<PlannedJob>, String> {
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
    contexts.insert("inputs", ExprValue::from(json!(inputs)));
    contexts.insert("vars", ExprValue::Object(IndexMap::new()));
    let entries = plan_job(job, &contexts).map_err(|error| error.to_string())?;
    entries
        .into_iter()
        .map(|entry| match entry {
            PlanEntry::Job(planned) => Ok(planned),
            PlanEntry::Deferred { job_id, reason } => Err(format!(
                "job `{job_id}` cannot be expanded before running: {reason}"
            )),
            PlanEntry::Reusable { job_id, uses } => Err(format!(
                "job `{job_id}` calls the reusable workflow `{uses}`, which lcr does not run yet"
            )),
        })
        .collect()
}

/// Directorio de la copia del checkout de un job, en la caché del usuario: así suele estar en el
/// mismo disco que el repo y `git clone --local` usa enlaces duros en vez de copiar `.git`.
fn work_dir(checkout: &Checkout, index: usize) -> PathBuf {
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
        .join(format!("{name}-{}-{index}", std::process::id()))
}

/// Pinta el log de un job en la terminal.
struct Printer {
    debug: bool,
}

impl Printer {
    fn event(&mut self, event: JobEvent<'_>) {
        match event {
            JobEvent::StepStarted { name, .. } => println!("  ── {name}"),
            JobEvent::StepLog { entry, .. } => self.entry(entry, "     "),
            JobEvent::StepFinished(step) => print_step_end(step),
            JobEvent::JobLog(entry) => self.entry(entry, "  "),
        }
    }

    fn entry(&self, entry: &LogEntry, indent: &str) {
        match entry {
            LogEntry::Output(line) => match line.stream {
                OutputStream::Stdout => println!("{indent}{}", line.text),
                OutputStream::Stderr => eprintln!("{indent}{}", line.text),
            },
            LogEntry::GroupStart(title) => println!("{indent}▸ {title}"),
            LogEntry::GroupEnd => {}
            LogEntry::Annotation(annotation) => println!("{indent}{}", annotation_text(annotation)),
            LogEntry::Debug(text) => {
                if self.debug {
                    println!("{indent}debug: {text}");
                }
            }
            LogEntry::Runner(text) => println!("{indent}[lcr] {text}"),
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

fn print_step_end(step: &StepResult) {
    match (step.outcome, step.conclusion) {
        (StepConclusion::Skipped, _) => println!("  ── {}  (skipped)", step.name),
        (StepConclusion::Success, _) => println!("     ✓ success"),
        (StepConclusion::Failure, StepConclusion::Success) => {
            println!("     ✗ failure (allowed by continue-on-error)");
        }
        (StepConclusion::Failure, _) => println!("     ✗ failure"),
        (StepConclusion::Cancelled, _) => println!("     ⊘ cancelled"),
    }
}

fn print_summary(result: &JobResult, seconds: f64) {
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
    println!(
        "  {mark} {}{tolerated} in {seconds:.1}s",
        result.conclusion.as_str()
    );
    for (step, reason) in result.unsupported() {
        println!(
            "  unsupported: step {} `{}`: {reason}",
            step.index + 1,
            step.name
        );
    }
    for (key, value) in &result.outputs {
        println!("  output {key}={value}");
    }
}

fn passed_strict(result: &JobResult) -> bool {
    matches!(
        result.conclusion,
        JobConclusion::Success | JobConclusion::Skipped
    )
}

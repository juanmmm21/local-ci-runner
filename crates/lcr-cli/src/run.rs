//! `lcr run`: ejecuta un workflow (o un job y los que necesita) sobre el checkout local, en
//! Docker, con el planificador de `lcr-queue` decidiendo qué corre y cuándo, y pintando el log
//! en directo.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use lcr_exec::{ActionStore, Engine, ImageMap, RunInfo, UsageMarks};
use lcr_queue::{Limits, NewRun, Scheduler};
use lcr_results::ResultsServer;
use lcr_workflow::{DispatchInputs, Workflow, resolve_dispatch_inputs};
use serde_json::{Value as JsonValue, json};

use crate::checkout::{Checkout, inspect};
use crate::checks::{CheckReporter, CheckTarget};
use crate::execute::{
    JobWorkspace, RunSecrets, Shared, base_contexts, dependency_cache, drive, failed_units,
    prune_actions_cache, prune_dependency_caches, start_results, summary_line,
};
use crate::history::History;
use crate::secrets::Secrets;

pub const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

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
    /// Fichero de secretos (ADR 0026): `lcr run` es Juan en su propio checkout, de confianza.
    pub secrets_file: Option<PathBuf>,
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

async fn run_async(workflow: &Workflow, args: &RunArgs) -> Result<(), String> {
    let signals = crate::stop::StopSignals::listen()?;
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
    let secrets = args
        .secrets_file
        .as_deref()
        .map(|path| {
            let values =
                Secrets::load(path).map_err(|problem| format!("--secrets-file: {problem}"))?;
            println!("[lcr] {} secret(s) from {}", values.len(), path.display());
            Ok::<_, String>(RunSecrets { values, note: None })
        })
        .transpose()?;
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

    let (cancel_tx, mut cancel) = tokio::sync::watch::channel(false);
    crate::stop::on_stop(signals, move |signal| {
        eprintln!(
            "\n{signal}: cancelling; steps and jobs with always() or cancelled() still run ({})",
            signal.again_hint()
        );
        let _ = cancel_tx.send(true);
    });

    let shared = Shared {
        workflow,
        image_map: &image_map,
        engine: &engine,
        actions: &actions,
        run: &run,
        workspace: match &checkout {
            Some(checkout) if !args.bind => JobWorkspace::Copy(checkout),
            _ => JobWorkspace::Bind(&workspace),
        },
        results: results.as_ref(),
        history: history.as_ref(),
        dep_cache: dep_cache.as_ref(),
        checks: checks.as_ref(),
        job_tokens: None,
        secrets: secrets.as_ref(),
        slots: None,
        job_groups: None,
        debug: args.debug,
        log_prefix: String::new(),
        prefixed: max_jobs > 1 && workflow_runs_several(workflow, args.job.as_deref()),
    };
    let runner_errors = drive(&mut scheduler, &shared, &mut cancel).await;

    let units = scheduler.units();
    let failed = failed_units(units);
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
        prune_actions_cache(&server, args.actions_cache_max);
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

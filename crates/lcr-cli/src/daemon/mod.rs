//! `lcr daemon`: vigila los repos de la configuración y corre los workflows que dispara cada
//! cambio, con sus checks en GitHub. Junta el sondeo con `ETag` (ADR 0013), los workflows leídos
//! en el commit del evento (sin checkout, ADR 0016), los filtros de `on:` y el motor de `lcr run`
//! (ADR 0017).
//!
//! Dos tareas en el mismo hilo: una sondea los repos y pide ejecuciones, otra las corre (varias a
//! la vez, con un límite de jobs para todas). La foto de un repo solo se guarda cuando todo lo que
//! trajo su sondeo ha terminado: si el demonio se para a medias, al volver se lanza otra vez.

pub mod config;
pub mod event;
pub mod firewall;
pub mod group;
pub mod notify;
pub mod rerun;
pub mod schedule;
pub mod trust;
pub mod unit;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::future::LocalBoxFuture;
use futures_util::stream::FuturesUnordered;
use lcr_exec::{ActionStore, Engine, RunInfo, UsageMarks};
use lcr_github::{
    AccessToken, AppCredentials, DEFAULT_API_URL, GithubApp, GithubError, Installation,
    InstallationTokens, MergeCommit, PolledEvent, RepoEvent, RepoPoller, RepoSnapshot,
    RerunRequest, RerunWatcher, WorkflowFile,
};
use lcr_queue::{
    Admission, GroupHolder, Limits, NewRun, RunId, Scheduler, Store, UnitId, default_path,
};
use lcr_results::ResultsServer;
use lcr_workflow::graph::job_stages;
use lcr_workflow::{
    DispatchInputs, TriggerDecision, Workflow, format_utc_minute, parse_workflow, skip_instruction,
};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::checks::{CheckReporter, CheckSite, check_conclusion, not_run_output};
use crate::execute::{
    JobTokens, JobWorkspace, RunSecrets, Shared, base_contexts, dependency_cache, drive,
    prune_actions_cache, prune_dependency_caches, start_results, summary_line,
};
use crate::history::History;
use crate::job_groups::{JobGroups, RunGroupEvent};
use crate::run::default_max_jobs;
use crate::secrets::Secrets;
use crate::size::format_size;

pub use config::{DaemonConfig, RepoConfig, default_config_path};
use event::{EventSite, check_sha, event_run_info, schedule_run_info};
use rerun::{RERUN_WINDOW_DAYS, RunSeed, rerun_info, runs_to_repeat};
use schedule::{Schedules, timetable};
use trust::Trust;

/// Vueltas que se reintenta un evento que no se pudo atender (commit de fusión aún sin calcular,
/// GitHub caído) antes de darlo por perdido.
const MAX_ATTEMPTS: u32 = 10;

pub struct DaemonArgs {
    pub config: PathBuf,
    pub once: bool,
    /// Solo decir qué se lanzaría.
    pub dry_run: bool,
}

/// Qué pasaría con un workflow ante un evento.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Run {
        name: String,
        jobs: usize,
        workflow: Box<Workflow>,
    },
    Skip(String),
    /// El workflow no se puede leer: GitHub tampoco lo correría, y lcr lo dice.
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowOutcome {
    pub path: String,
    pub verdict: Verdict,
}

/// Decide, para cada workflow vigilado del commit, si el evento lo dispara. Lógica pura: los
/// ficheros ya vienen leídos de GitHub.
pub fn decide_workflows(
    event: &PolledEvent,
    files: &[WorkflowFile],
    repo: &RepoConfig,
) -> Vec<WorkflowOutcome> {
    let trigger = event.trigger_event();
    files
        .iter()
        .filter(|file| repo.watches_workflow(file.file_name()))
        .map(|file| {
            let verdict = match parse_workflow(&file.source) {
                Err(problem) => Verdict::Invalid(problem.to_string()),
                Ok(workflow) => match (job_stages(&workflow), workflow.on.decide(&trigger)) {
                    (Err(problem), _) => Verdict::Invalid(problem.to_string()),
                    (_, Err(problem)) => Verdict::Invalid(problem.to_string()),
                    (Ok(_), Ok(TriggerDecision::Skip(reason))) => Verdict::Skip(reason.to_string()),
                    (Ok(_), Ok(TriggerDecision::Run)) => Verdict::Run {
                        name: workflow.name.clone().unwrap_or_else(|| file.path.clone()),
                        jobs: workflow.jobs.len(),
                        workflow: Box::new(workflow),
                    },
                },
            };
            WorkflowOutcome {
                path: file.path.clone(),
                verdict,
            }
        })
        .collect()
}

/// Una línea que dice qué ha pasado en el repo.
pub fn describe_event(event: &PolledEvent, repository: &str) -> String {
    match &event.event {
        RepoEvent::Push { git_ref, after, .. } => {
            format!("push to {git_ref} ({})", short(after))
        }
        RepoEvent::PullRequest { action, pull } => {
            let fork = if pull.is_from_fork(repository) {
                ", from a fork: no secrets, no dependency cache"
            } else {
                ""
            };
            format!(
                "pull request #{} {} ({} → {}, head {}){fork}",
                pull.number,
                action.as_str(),
                pull.head_ref,
                pull.base_ref,
                short(&pull.head_sha)
            )
        }
    }
}

/// Los límites con los que correrían los jobs, para ver de un vistazo que la configuración se
/// ha leído como se quería.
pub fn describe_limits(config: &DaemonConfig) -> String {
    let jobs = match config.max_jobs {
        Some(count) => format!("at most {} at once", crate::plural(count, "job")),
        None => "as many jobs at once as fit in half the CPU cores".to_owned(),
    };
    let dependencies = match config.dep_cache_max {
        Some(bytes) => format!("dependency caches up to {}", format_size(bytes)),
        None => "no dependency caches".to_owned(),
    };
    let image = match config.images.resolve(&["ubuntu-latest".to_owned()]) {
        Ok(image) => format!("ubuntu-latest on {image}"),
        Err(reason) => format!("ubuntu-latest unsupported: {reason}"),
    };
    format!(
        "{jobs}; {dependencies}; actions/cache up to {}; {image}",
        format_size(config.actions_cache_max)
    )
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Un evento que hay que volver a intentar en la vuelta siguiente.
struct Pending {
    event: PolledEvent,
    attempts: u32,
}

/// Un repo vigilado con su sondeo.
struct Watched {
    config: RepoConfig,
    installation: Installation,
    poller: RepoPoller,
    /// Los commits con checks de lcr, por si alguien pide «Re-run» (ADR 0015).
    reruns: RerunWatcher,
    /// Los `cron` de sus workflows y hasta cuándo se han mirado (ADR 0027).
    schedules: Schedules,
    retry: Vec<Pending>,
    /// Ejecuciones lanzadas por eventos de este repo que aún no han terminado.
    in_flight: usize,
    /// La foto en memoria va por delante de la guardada.
    unsaved: bool,
    /// En seco, en cuanto se ve un evento la foto ya no se guarda: el demonio de verdad tiene
    /// que verlo y lanzarlo.
    hold: bool,
}

/// Una ejecución que pide la tarea que sondea a la que corre.
struct RunRequest {
    /// Índice del repo en la lista de vigilados, para avisar al acabar.
    repo: usize,
    workflow: Box<Workflow>,
    workflow_path: String,
    run: RunInfo,
    head_sha: String,
    installation: Installation,
    from_fork: bool,
}

/// Lo que comparte la tarea que sondea.
struct Watcher<'a> {
    app: &'a GithubApp,
    tokens: &'a InstallationTokens,
    store: &'a Store,
    dry_run: bool,
    requests: mpsc::UnboundedSender<RunRequest>,
}

pub fn run(args: &DaemonArgs) -> Result<(), String> {
    let config = DaemonConfig::load(&args.config, crate::github::default_key_path())?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|problem| format!("cannot start the async runtime: {problem}"))?
        .block_on(run_async(&config, args))
}

async fn run_async(config: &DaemonConfig, args: &DaemonArgs) -> Result<(), String> {
    let signals = crate::stop::StopSignals::listen()?;
    let pem = crate::github::read_key(&config.app_key)?;
    let credentials = AppCredentials::from_pem(config.app_id.to_string(), &pem)
        .map_err(|problem| problem.to_string())?;
    let api_url = config.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
    let app =
        Arc::new(GithubApp::new(credentials, api_url).map_err(|problem| problem.to_string())?);
    let tokens = Arc::new(InstallationTokens::new(app.clone()));

    let db_path = config
        .state_db
        .clone()
        .or_else(default_path)
        .ok_or("cannot find a state directory for the database (set HOME or state-db)")?;
    let store =
        Store::open(&db_path).map_err(|problem| format!("{}: {problem}", db_path.display()))?;
    if !args.dry_run {
        let recovery = store
            .recover_interrupted()
            .map_err(|problem| format!("{}: {problem}", db_path.display()))?;
        if !recovery.interrupted_jobs.is_empty() {
            println!(
                "marked {} job(s) as failed: an earlier lcr stopped while running them",
                recovery.interrupted_jobs.len()
            );
        }
    }

    let mut watched = Vec::new();
    for repo in &config.repos {
        let installation = match app.repo_installation(&repo.owner, &repo.name).await {
            Ok(installation) => installation,
            Err(problem) => {
                eprintln!("{}: not watched: {problem}", repo.full_name());
                continue;
            }
        };
        let mut poller = RepoPoller::new(app.clone(), &repo.owner, &repo.name);
        match load_snapshot(&store, &repo.full_name()) {
            Ok(Some(snapshot)) => poller = poller.with_snapshot(snapshot),
            Ok(None) => {}
            Err(problem) => eprintln!(
                "{}: starting from a new snapshot: {problem}",
                repo.full_name()
            ),
        }
        let mut reruns = RerunWatcher::new(app.clone(), &repo.owner, &repo.name, config.app_id);
        rewatch_recent_runs(&store, &repo.full_name(), &mut reruns);
        let schedules = match store.schedule_marks(&repo.full_name()) {
            Ok(marks) => Schedules::from_marks(marks),
            Err(problem) => {
                eprintln!(
                    "{}: scheduled runs missed while stopped are not recovered: {problem}",
                    repo.full_name()
                );
                Schedules::default()
            }
        };
        watched.push(Watched {
            config: repo.clone(),
            installation,
            poller,
            reruns,
            schedules,
            retry: Vec::new(),
            in_flight: 0,
            unsaved: false,
            hold: false,
        });
    }
    if watched.is_empty() {
        return Err("none of the configured repositories can be watched".to_owned());
    }
    let every = format!(
        "watching {} every {} s",
        crate::plural(watched.len(), "repository"),
        config.poll_interval.as_secs()
    );
    if args.dry_run {
        println!("lcr daemon (dry run): {every}; nothing is run");
    } else {
        println!("lcr daemon: {every}");
    }
    println!("{}", describe_limits(config));

    let (runner, group_events) = if args.dry_run {
        (None, None)
    } else {
        let (runner, events) = Runner::start(config, app.clone(), tokens.clone(), &db_path).await?;
        (Some(runner), Some(events))
    };
    let (cancel_tx, cancel) = watch::channel(false);
    let dry_run = args.dry_run;
    crate::stop::on_stop(signals, move |signal| {
        if dry_run {
            eprintln!("\n{signal}: stopping");
        } else {
            eprintln!(
                "\n{signal}: stopping; running jobs are cancelled and waiting runs closed ({})",
                signal.again_hint()
            );
        }
        let _ = cancel_tx.send(true);
    });

    let (requests_tx, requests_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = mpsc::unbounded_channel();
    let watcher = Watcher {
        app: &app,
        tokens: &tokens,
        store: &store,
        dry_run,
        requests: requests_tx,
    };
    let running = async {
        if let (Some(runner), Some(group_events)) = (&runner, group_events) {
            runner
                .serve(requests_rx, group_events, done_tx, cancel.clone())
                .await;
        }
    };
    let (watched_result, ()) = tokio::join!(
        watch_loop(
            watcher,
            &mut watched,
            config.poll_interval,
            args.once,
            done_rx,
            cancel.clone()
        ),
        running
    );
    if let Some(runner) = runner {
        runner.shutdown().await;
    }
    watched_result
}

/// Sondea los repos cada `interval` y pide sus ejecuciones; entre vuelta y vuelta apunta las que
/// acaban para guardar las fotos. Al soltar `watcher` (al salir) la tarea que corre termina.
async fn watch_loop(
    watcher: Watcher<'_>,
    watched: &mut [Watched],
    interval: std::time::Duration,
    once: bool,
    mut done: mpsc::UnboundedReceiver<usize>,
    mut cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    loop {
        for (index, repo) in watched.iter_mut().enumerate() {
            if let Err(problem) = poll_repo(&watcher, index, repo).await {
                eprintln!("{}: {problem}", repo.config.full_name());
            }
            save_if_settled(watcher.store, repo, watcher.dry_run);
        }
        if once {
            while watched.iter().any(|repo| repo.in_flight > 0) {
                tokio::select! {
                    Some(index) = done.recv() => finished(watcher.store, watched, index),
                    Ok(()) = cancel.changed() => if *cancel.borrow() {
                        return Ok(());
                    },
                }
            }
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + interval;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                Some(index) = done.recv() => finished(watcher.store, watched, index),
                Ok(()) = cancel.changed() => if *cancel.borrow() {
                    println!("stopped");
                    return Ok(());
                },
            }
        }
    }
}

fn finished(store: &Store, watched: &mut [Watched], index: usize) {
    if let Some(repo) = watched.get_mut(index) {
        repo.in_flight = repo.in_flight.saturating_sub(1);
        // En seco no se lanza nada, así que nunca llega aquí.
        save_if_settled(store, repo, false);
    }
}

/// Guarda la foto del repo y las marcas de sus `schedule` si todo lo que trajeron sus sondeos
/// está atendido. En seco las marcas no se guardan nunca: lo que tocó lo tiene que lanzar el
/// demonio de verdad.
fn save_if_settled(store: &Store, repo: &mut Watched, dry_run: bool) {
    if repo.in_flight > 0 {
        return;
    }
    if !dry_run && repo.schedules.is_unsaved() {
        match store.replace_schedule_marks(&repo.config.full_name(), &repo.schedules.marks()) {
            Ok(()) => repo.schedules.saved(),
            Err(problem) => eprintln!(
                "{}: cannot save the schedule marks: {problem}",
                repo.config.full_name()
            ),
        }
    }
    if !repo.unsaved || repo.hold || !repo.retry.is_empty() {
        return;
    }
    let Some(snapshot) = repo.poller.snapshot() else {
        return;
    };
    let saved = serde_json::to_string(snapshot)
        .map_err(|problem| problem.to_string())
        .and_then(|text| {
            store
                .save_poll_snapshot(&repo.config.full_name(), &text)
                .map_err(|problem| problem.to_string())
        });
    match saved {
        Ok(()) => repo.unsaved = false,
        Err(problem) => eprintln!(
            "{}: cannot save the snapshot: {problem}",
            repo.config.full_name()
        ),
    }
}

/// Tras un reinicio, vuelve a vigilar los commits de las ejecuciones recientes: un «Re-run»
/// pulsado mientras el demonio estaba parado también se ve.
fn rewatch_recent_runs(store: &Store, repository: &str, reruns: &mut RerunWatcher) {
    let since_secs = seconds_now().saturating_sub(RERUN_WINDOW_DAYS * 24 * 60 * 60);
    let since_ms = i64::try_from(since_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    let seeds = match store.run_seeds_since(repository, since_ms) {
        Ok(seeds) => seeds,
        Err(problem) => {
            eprintln!("{repository}: earlier runs cannot be re-run from GitHub: {problem}");
            return;
        }
    };
    for stored in seeds {
        // Una semilla ilegible solo pierde su re-run; las demás siguen.
        if let Ok(seed) = RunSeed::parse(&stored.seed) {
            let since = u64::try_from(stored.created_at / 1000).unwrap_or(since_secs);
            reruns.watch(&seed.check_sha, since);
        }
    }
}

fn load_snapshot(store: &Store, repository: &str) -> Result<Option<RepoSnapshot>, String> {
    let Some(text) = store
        .poll_snapshot(repository)
        .map_err(|problem| problem.to_string())?
    else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|problem| format!("the saved snapshot is unreadable: {problem}"))
}

async fn poll_repo(watcher: &Watcher<'_>, index: usize, repo: &mut Watched) -> Result<(), String> {
    let name = repo.config.full_name();
    let token = watcher
        .tokens
        .token(repo.installation.id)
        .await
        .map_err(|problem| problem.to_string())?;
    for pending in std::mem::take(&mut repo.retry) {
        handle_event(
            watcher,
            index,
            repo,
            &token,
            pending.event,
            pending.attempts,
        )
        .await;
    }
    let report = match repo.poller.poll(&token).await {
        Ok(report) => report,
        Err(problem) => {
            if matches!(problem, GithubError::Api { status: 401, .. }) {
                watcher.tokens.forget(repo.installation.id).await;
            }
            return Err(format!("polling failed: {problem}"));
        }
    };
    if report.baseline {
        println!("{name}: first look, snapshot taken");
    }
    repo.unsaved = true;
    if watcher.dry_run && !report.events.is_empty() {
        repo.hold = true;
    }
    for event in report.events {
        handle_event(watcher, index, repo, &token, event, 0).await;
    }
    poll_schedules(watcher, index, repo, &token).await;
    poll_reruns(watcher, index, repo, &token).await
}

/// Lanza los `schedule` a los que les ha llegado la hora, en la punta de la rama por defecto,
/// como GitHub. El horario se relee solo cuando esa punta se mueve.
async fn poll_schedules(
    watcher: &Watcher<'_>,
    index: usize,
    repo: &mut Watched,
    token: &AccessToken,
) {
    let name = repo.config.full_name();
    let Some(snapshot) = repo.poller.snapshot() else {
        return;
    };
    let default_branch = snapshot.default_branch.clone();
    let Some(head) = snapshot.branches.get(&default_branch).cloned() else {
        return;
    };
    let now = seconds_now();
    if repo.schedules.head() != Some(head.as_str()) {
        let files = match watcher
            .app
            .workflow_files(token, &repo.config.owner, &repo.config.name, &head)
            .await
        {
            Ok(files) => files,
            Err(problem) => {
                // Sin horario nuevo no se mueven las marcas: se reintenta en la vuelta siguiente.
                eprintln!(
                    "{name}: cannot read the scheduled workflows at {}: {problem}",
                    short(&head)
                );
                return;
            }
        };
        let table = timetable(&head, &files, &repo.config);
        for problem in &table.problems {
            println!("{name}: its schedule is not read: {problem}");
        }
        repo.schedules.set_timetable(table, now);
    }
    for due in repo.schedules.due(now) {
        let scheduled = due.scheduled;
        let late = if now.saturating_sub(due.slot) >= 5 * 60 {
            ", missed while lcr was not running"
        } else {
            ""
        };
        println!(
            "{name}: schedule `{}` at {}{late} ({default_branch} at {})",
            scheduled.cron,
            format_utc_minute(due.slot),
            short(&head)
        );
        let verb = if watcher.dry_run {
            "would run"
        } else {
            "run      "
        };
        println!(
            "  {verb}  {} — {} ({})",
            scheduled.workflow_path,
            scheduled.workflow_name,
            crate::plural(scheduled.workflow.jobs.len(), "job")
        );
        if watcher.dry_run {
            continue;
        }
        let site = EventSite {
            repository: &name,
            default_branch: &default_branch,
            commit: &head,
        };
        let request = RunRequest {
            repo: index,
            run: schedule_run_info(&site, scheduled.cron.expression(), scheduled.workflow_name),
            workflow: scheduled.workflow,
            workflow_path: scheduled.workflow_path,
            head_sha: head.clone(),
            installation: repo.installation.clone(),
            from_fork: false,
        };
        repo.reruns.watch(&request.head_sha, seconds_now());
        if watcher.requests.send(request).is_ok() {
            repo.in_flight += 1;
        }
    }
}

/// Mira si alguien ha pedido «Re-run» en los commits con checks de lcr y repite sus ejecuciones.
async fn poll_reruns(
    watcher: &Watcher<'_>,
    index: usize,
    repo: &mut Watched,
    token: &AccessToken,
) -> Result<(), String> {
    let window = RERUN_WINDOW_DAYS * 24 * 60 * 60;
    repo.reruns
        .expire_before(seconds_now().saturating_sub(window));
    let report = match repo.reruns.poll(token).await {
        Ok(report) => report,
        Err(problem) => {
            if matches!(problem, GithubError::Api { status: 401, .. }) {
                watcher.tokens.forget(repo.installation.id).await;
            }
            return Err(format!("looking for re-runs failed: {problem}"));
        }
    };
    for request in report.requests {
        handle_rerun(watcher, index, repo, token, &request).await;
    }
    Ok(())
}

/// Repite cada ejecución de lcr que tenía checks en el suite. La API no dice qué botón se
/// pulsó, así que se repiten todas (ADR 0015).
async fn handle_rerun(
    watcher: &Watcher<'_>,
    index: usize,
    repo: &mut Watched,
    token: &AccessToken,
    request: &RerunRequest,
) {
    let name = repo.config.full_name();
    println!("{name}: re-run requested on {}", short(&request.head_sha));
    let run_ids = runs_to_repeat(request);
    if run_ids.is_empty() {
        println!("  none of its checks come from a run of lcr: nothing to re-run");
    }
    for run_id in run_ids {
        match rerun_request(watcher, index, repo, token, run_id).await {
            Ok(Some(request)) => {
                let verb = if watcher.dry_run {
                    "would re-run"
                } else {
                    "re-run      "
                };
                println!(
                    "  {verb} {} — {} (run {run_id}, attempt {})",
                    request.workflow_path, request.run.workflow, request.run.run_attempt
                );
                if watcher.dry_run {
                    continue;
                }
                repo.reruns.watch(&request.head_sha, seconds_now());
                if watcher.requests.send(request).is_ok() {
                    repo.in_flight += 1;
                }
            }
            Ok(None) => {}
            // El suite ya se dio por entregado: hay que volver a pulsar el botón.
            Err(reason) => println!("  cannot re-run run {run_id}: {reason}; press Re-run again"),
        }
    }
}

/// La ejecución que repite `run_id`, sacada del historial. `None` (y el motivo al log) si no se
/// debe repetir.
async fn rerun_request(
    watcher: &Watcher<'_>,
    index: usize,
    repo: &Watched,
    token: &AccessToken,
    run_id: u64,
) -> Result<Option<RunRequest>, String> {
    let name = repo.config.full_name();
    let id = RunId(i64::try_from(run_id).map_err(|_| "the run id is out of range".to_owned())?);
    let Some(stored) = watcher
        .store
        .run(id)
        .map_err(|problem| problem.to_string())?
    else {
        println!("  skip         run {run_id}: not in the history of this lcr");
        return Ok(None);
    };
    if !stored.repository.eq_ignore_ascii_case(&name) {
        println!(
            "  skip         run {run_id}: it belongs to {}",
            stored.repository
        );
        return Ok(None);
    }
    let Some(seed) = watcher
        .store
        .run_seed(id)
        .map_err(|problem| problem.to_string())?
    else {
        println!("  skip         run {run_id}: it was not started by lcr daemon");
        return Ok(None);
    };
    let seed = RunSeed::parse(&seed)?;
    let file_name = stored
        .workflow_path
        .rsplit('/')
        .next()
        .unwrap_or(&stored.workflow_path);
    if !repo.config.watches_workflow(file_name) {
        println!(
            "  skip         {}: no longer in the watched workflows",
            stored.workflow_path
        );
        return Ok(None);
    }
    // El workflow tal como estaba en el commit que corrió, no el de hoy en la rama.
    let files = watcher
        .app
        .workflow_files(token, &repo.config.owner, &repo.config.name, &stored.sha)
        .await
        .map_err(|problem| format!("cannot read its workflows: {problem}"))?;
    let Some(file) = files.iter().find(|file| file.path == stored.workflow_path) else {
        return Err(format!(
            "{} is not in {} any more",
            stored.workflow_path,
            short(&stored.sha)
        ));
    };
    let workflow = parse_workflow(&file.source).map_err(|problem| problem.to_string())?;
    Ok(Some(RunRequest {
        repo: index,
        workflow: Box::new(workflow),
        workflow_path: stored.workflow_path.clone(),
        run: rerun_info(&stored, &seed),
        head_sha: seed.check_sha.clone(),
        installation: repo.installation.clone(),
        from_fork: seed.from_fork,
    }))
}

async fn handle_event(
    watcher: &Watcher<'_>,
    index: usize,
    repo: &mut Watched,
    token: &AccessToken,
    event: PolledEvent,
    attempts: u32,
) {
    let name = repo.config.full_name();
    let again = if attempts > 0 {
        format!(" (attempt {})", attempts + 1)
    } else {
        String::new()
    };
    println!("{name}: {}{again}", describe_event(&event, &name));
    let lookup = match workflows_for(watcher.app, token, &repo.config, &event).await {
        Ok(lookup) => lookup,
        Err(problem) => Lookup::Retry(format!("cannot read its workflows: {problem}")),
    };
    let (commit, files) = match lookup {
        Lookup::Files { commit, files } => (commit, files),
        Lookup::Nothing(reason) => {
            println!("  nothing to run: {reason}");
            return;
        }
        Lookup::Retry(reason) => {
            if attempts + 1 < MAX_ATTEMPTS {
                println!("  {reason}; trying again in the next poll");
                repo.retry.push(Pending {
                    event,
                    attempts: attempts + 1,
                });
            } else {
                println!("  {reason}; giving up after {MAX_ATTEMPTS} attempts");
            }
            return;
        }
    };
    let outcomes = decide_workflows(&event, &files, &repo.config);
    if outcomes.is_empty() {
        println!("  no watched workflows in that commit");
    }
    let default_branch = repo
        .poller
        .snapshot()
        .map(|snapshot| snapshot.default_branch.clone())
        .unwrap_or_else(|| "main".to_owned());
    let from_fork = match &event.event {
        RepoEvent::PullRequest { pull, .. } => pull.is_from_fork(&name),
        RepoEvent::Push { .. } => false,
    };
    for outcome in outcomes {
        match outcome.verdict {
            Verdict::Run {
                name: workflow_name,
                jobs,
                workflow,
            } => {
                let verb = if watcher.dry_run {
                    "would run"
                } else {
                    "run      "
                };
                println!(
                    "  {verb}  {} — {workflow_name} ({})",
                    outcome.path,
                    crate::plural(jobs, "job")
                );
                if watcher.dry_run {
                    continue;
                }
                let site = EventSite {
                    repository: &name,
                    default_branch: &default_branch,
                    commit: &commit,
                };
                let request = RunRequest {
                    repo: index,
                    run: event_run_info(&site, &event, workflow_name),
                    workflow,
                    workflow_path: outcome.path,
                    head_sha: check_sha(&event).to_owned(),
                    installation: repo.installation.clone(),
                    from_fork,
                };
                repo.reruns.watch(&request.head_sha, seconds_now());
                if watcher.requests.send(request).is_ok() {
                    repo.in_flight += 1;
                }
            }
            Verdict::Skip(reason) => println!("  skip       {}: {reason}", outcome.path),
            Verdict::Invalid(reason) => println!("  invalid    {}: {reason}", outcome.path),
        }
    }
}

/// Qué hacer con un evento según su commit.
enum Lookup {
    /// Los workflows del commit en el que corren.
    Files {
        commit: String,
        files: Vec<WorkflowFile>,
    },
    /// No se lanza nada, como en GitHub.
    Nothing(String),
    /// Aún no se puede saber: se reintenta en la vuelta siguiente.
    Retry(String),
}

/// Los workflows con los que GitHub atendería el evento: en un push, los del commit empujado;
/// en un pull request, los del commit de fusión de prueba.
async fn workflows_for(
    app: &GithubApp,
    token: &AccessToken,
    repo: &RepoConfig,
    event: &PolledEvent,
) -> Result<Lookup, GithubError> {
    let message = app
        .commit_message(token, &repo.owner, &repo.name, check_sha(event))
        .await?;
    if let Some(instruction) = skip_instruction(&message) {
        return Ok(Lookup::Nothing(format!(
            "the commit message says `{instruction}`, so GitHub does not run its workflows either"
        )));
    }
    let commit = match &event.event {
        RepoEvent::Push { after, .. } => after.clone(),
        RepoEvent::PullRequest { pull, .. } => {
            match app
                .merge_commit(token, &repo.owner, &repo.name, pull.number)
                .await?
            {
                MergeCommit::Ready(sha) => sha,
                MergeCommit::Conflicts => {
                    return Ok(Lookup::Nothing(
                        "the pull request has conflicts with its base; GitHub does not run its \
                         workflows either"
                            .to_owned(),
                    ));
                }
                MergeCommit::NotReady => {
                    return Ok(Lookup::Retry(
                        "GitHub is still preparing the merge commit of the pull request".to_owned(),
                    ));
                }
            }
        }
    };
    let files = app
        .workflow_files(token, &repo.owner, &repo.name, &commit)
        .await?;
    Ok(Lookup::Files { commit, files })
}

/// Lo que comparten todas las ejecuciones del demonio.
struct Runner<'a> {
    config: &'a DaemonConfig,
    app: Arc<GithubApp>,
    tokens: Arc<InstallationTokens>,
    db_path: &'a Path,
    engine: Engine,
    actions: ActionStore,
    results: Option<ResultsServer>,
    marks: Option<UsageMarks>,
    max_jobs: usize,
    /// Plazas de jobs para todas las ejecuciones juntas.
    slots: Semaphore,
    /// Los grupos de `concurrency` entre ejecuciones, de workflow y de job, con su propio
    /// almacén; el historial de cada ejecución va por su lado.
    groups: JobGroups,
}

impl<'a> Runner<'a> {
    async fn start(
        config: &'a DaemonConfig,
        app: Arc<GithubApp>,
        tokens: Arc<InstallationTokens>,
        db_path: &'a Path,
    ) -> Result<(Self, mpsc::UnboundedReceiver<RunGroupEvent>), String> {
        let actions_root = ActionStore::default_root()
            .ok_or_else(|| "cannot find a cache directory for actions: set HOME".to_owned())?;
        let actions = ActionStore::new(actions_root).map_err(|problem| problem.to_string())?;
        let engine = Engine::connect()
            .await
            .map_err(|problem| problem.to_string())?;
        let orphans = engine
            .remove_orphans()
            .await
            .map_err(|problem| problem.to_string())?;
        if orphans > 0 {
            println!("removed {orphans} container(s) left behind by an earlier lcr");
        }
        let results = start_results(&engine).await;
        let max_jobs = config.max_jobs.unwrap_or_else(default_max_jobs);
        let store =
            Store::open(db_path).map_err(|problem| format!("{}: {problem}", db_path.display()))?;
        let (groups, group_events) = JobGroups::new(store);
        let runner = Self {
            config,
            app,
            tokens,
            db_path,
            engine,
            actions,
            results,
            marks: UsageMarks::default_dir().map(UsageMarks::new),
            max_jobs,
            slots: Semaphore::new(max_jobs),
            groups,
        };
        Ok((runner, group_events))
    }

    /// Corre las ejecuciones que llegan, varias a la vez, y avisa de cada una al acabar. Termina
    /// cuando la tarea que sondea suelta su lado y no queda nada corriendo ni esperando.
    ///
    /// Cada ejecución pide antes sitio en el grupo de su `concurrency` (ADR 0019): las que
    /// esperan no arrancan hasta que la que corre libera el grupo, y cada una tiene su propio
    /// aviso de cancelar (el Ctrl+C global se reparte entre todas).
    async fn serve(
        &self,
        mut requests: mpsc::UnboundedReceiver<RunRequest>,
        mut group_events: mpsc::UnboundedReceiver<RunGroupEvent>,
        done: mpsc::UnboundedSender<usize>,
        mut cancel: watch::Receiver<bool>,
    ) {
        let mut lanes = Lanes {
            running: FuturesUnordered::new(),
            cancels: HashMap::new(),
            launched: 0,
            waiting: HashMap::new(),
            stopping: *cancel.borrow(),
            done,
        };
        let mut open = true;
        loop {
            if !open && lanes.running.is_empty() && lanes.waiting.is_empty() {
                return;
            }
            tokio::select! {
                request = requests.recv(), if open => match request {
                    Some(request) => self.admit(self.prepare(request), &mut lanes).await,
                    None => open = false,
                },
                Some(event) = group_events.recv() => self.group_event(event, &mut lanes).await,
                Some((repo, launch)) = lanes.running.next() => {
                    // Si la tarea que sondea ya ha salido, no hay foto que guardar.
                    let _ = lanes.done.send(repo);
                    if let Some((Some(run), _)) = lanes.cancels.remove(&launch) {
                        self.release(run);
                    }
                },
                Ok(()) = cancel.changed(), if !lanes.stopping => if *cancel.borrow() {
                    lanes.stopping = true;
                    for (_, sender) in lanes.cancels.values() {
                        let _ = sender.send(true);
                    }
                    for (_, waiting) in std::mem::take(&mut lanes.waiting) {
                        self.close_unstarted(waiting, group::STOPPED_REASON, &mut lanes).await;
                    }
                },
            }
        }
    }

    /// Apunta la ejecución en el historial con su semilla y prepara sus checks. Aún no corre.
    fn prepare(&self, request: RunRequest) -> Prepared {
        let RunRequest {
            repo,
            workflow,
            workflow_path,
            mut run,
            head_sha,
            installation,
            from_fork,
        } = request;
        let repository = run.repository.clone();
        let (owner, name) = repository
            .split_once('/')
            .unwrap_or((repository.as_str(), repository.as_str()));
        let history = self.open_history(&run, &workflow_path);
        run.run_id = history
            .as_ref()
            .and_then(|history| u64::try_from(history.run_id().0).ok())
            .unwrap_or_else(seconds_now);
        run.run_number = run.run_id;
        if let Some(history) = &history {
            match RunSeed::new(&run, &head_sha, from_fork).to_text() {
                Ok(seed) => history.save_seed(&seed),
                Err(problem) => eprintln!("warning: {problem}"),
            }
        }
        let prefix = format!("{repository}#{} ", run.run_id);
        let attempt = if run.run_attempt > 1 {
            format!(" (attempt {})", run.run_attempt)
        } else {
            String::new()
        };
        println!(
            "{prefix}{} on {}{attempt}: checks on https://github.com/{repository}/commit/{head_sha}",
            run.workflow, run.git_ref
        );
        let checks = CheckReporter::new(
            CheckSite {
                app: self.app.clone(),
                tokens: self.tokens.clone(),
                installation_id: installation.id,
                owner: owner.to_owned(),
                repo: name.to_owned(),
                head_sha,
            },
            workflow_path,
            run.run_id,
        );
        Prepared {
            repo,
            workflow,
            run,
            installation,
            from_fork,
            history,
            checks,
            prefix,
        }
    }

    /// Pide sitio en el grupo del workflow y hace lo que diga el almacén: arrancar, esperar,
    /// cerrar sin correr, cancelar la que corre o sacar de la espera a las que sustituye.
    async fn admit<'s>(&'s self, prepared: Prepared, lanes: &mut Lanes<'s>) {
        if lanes.stopping {
            self.close_unstarted(prepared, group::STOPPED_REASON, lanes)
                .await;
            return;
        }
        let group = match group::workflow_group(&prepared.workflow, &prepared.run) {
            Ok(Some(group)) => group,
            Ok(None) => return self.launch(prepared, lanes),
            Err(reason) => return self.fail_unplanned(prepared, &reason, lanes).await,
        };
        let Some(run) = prepared.history.as_ref().map(History::run_id) else {
            // Sin historial no hay dónde apuntar el grupo.
            let reason = group::unclaimed_reason(&group, "the run is not in the history");
            return self.fail_unplanned(prepared, &reason, lanes).await;
        };
        let claim = match self
            .groups
            .store()
            .claim_group(GroupHolder::Run(run), &group)
        {
            Ok(claim) => claim,
            Err(problem) => {
                let reason = group::unclaimed_reason(&group, &problem.to_string());
                return self.fail_unplanned(prepared, &reason, lanes).await;
            }
        };
        let reason = group::displaced_reason(&group, prepared.run.run_id);
        for holder in claim.displaced {
            // Las ejecuciones las cierra `group_event`; los jobs, su propia espera.
            self.groups.displace(holder, &reason);
        }
        if let Some(holder) = claim.cancel_running {
            println!(
                "{}cancels {holder}: newer in the concurrency group `{}` with cancel-in-progress",
                prepared.prefix, group.group
            );
            self.groups.cancel(holder);
        }
        for holder in claim.started {
            self.groups.start(holder);
        }
        match claim.admission {
            Admission::Running => self.launch(prepared, lanes),
            Admission::Pending => {
                println!(
                    "{}waiting: another run holds the concurrency group `{}`",
                    prepared.prefix, group.group
                );
                lanes.waiting.insert(run, prepared);
            }
            Admission::Rejected => {
                self.close_unstarted(prepared, &group::rejected_reason(&group), lanes)
                    .await;
            }
        }
    }

    /// Saca del grupo a una ejecución que ha terminado y arranca a la siguiente que esperaba.
    fn release(&self, run: RunId) {
        match self.groups.store().release_group(GroupHolder::Run(run)) {
            Ok(Some(next)) => self.groups.start(next),
            Ok(None) => {}
            Err(problem) => eprintln!(
                "warning: run {run} cannot leave its concurrency group: {problem}; the next \
                 run in it starts when lcr daemon restarts"
            ),
        }
    }

    /// Lo que un grupo pide sobre una ejecución entera: arrancar a la que esperaba y le llega
    /// el turno, cerrar a la que sustituye otra más nueva o cancelar a la que corre. Si no es
    /// de este demonio (un resto de otro proceso), no hay nada que hacer.
    async fn group_event<'s>(&'s self, event: RunGroupEvent, lanes: &mut Lanes<'s>) {
        match event {
            RunGroupEvent::Start(run) => {
                let Some(waiting) = lanes.waiting.remove(&run) else {
                    return;
                };
                println!(
                    "{}its turn in the concurrency group: starting",
                    waiting.prefix
                );
                self.launch(waiting, lanes);
            }
            RunGroupEvent::Displaced { run, reason } => {
                if let Some(waiting) = lanes.waiting.remove(&run) {
                    self.close_unstarted(waiting, &reason, lanes).await;
                }
            }
            RunGroupEvent::Cancel(run) => {
                for (running, sender) in lanes.cancels.values() {
                    if *running == Some(run) {
                        let _ = sender.send(true);
                    }
                }
            }
        }
    }

    /// Pone a correr la ejecución con su propio aviso de cancelar.
    fn launch<'s>(&'s self, prepared: Prepared, lanes: &mut Lanes<'s>) {
        let (sender, cancel) = watch::channel(lanes.stopping);
        let run = prepared.history.as_ref().map(History::run_id);
        lanes.launched += 1;
        let launch = lanes.launched;
        // El emisor vive en `cancels` hasta que la ejecución acaba: si se soltara antes, `drive`
        // dejaría de oír el Ctrl+C.
        lanes.cancels.insert(launch, (run, sender));
        let repo = prepared.repo;
        lanes.running.push(Box::pin(async move {
            self.execute(prepared, cancel).await;
            (repo, launch)
        }));
    }

    /// Cierra como cancelada una ejecución que no llegó a correr, con un check que dice por qué.
    async fn close_unstarted<'s>(
        &'s self,
        prepared: Prepared,
        reason: &str,
        lanes: &mut Lanes<'s>,
    ) {
        println!("{}{reason}", prepared.prefix);
        if let Some(history) = &prepared.history {
            match self
                .groups
                .store()
                .cancel_pending_run(history.run_id(), reason)
            {
                Ok(started) => {
                    for holder in started {
                        self.groups.start(holder);
                    }
                }
                Err(problem) => eprintln!(
                    "{}warning: the history of this run is incomplete: {problem}",
                    prepared.prefix
                ),
            }
        }
        let cancelled = lcr_exec::JobConclusion::Cancelled;
        prepared
            .checks
            .completed(
                UnitId(0),
                &prepared.run.workflow,
                check_conclusion(cancelled),
                &not_run_output(cancelled, reason),
            )
            .await;
        let _ = lanes.done.send(prepared.repo);
    }

    /// Una ejecución que no llega a planificarse antes de pedir su grupo.
    async fn fail_unplanned(&self, prepared: Prepared, reason: &str, lanes: &Lanes<'_>) {
        let repo = prepared.repo;
        let stored = report_unplanned(
            &prepared.checks,
            &prepared.run.workflow,
            prepared.history,
            &prepared.prefix,
            reason,
        )
        .await;
        self.notify_failure(&prepared.prefix, stored, Some(reason))
            .await;
        let _ = lanes.done.send(repo);
    }

    /// Manda el aviso de una ejecución que ha fallado, si hay orden en `[notify]` (ADR 0023).
    /// Espera a la orden (como mucho su `timeout`) en un hilo aparte: así el resultado queda en
    /// el log y con `--once` no se pierde al salir. Un aviso que falla nunca toca la ejecución.
    async fn notify_failure(&self, prefix: &str, run: Option<RunId>, reason: Option<&str>) {
        let Some(config) = self.config.notify.clone() else {
            return;
        };
        let Some(run) = run else {
            eprintln!("{prefix}warning: no failure notice: this run has no history");
            return;
        };
        let db_path = self.db_path.to_owned();
        let reason = reason.map(str::to_owned);
        let sent = tokio::task::spawn_blocking(move || {
            let notice = notify::notice_from_history(&db_path, run, reason.as_deref())?;
            notify::send(&config, &notice)
        })
        .await;
        match sent {
            Ok(Ok(())) => println!("{prefix}failure notice sent"),
            Ok(Err(problem)) => eprintln!("{prefix}warning: failure notice not sent: {problem}"),
            Err(problem) => eprintln!("{prefix}warning: failure notice not sent: {problem}"),
        }
    }

    /// Una ejecución entera: planificador y jobs, con sus checks y su historial.
    async fn execute(&self, prepared: Prepared, mut cancel: watch::Receiver<bool>) {
        let Prepared {
            workflow,
            run,
            installation,
            from_fork,
            history,
            checks,
            prefix,
            ..
        } = prepared;
        let repository = run.repository.clone();
        let name = repository
            .split_once('/')
            .map_or(repository.as_str(), |(_, name)| name);
        let trust = Trust::of(from_fork, &run.git_ref, run.head_ref.as_deref());
        // ADR 0011 y 0026: los volúmenes son del repo entero, así que el código de un fork o de
        // una dependencia sin revisar podría envenenar la caché que luego usa `main` con secretos.
        let dep_cache = if trust.shares_dependency_cache() {
            self.config
                .dep_cache_max
                .and_then(|_| dependency_cache(&repository, self.marks.clone()))
        } else {
            None
        };
        let job_tokens = JobTokens {
            app: self.app.clone(),
            installation,
            repository: name.to_owned(),
            read_only: trust.read_only_token(),
        };
        let secrets = match run_secrets(&self.config.repos, &repository, trust) {
            Ok(secrets) => secrets,
            Err(reason) => {
                let stored =
                    report_unplanned(&checks, &run.workflow, history, &prefix, &reason).await;
                self.notify_failure(&prefix, stored, Some(&reason)).await;
                return;
            }
        };
        let mut scheduler = match Scheduler::new(
            &workflow,
            base_contexts(&run, &DispatchInputs::default()),
            None,
            Limits {
                max_jobs: self.max_jobs,
            },
        ) {
            Ok(scheduler) => scheduler,
            Err(problem) => {
                let reason = problem.to_string();
                let stored =
                    report_unplanned(&checks, &run.workflow, history, &prefix, &reason).await;
                self.notify_failure(&prefix, stored, Some(&reason)).await;
                return;
            }
        };
        let shared = Shared {
            workflow: &workflow,
            image_map: &self.config.images,
            engine: &self.engine,
            actions: &self.actions,
            run: &run,
            workspace: JobWorkspace::Empty {
                name: name.to_owned(),
            },
            results: self.results.as_ref(),
            history: history.as_ref(),
            dep_cache: dep_cache.as_ref(),
            checks: Some(&checks),
            job_tokens: Some(&job_tokens),
            secrets: secrets.as_ref(),
            slots: Some(&self.slots),
            job_groups: Some(&self.groups),
            debug: false,
            log_prefix: prefix.clone(),
            prefixed: true,
        };
        let runner_errors = drive(&mut scheduler, &shared, &mut cancel).await;
        println!(
            "\n{prefix}{} {}",
            scheduler.conclusion().as_str(),
            summary_line(scheduler.units())
        );
        for error in &runner_errors {
            eprintln!("{prefix}error: {error}");
        }
        let stored = history.as_ref().map(History::run_id);
        if let Some(history) = history {
            history.complete();
        }
        if notify::should_notify(scheduler.conclusion()) {
            self.notify_failure(&prefix, stored, None).await;
        }
        if let Some(server) = &self.results {
            prune_actions_cache(server, self.config.actions_cache_max);
        }
        if let Some(max_bytes) = self.config.dep_cache_max {
            prune_dependency_caches(&self.engine, self.marks.as_ref(), max_bytes).await;
        }
    }

    /// La ejecución en el historial. Sin él corre igual, con la hora como id.
    fn open_history(&self, run: &RunInfo, workflow_path: &str) -> Option<History> {
        let new_run = NewRun {
            repository: run.repository.clone(),
            workflow_path: workflow_path.to_owned(),
            workflow_name: run.workflow.clone(),
            event: run.event_name.clone(),
            git_ref: run.git_ref.clone(),
            sha: run.sha.clone(),
            // Si el demonio muere, el siguiente cierra lo que quedó a medias y el evento se
            // vuelve a lanzar (su foto no se guardó): no hay que retomar nada.
            tied_to_process: true,
        };
        let opened = Store::open(self.db_path)
            .and_then(|store| History::create(store, self.db_path.to_owned(), &new_run));
        match opened {
            Ok(history) => Some(history),
            Err(problem) => {
                eprintln!(
                    "warning: no history for this run of {}: {problem}",
                    run.repository
                );
                None
            }
        }
    }

    async fn shutdown(self) {
        if let Some(server) = self.results
            && let Err(problem) = server.shutdown().await
        {
            eprintln!("warning: {problem}");
        }
    }
}

/// Los secretos del repo para una ejecución (ADR 0026). Al código que no es de confianza no se
/// le abre ni el fichero, solo se le dice por qué no los tiene; un fichero que no se puede leer
/// para la ejecución antes de arrancar nada. `None` si el repo no tiene fichero de secretos.
fn run_secrets(
    repos: &[RepoConfig],
    repository: &str,
    trust: Trust,
) -> Result<Option<RunSecrets>, String> {
    let Some(path) = repos
        .iter()
        .find(|repo| repo.full_name().eq_ignore_ascii_case(repository))
        .and_then(|repo| repo.secrets.as_deref())
    else {
        return Ok(None);
    };
    if let Some(reason) = trust.withheld_reason() {
        return Ok(Some(RunSecrets {
            values: Secrets::default(),
            note: Some(format!("repository secrets withheld: {reason}")),
        }));
    }
    let values = Secrets::load(path)
        .map_err(|problem| format!("cannot read the repository secrets: {problem}"))?;
    let names = if values.is_empty() {
        "none".to_owned()
    } else {
        values.names().collect::<Vec<_>>().join(", ")
    };
    Ok(Some(RunSecrets {
        values,
        note: Some(format!("repository secrets: {names}")),
    }))
}

/// Sin plan no hay jobs: un check con el nombre del workflow cuenta por qué y la ejecución queda
/// fallida. Devuelve su id en el historial, si lo tiene, para el aviso.
async fn report_unplanned(
    checks: &CheckReporter,
    workflow: &str,
    history: Option<History>,
    prefix: &str,
    reason: &str,
) -> Option<RunId> {
    println!("{prefix}cannot plan the workflow: {reason}");
    let failure = lcr_exec::JobConclusion::Failure;
    checks
        .completed(
            UnitId(0),
            workflow,
            check_conclusion(failure),
            &not_run_output(failure, reason),
        )
        .await;
    let stored = history.as_ref().map(History::run_id);
    if let Some(history) = history {
        history.complete();
    }
    stored
}

/// Una ejecución apuntada en el historial, con su id y sus checks, que aún no ha arrancado.
struct Prepared {
    /// Índice del repo en la lista de vigilados, para avisar al acabar.
    repo: usize,
    workflow: Box<Workflow>,
    run: RunInfo,
    installation: Installation,
    from_fork: bool,
    history: Option<History>,
    checks: CheckReporter,
    /// `owner/repo#id ` para las líneas del log del demonio.
    prefix: String,
}

/// Las ejecuciones del demonio según por dónde van.
struct Lanes<'s> {
    /// Las que corren; cada una devuelve su repo y su número de lanzamiento.
    running: FuturesUnordered<LocalBoxFuture<'s, (usize, u64)>>,
    /// Por número de lanzamiento, el id en el historial (sin historial no hay) y el aviso de
    /// cancelar de cada una que corre.
    cancels: HashMap<u64, (Option<RunId>, watch::Sender<bool>)>,
    launched: u64,
    /// Las que esperan su turno en un grupo de `concurrency`.
    waiting: HashMap<RunId, Prepared>,
    /// El demonio se está parando: no arranca nada más.
    stopping: bool,
    done: mpsc::UnboundedSender<usize>,
}

fn seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use lcr_github::{PullRequest, PullRequestAction};

    use super::*;

    fn repo(workflows: &[&str]) -> RepoConfig {
        RepoConfig {
            owner: "juanmmm21".into(),
            name: "demo".into(),
            workflows: workflows.iter().map(|name| (*name).to_owned()).collect(),
            secrets: None,
        }
    }

    fn file(name: &str, source: &str) -> WorkflowFile {
        WorkflowFile {
            path: format!(".github/workflows/{name}"),
            source: source.to_owned(),
        }
    }

    fn push(branch: &str, files: Option<&[&str]>) -> PolledEvent {
        PolledEvent {
            event: RepoEvent::Push {
                git_ref: format!("refs/heads/{branch}"),
                before: Some("a".repeat(40)),
                after: "b".repeat(40),
            },
            changed_files: files.map(|list| list.iter().map(|name| (*name).to_owned()).collect()),
        }
    }

    const CI: &str = "name: CI\non:\n  push:\n    branches: [main]\n    paths-ignore: ['docs/**']\n  pull_request:\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo clippy\n";
    const RELEASE: &str = "on:\n  push:\n    tags: ['v*']\njobs:\n  publish:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";

    #[test]
    fn a_push_runs_the_workflows_whose_filters_let_it_through() {
        let files = [file("ci.yml", CI), file("release.yml", RELEASE)];
        let outcomes = decide_workflows(&push("main", Some(&["src/lib.rs"])), &files, &repo(&[]));
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].path, ".github/workflows/ci.yml");
        assert!(matches!(
            &outcomes[0].verdict,
            Verdict::Run { name, jobs: 2, workflow } if name == "CI" && workflow.jobs.contains_key("lint")
        ));
        assert_eq!(
            outcomes[1],
            WorkflowOutcome {
                path: ".github/workflows/release.yml".into(),
                verdict: Verdict::Skip("branch `main` does not pass the branch filters".into()),
            }
        );
    }

    #[test]
    fn paths_and_branches_filters_skip_with_their_reason() {
        let files = [file("ci.yml", CI)];
        let docs_only = decide_workflows(&push("main", Some(&["docs/a.md"])), &files, &repo(&[]));
        assert!(matches!(&docs_only[0].verdict, Verdict::Skip(_)));
        let other_branch = decide_workflows(&push("feat/x", None), &files, &repo(&[]));
        assert!(
            matches!(&other_branch[0].verdict, Verdict::Skip(reason) if reason.contains("feat/x"))
        );
    }

    #[test]
    fn only_the_configured_workflows_are_looked_at() {
        let files = [file("ci.yml", CI), file("release.yml", RELEASE)];
        let outcomes = decide_workflows(&push("main", None), &files, &repo(&["release.yml"]));
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].path, ".github/workflows/release.yml");
    }

    #[test]
    fn a_broken_workflow_is_reported_not_skipped() {
        let files = [
            file("broken.yml", "on: push\njobs: [1, 2]\n"),
            file(
                "cycle.yml",
                "on: push\njobs:\n  a:\n    needs: b\n    runs-on: x\n    steps: [{run: a}]\n  b:\n    needs: a\n    runs-on: x\n    steps: [{run: b}]\n",
            ),
        ];
        let outcomes = decide_workflows(&push("main", None), &files, &repo(&[]));
        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome.verdict, Verdict::Invalid(_)))
        );
    }

    #[test]
    fn secrets_reach_trusted_runs_only_and_the_file_is_not_opened_otherwise() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lcr-run-secrets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("demo.toml");
        std::fs::write(&path, "B = \"2\"\nA = \"1\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut with_file = repo(&[]);
        with_file.secrets = Some(path.clone());
        let repos = [with_file];

        let trusted = run_secrets(&repos, "JuanMMM21/Demo", Trust::Trusted)
            .unwrap()
            .unwrap();
        assert_eq!(trusted.values.len(), 2);
        assert_eq!(trusted.note.as_deref(), Some("repository secrets: A, B"));
        assert!(
            run_secrets(&repos, "juanmmm21/other", Trust::Trusted)
                .unwrap()
                .is_none()
        );

        // Ni se abre: un fichero roto no para la ejecución de un fork.
        std::fs::write(&path, "not toml").unwrap();
        for (trust, reason) in [
            (Trust::Fork, "pull request from a fork"),
            (Trust::Dependabot, "Dependabot branch"),
        ] {
            let withheld = run_secrets(&repos, "juanmmm21/demo", trust)
                .unwrap()
                .unwrap();
            assert!(withheld.values.is_empty());
            assert_eq!(
                withheld.note,
                Some(format!("repository secrets withheld: {reason}"))
            );
        }
        let broken = run_secrets(&repos, "juanmmm21/demo", Trust::Trusted)
            .err()
            .unwrap();
        assert!(
            broken.starts_with("cannot read the repository secrets:"),
            "{broken}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pull_requests_from_forks_are_flagged() {
        let pull = |head_repo: &str| PolledEvent {
            event: RepoEvent::PullRequest {
                action: PullRequestAction::Opened,
                pull: PullRequest {
                    number: 7,
                    head_ref: "feat/x".into(),
                    head_sha: "c".repeat(40),
                    head_repo: Some(head_repo.to_owned()),
                    base_ref: "main".into(),
                    base_sha: "d".repeat(40),
                },
            },
            changed_files: None,
        };
        let own = describe_event(&pull("juanmmm21/demo"), "juanmmm21/demo");
        assert_eq!(own, "pull request #7 opened (feat/x → main, head ccccccc)");
        let fork = describe_event(&pull("someone/demo"), "juanmmm21/demo");
        assert!(fork.ends_with("from a fork: no secrets, no dependency cache"));
        assert_eq!(
            describe_event(&push("main", None), "juanmmm21/demo"),
            "push to refs/heads/main (bbbbbbb)"
        );
    }
}

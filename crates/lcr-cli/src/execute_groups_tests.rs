//! El `concurrency` de job entre dos ejecuciones de verdad, con contenedores (ADR 0020).
//!
//! Necesita Docker (y bajar `alpine` la primera vez):
//! `cargo test -p lcr-cli execute::groups -- --ignored`.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use lcr_exec::{ActionStore, Engine, ImageMap, JobConclusion, RunInfo};
use lcr_queue::{Limits, NewRun, Scheduler, Store, StoredJob};
use lcr_workflow::{DispatchInputs, Workflow, parse_workflow};
use serde_json::json;
use tokio::sync::watch;

use super::{JobWorkspace, Shared, base_contexts, drive};
use crate::history::History;
use crate::job_groups::JobGroups;

fn deploy(cancel_in_progress: bool) -> Workflow {
    let yaml = format!(
        "name: deploy\non: push\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    concurrency:\n      \
         group: deploy-prod\n      cancel-in-progress: {cancel_in_progress}\n    steps:\n      - run: sleep 4\n"
    );
    parse_workflow(&yaml).expect("valid workflow")
}

fn run_info(run_id: u64) -> RunInfo {
    RunInfo {
        repository: "juanmmm21/demo".into(),
        sha: "a".repeat(40),
        git_ref: "refs/heads/main".into(),
        event_name: "push".into(),
        event: json!({}),
        actor: "juanmmm21".into(),
        workflow: "deploy".into(),
        run_id,
        run_number: run_id,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".into(),
    }
}

struct Tools {
    engine: Engine,
    actions: ActionStore,
    images: ImageMap,
}

/// Una ejecución entera del workflow, como la lanza el demonio, tras esperar `delay`.
async fn run_after(
    delay: Duration,
    workflow: &Workflow,
    db: &Path,
    tools: &Tools,
    groups: &JobGroups,
) -> i64 {
    tokio::time::sleep(delay).await;
    let new_run = NewRun {
        repository: "juanmmm21/demo".into(),
        workflow_path: ".github/workflows/deploy.yml".into(),
        workflow_name: "deploy".into(),
        event: "push".into(),
        git_ref: "refs/heads/main".into(),
        sha: "a".repeat(40),
        tied_to_process: true,
    };
    let history =
        History::create(Store::open(db).expect("db"), db.to_owned(), &new_run).expect("history");
    let run_id = history.run_id();
    let run = run_info(u64::try_from(run_id.0).expect("positive id"));
    let mut scheduler = Scheduler::new(
        workflow,
        base_contexts(&run, &DispatchInputs::default()),
        None,
        Limits { max_jobs: 2 },
    )
    .expect("scheduler");
    let shared = Shared {
        workflow,
        image_map: &tools.images,
        engine: &tools.engine,
        actions: &tools.actions,
        run: &run,
        // Un nombre por prueba: las dos corren a la vez en el mismo proceso con los mismos ids
        // de ejecución, y con el mismo nombre una borraba la carpeta de trabajo de la otra.
        workspace: JobWorkspace::Empty {
            name: db.parent().and_then(Path::file_name).map_or_else(
                || "demo".to_owned(),
                |dir| dir.to_string_lossy().into_owned(),
            ),
        },
        results: None,
        history: Some(&history),
        dep_cache: None,
        checks: None,
        job_tokens: None,
        secrets: None,
        slots: None,
        job_groups: Some(groups),
        debug: false,
        log_prefix: format!("run {} ", run_id.0),
        prefixed: false,
    };
    let (_cancel_tx, mut cancel) = watch::channel(false);
    let errors = drive(&mut scheduler, &shared, &mut cancel).await;
    assert!(errors.is_empty(), "{errors:?}");
    history.complete();
    run_id.0
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lcr-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Las dos ejecuciones a la vez (la segunda, un segundo después) y su job `deploy` de cada una.
async fn two_runs(name: &str, second: &Workflow) -> (StoredJob, StoredJob) {
    let dir = temp_dir(name);
    let db = dir.join("lcr.db");
    let tools = Tools {
        engine: Engine::connect().await.expect("docker"),
        actions: ActionStore::new(dir.join("actions")).expect("actions"),
        images: {
            let mut images = ImageMap::github_hosted();
            images.set("ubuntu-latest", "alpine:3.20").expect("image");
            images
        },
    };
    let (groups, _events) = JobGroups::new(Store::open(&db).expect("db"));
    let first = deploy(false);
    let (a, b) = tokio::join!(
        run_after(Duration::ZERO, &first, &db, &tools, &groups),
        run_after(Duration::from_secs(1), second, &db, &tools, &groups),
    );
    let store = Store::open(&db).expect("db");
    let job = |run: i64| {
        store
            .jobs(lcr_queue::RunId(run))
            .expect("jobs")
            .into_iter()
            .next()
            .expect("one job")
    };
    let jobs = (job(a), job(b));
    assert!(
        store
            .group_slots("juanmmm21/demo", "deploy-prod")
            .expect("slots")
            .is_empty(),
        "both jobs leave the group"
    );
    let _ = std::fs::remove_dir_all(&dir);
    jobs
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
#[ignore = "needs Docker"]
fn groups_a_job_of_another_run_waits_for_the_group() {
    let (first, second) = runtime().block_on(two_runs("job-groups-wait", &deploy(false)));
    assert_eq!(first.conclusion, Some(JobConclusion::Success));
    assert_eq!(second.conclusion, Some(JobConclusion::Success));
    let (Some(freed), Some(started)) = (first.completed_at, second.started_at) else {
        panic!("both jobs ran: {first:?} {second:?}");
    };
    assert!(
        started >= freed,
        "the second started at {started}, before {freed}"
    );
}

#[test]
#[ignore = "needs Docker"]
fn groups_cancel_in_progress_cancels_the_job_of_the_older_run() {
    let (first, second) = runtime().block_on(two_runs("job-groups-cancel", &deploy(true)));
    assert_eq!(first.conclusion, Some(JobConclusion::Cancelled));
    assert_eq!(second.conclusion, Some(JobConclusion::Success));
    let (Some(freed), Some(started)) = (first.completed_at, second.started_at) else {
        panic!("both jobs started: {first:?} {second:?}");
    };
    assert!(
        started >= freed,
        "the second started at {started}, before {freed}"
    );
    // Cancelado a los ~1 s de sus 4 s de `sleep`.
    let ran = freed - first.started_at.unwrap_or(freed);
    assert!(ran < 3_500, "the first ran {ran} ms: it was not cancelled");
}

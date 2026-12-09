use std::path::PathBuf;
use std::time::Duration;

use indexmap::IndexMap;
use lcr_exec::{
    Annotation, AnnotationLevel, JobConclusion, JobEvent, JobResult, LogEntry, StepConclusion,
    StepPhase, StepResult,
};
use lcr_queue::{NewJob, NewRun, RunId, Store};

use super::*;

fn step(
    index: usize,
    name: &str,
    outcome: StepConclusion,
    conclusion: StepConclusion,
) -> StepResult {
    StepResult {
        index,
        phase: StepPhase::Main,
        name: name.to_owned(),
        outcome,
        conclusion,
        exit_code: Some(0),
        log: Vec::new(),
        summary: None,
        unsupported: None,
    }
}

fn job(key: &str, name: &str) -> NewJob {
    NewJob {
        job_key: key.to_owned(),
        name: name.to_owned(),
        runs_on: "ubuntu-latest".to_owned(),
    }
}

fn result(conclusion: JobConclusion, steps: Vec<StepResult>, continue_on_error: bool) -> JobResult {
    JobResult {
        conclusion,
        steps,
        outputs: IndexMap::new(),
        continue_on_error,
        messages: Vec::new(),
    }
}

/// Un pull request con cuatro jobs: uno bien, uno con un fallo permitido, uno que falla en
/// `Tests` con siete errores (uno muy largo) y uno que no pudo arrancar.
fn failed_run(store: &Store) -> Result<RunId, String> {
    let error = |error: lcr_queue::QueueError| error.to_string();
    let run = store
        .create_run(&NewRun {
            repository: "juanmmm21/infraping".to_owned(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
            workflow_name: "CI".to_owned(),
            event: "pull_request".to_owned(),
            git_ref: "refs/pull/7/merge".to_owned(),
            sha: "1111111111111111111111111111111111111111".to_owned(),
            tied_to_process: true,
        })
        .map_err(error)?;

    let lint = store.add_job(run, &job("lint", "lint")).map_err(error)?;
    store
        .start_job(lint)
        .map_err(error)?
        .finish(&result(JobConclusion::Success, Vec::new(), false))
        .map_err(error)?;

    let flaky = store.add_job(run, &job("flaky", "flaky")).map_err(error)?;
    store
        .start_job(flaky)
        .map_err(error)?
        .finish(&result(JobConclusion::Failure, Vec::new(), true))
        .map_err(error)?;

    let test = store
        .add_job(run, &job("test", "test (3.12)"))
        .map_err(error)?;
    let mut recorder = store.start_job(test).map_err(error)?;
    let checkout = step(
        0,
        "Checkout",
        StepConclusion::Success,
        StepConclusion::Success,
    );
    let tests = step(1, "Tests", StepConclusion::Failure, StepConclusion::Failure);
    let errors: Vec<LogEntry> = (0..7)
        .map(|index| {
            let message = if index == 0 {
                "x".repeat(400)
            } else {
                format!("assertion {index} failed")
            };
            LogEntry::Annotation(Annotation::runner(AnnotationLevel::Error, message))
        })
        .collect();
    recorder
        .record(&JobEvent::StepStarted {
            index: 0,
            name: "Checkout",
        })
        .map_err(error)?;
    recorder
        .record(&JobEvent::StepFinished(&checkout))
        .map_err(error)?;
    recorder
        .record(&JobEvent::StepStarted {
            index: 1,
            name: "Tests",
        })
        .map_err(error)?;
    for entry in &errors {
        recorder
            .record(&JobEvent::StepLog { index: 1, entry })
            .map_err(error)?;
    }
    recorder
        .record(&JobEvent::StepFinished(&tests))
        .map_err(error)?;
    recorder
        .finish(&result(
            JobConclusion::Failure,
            vec![checkout, tests],
            false,
        ))
        .map_err(error)?;

    let docs = store.add_job(run, &job("docs", "docs")).map_err(error)?;
    let _recorder = store.start_job(docs).map_err(error)?;
    store
        .fail_job(docs, "cannot pull image: no space left on device")
        .map_err(error)?;
    store.complete_run(run).map_err(error)?;
    Ok(run)
}

fn notice_of(store: &Store, run: RunId, reason: Option<&str>) -> Result<FailureNotice, String> {
    let detail = load_detail(store, run, Path::new("lcr.db"))?;
    Ok(build_notice(&detail, Some("2222222"), reason))
}

#[test]
fn only_real_failures_are_notified() {
    assert!(should_notify(JobConclusion::Failure));
    assert!(should_notify(JobConclusion::TimedOut));
    assert!(!should_notify(JobConclusion::Cancelled));
    assert!(!should_notify(JobConclusion::Skipped));
    assert!(!should_notify(JobConclusion::Success));
}

#[test]
fn the_notice_names_the_jobs_that_broke_the_run() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let run = failed_run(&store)?;
    let notice = notice_of(&store, run, None)?;

    assert_eq!(notice.version, NOTICE_VERSION);
    assert_eq!(notice.event, "run_failed");
    assert_eq!(notice.conclusion, "failure");
    assert_eq!(notice.branch, "#7");
    assert_eq!(notice.attempt, None, "lcr run leaves no seed");
    assert_eq!(
        notice.checks_url,
        "https://github.com/juanmmm21/infraping/commit/2222222/checks"
    );
    assert_eq!(notice.status_command, format!("lcr status {run}"));
    assert_eq!(notice.reason, None);

    // Ni el que pasó ni el fallo permitido.
    let names: Vec<&str> = notice.jobs.iter().map(|job| job.name.as_str()).collect();
    assert_eq!(names, ["test (3.12)", "docs"]);

    let test = &notice.jobs[0];
    assert_eq!(test.step.as_deref(), Some("Tests"));
    assert_eq!(test.errors.len(), MAX_ERRORS_PER_JOB);
    assert_eq!(test.errors[0].chars().count(), MAX_ERROR_CHARS);
    assert!(test.errors[0].ends_with('…'));
    assert_eq!(test.errors[1], "error: assertion 1 failed");

    let docs = &notice.jobs[1];
    assert_eq!(docs.step, None);
    assert_eq!(
        docs.errors,
        ["error: cannot pull image: no space left on device"]
    );

    let json: serde_json::Value =
        serde_json::to_value(&notice).map_err(|error| error.to_string())?;
    assert_eq!(json["jobs"][1]["conclusion"], "failure");
    assert_eq!(json["from_fork"], false);
    Ok(())
}

#[test]
fn a_run_that_could_not_be_planned_says_why() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let error = |error: lcr_queue::QueueError| error.to_string();
    let run = store
        .create_run(&NewRun {
            repository: "juanmmm21/infraping".to_owned(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
            workflow_name: "CI".to_owned(),
            event: "push".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            sha: "1111111111111111111111111111111111111111".to_owned(),
            tied_to_process: true,
        })
        .map_err(error)?;
    store.complete_run(run).map_err(error)?;
    let notice = notice_of(&store, run, Some("jobs.test.strategy: matrix is empty"))?;
    assert_eq!(notice.conclusion, "failure");
    assert_eq!(notice.branch, "main");
    assert!(notice.jobs.is_empty());
    assert_eq!(
        notice.reason.as_deref(),
        Some("jobs.test.strategy: matrix is empty")
    );
    Ok(())
}

/// Carpeta temporal propia de cada prueba, borrada al soltarla.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("lcr-notify-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn shell(script: &str, timeout: u64) -> NotifyConfig {
    NotifyConfig {
        command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()],
        timeout: Duration::from_secs(timeout),
    }
}

#[test]
fn the_command_gets_the_notice_on_its_standard_input() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let notice = notice_of(&store, failed_run(&store)?, None)?;
    let dir = TempDir::new("stdin")?;
    let out = dir.0.join("notice.json");
    let script = format!(
        "cat > '{}' && [ \"$LCR_NOTICE_EVENT\" = run_failed ]",
        out.display()
    );
    send(&shell(&script, 10), &notice)?;
    let written = std::fs::read_to_string(&out).map_err(|error| error.to_string())?;
    let read: serde_json::Value =
        serde_json::from_str(&written).map_err(|error| error.to_string())?;
    assert_eq!(read["repository"], "juanmmm21/infraping");
    assert_eq!(read["jobs"][0]["step"], "Tests");
    Ok(())
}

#[test]
fn a_failing_hanging_or_missing_command_is_an_error() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let notice = notice_of(&store, failed_run(&store)?, None)?;

    let failed = send(&shell("echo 'telegram is down' >&2; exit 3", 10), &notice);
    assert!(
        matches!(&failed, Err(message) if message.contains("telegram is down")),
        "{failed:?}"
    );

    // No lee la entrada: cerrarla antes no es un error.
    send(&shell("exit 0", 10), &notice)?;

    let started = std::time::Instant::now();
    let hung = send(&shell("sleep 30", 1), &notice);
    assert!(
        matches!(&hung, Err(message) if message.contains("did not finish in 1 s")),
        "{hung:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    let missing = NotifyConfig {
        command: vec!["/nonexistent/lcr-alert".to_owned()],
        timeout: Duration::from_secs(1),
    };
    assert!(matches!(
        send(&missing, &notice),
        Err(message) if message.starts_with("cannot start `/nonexistent/lcr-alert`")
    ));
    Ok(())
}

use indexmap::IndexMap;
use lcr_exec::{
    Annotation, AnnotationLevel, JobConclusion, JobEvent, JobResult, LogEntry, OutputLine,
    OutputStream, StepConclusion, StepPhase, StepResult,
};
use lcr_queue::{NewJob, NewRun, RunId, RunQuery, RunTally, Status, Store, StoredRun};

use super::*;

const PLAIN: Style = Style { color: false };
const MINUTE: i64 = 60_000;
/// 2026-12-09 18:50:00 UTC.
const NOON: i64 = 1_796_842_200_000;

fn stored_run(id: i64, status: Status, conclusion: Option<JobConclusion>) -> StoredRun {
    StoredRun {
        id: RunId(id),
        repository: "juanmmm21/infraping".to_owned(),
        workflow_path: ".github/workflows/ci.yml".to_owned(),
        workflow_name: "CI".to_owned(),
        event: "push".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        status,
        conclusion,
        owner_pid: None,
        created_at: NOON - 5 * MINUTE,
        started_at: (status != Status::Queued).then_some(NOON - 5 * MINUTE + 1_500),
        completed_at: (status == Status::Completed).then_some(NOON - 5 * MINUTE + 73_500),
    }
}

fn stdout(text: &str) -> LogEntry {
    LogEntry::Output(OutputLine {
        stream: OutputStream::Stdout,
        text: text.to_owned(),
    })
}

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

/// Una ejecución con tres jobs como los deja el runner: uno bien, uno que falla en `Tests` con
/// una anotación de error, y otro que no pudo ni empezar porque Docker falló.
fn recorded_run(store: &Store) -> Result<RunId, String> {
    let error = |error: lcr_queue::QueueError| error.to_string();
    let run = store
        .create_run(&NewRun {
            repository: "juanmmm21/infraping".to_owned(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
            workflow_name: "CI".to_owned(),
            event: "pull_request".to_owned(),
            git_ref: "refs/pull/7/merge".to_owned(),
            sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            tied_to_process: true,
        })
        .map_err(error)?;

    let lint = store.add_job(run, &job("lint", "lint")).map_err(error)?;
    let mut recorder = store.start_job(lint).map_err(error)?;
    let format = step(
        0,
        "Format",
        StepConclusion::Success,
        StepConclusion::Success,
    );
    let flaky = step(1, "Flaky", StepConclusion::Failure, StepConclusion::Success);
    for event in [
        JobEvent::StepStarted {
            index: 0,
            name: "Format",
        },
        JobEvent::StepFinished(&format),
        JobEvent::StepStarted {
            index: 1,
            name: "Flaky",
        },
        JobEvent::StepFinished(&flaky),
    ] {
        recorder.record(&event).map_err(error)?;
    }
    recorder
        .finish(&JobResult {
            conclusion: JobConclusion::Success,
            steps: vec![format, flaky],
            outputs: IndexMap::new(),
            continue_on_error: false,
            messages: Vec::new(),
        })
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
    let mut tests = step(1, "Tests", StepConclusion::Failure, StepConclusion::Failure);
    tests.exit_code = Some(1);
    let mut deploy = step(
        2,
        "Deploy",
        StepConclusion::Skipped,
        StepConclusion::Skipped,
    );
    deploy.exit_code = None;
    let failed = LogEntry::Annotation(Annotation {
        level: AnnotationLevel::Error,
        message: "assertion failed".to_owned(),
        title: None,
        file: Some("src/lib.rs".to_owned()),
        line: Some(42),
        end_line: None,
        column: None,
        end_column: None,
    });
    let warning = LogEntry::Annotation(Annotation::runner(AnnotationLevel::Warning, "slow"));
    let cloning = stdout("cloning");
    let running = stdout("running 3 tests");
    let events = [
        JobEvent::StepStarted {
            index: 0,
            name: "Checkout",
        },
        JobEvent::StepLog {
            index: 0,
            entry: &cloning,
        },
        JobEvent::StepFinished(&checkout),
        JobEvent::StepStarted {
            index: 1,
            name: "Tests",
        },
        JobEvent::StepLog {
            index: 1,
            entry: &running,
        },
        JobEvent::StepLog {
            index: 1,
            entry: &warning,
        },
        JobEvent::StepLog {
            index: 1,
            entry: &failed,
        },
        JobEvent::StepFinished(&tests),
        JobEvent::StepFinished(&deploy),
    ];
    for event in &events {
        recorder.record(event).map_err(error)?;
    }
    recorder
        .finish(&JobResult {
            conclusion: JobConclusion::Failure,
            steps: vec![checkout, tests, deploy],
            outputs: IndexMap::new(),
            continue_on_error: false,
            messages: Vec::new(),
        })
        .map_err(error)?;

    let docs = store.add_job(run, &job("docs", "docs")).map_err(error)?;
    let _recorder = store.start_job(docs).map_err(error)?;
    store
        .fail_job(docs, "cannot pull image: no space left on device")
        .map_err(error)?;
    store.complete_run(run).map_err(error)?;
    Ok(run)
}

#[test]
fn durations_and_ages_read_naturally() {
    assert_eq!(duration(-5), "0ms");
    assert_eq!(duration(850), "850ms");
    assert_eq!(duration(4_250), "4.2s");
    assert_eq!(duration(28_900), "28s");
    assert_eq!(duration(72_000), "1m 12s");
    assert_eq!(duration(2 * 3_600_000 + 5 * MINUTE), "2h 05m");

    assert_eq!(ago(NOON - 3_000, NOON), "just now");
    assert_eq!(ago(NOON - 45_000, NOON), "45s ago");
    assert_eq!(ago(NOON - 12 * MINUTE, NOON), "12 min ago");
    assert_eq!(ago(NOON - 180 * MINUTE, NOON), "3 h ago");
    assert_eq!(ago(NOON - 30 * 60 * MINUTE, NOON), "yesterday");
    assert_eq!(ago(NOON - 3 * 24 * 60 * MINUTE, NOON), "3 days ago");
    assert_eq!(ago(NOON - 10 * 24 * 60 * MINUTE, NOON), "2026-11-29");
}

#[test]
fn refs_are_shortened() {
    assert_eq!(short_ref("refs/heads/main"), "main");
    assert_eq!(short_ref("refs/heads/feat/x"), "feat/x");
    assert_eq!(short_ref("refs/tags/v1.0"), "v1.0");
    assert_eq!(short_ref("refs/pull/7/merge"), "#7");
    assert_eq!(short_ref("refs/pull/7/head"), "#7");
    assert_eq!(short_ref("weird"), "weird");
}

#[test]
fn the_list_aligns_runs_and_names_the_jobs_that_failed() {
    let rows = vec![
        RunRow {
            run: stored_run(4, Status::InProgress, None),
            failed_jobs: Vec::new(),
        },
        RunRow {
            run: StoredRun {
                repository: "juanmmm21/local-ci-runner".to_owned(),
                ..stored_run(3, Status::Completed, Some(JobConclusion::Failure))
            },
            failed_jobs: vec!["test (3.12)".to_owned(), "docs".to_owned()],
        },
        RunRow {
            run: stored_run(2, Status::Queued, None),
            failed_jobs: Vec::new(),
        },
    ];
    let tally = RunTally {
        queued: 1,
        in_progress: 1,
        completed: vec![(JobConclusion::Success, 5), (JobConclusion::Failure, 1)],
    };
    let query = RunQuery {
        repository: None,
        failed_only: false,
        limit: 20,
    };
    let text = render_list(&rows, &tally, &query, NOON, PLAIN);
    let expected = "\
1 running, 1 queued · last 24 h: 5 success · 1 failure
run  result     repository                 workflow  event  ref   commit   took     started
#4   ● running  juanmmm21/infraping        CI        push   main  0123456  4m 58s…  5 min ago
#3   ✗ failure  juanmmm21/local-ci-runner  CI        push   main  0123456  1m 12s   5 min ago  ✗ test (3.12), docs
#2   · queued   juanmmm21/infraping        CI        push   main  0123456  -        5 min ago
";
    assert_eq!(text, expected);
}

#[test]
fn an_empty_list_says_what_was_looked_for() {
    let query = RunQuery {
        repository: Some("rvscope".to_owned()),
        failed_only: true,
        limit: 20,
    };
    let text = render_list(&[], &RunTally::default(), &query, NOON, PLAIN);
    assert_eq!(
        text,
        "nothing running · no runs in the last 24 h\nno failed runs of rvscope\n"
    );
}

#[test]
fn colours_do_not_break_the_alignment() {
    let rows = vec![RunRow {
        run: stored_run(1, Status::Completed, Some(JobConclusion::Success)),
        failed_jobs: Vec::new(),
    }];
    let query = RunQuery {
        repository: None,
        failed_only: false,
        limit: 20,
    };
    let coloured = render_list(
        &rows,
        &RunTally::default(),
        &query,
        NOON,
        Style { color: true },
    );
    assert!(coloured.contains("\x1b[32m✓ success\x1b[0m"));
    let stripped = coloured
        .replace("\x1b[32m", "")
        .replace("\x1b[2m", "")
        .replace("\x1b[0m", "");
    assert_eq!(
        stripped,
        render_list(&rows, &RunTally::default(), &query, NOON, PLAIN)
    );
}

#[test]
fn a_run_shows_its_jobs_steps_and_errors() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let run = recorded_run(&store)?;
    let detail = load_detail(&store, run, Path::new("lcr.db"))?;
    assert_eq!(detail.origin, Origin::Manual);
    let jobs = select_jobs(&detail.jobs, None)?;
    let text = render_run(&detail, &jobs, NOON, PLAIN);

    assert!(text.starts_with("run #1  ✗ failure\n"), "{text}");
    assert!(text.contains("  event       pull_request on refs/pull/7/merge\n"));
    assert!(text.contains("  started by  lcr run\n"));
    // Fallo permitido por `continue-on-error`: el paso se marca, el job sigue bien.
    assert!(text.contains("  ✓ lint  [ubuntu-latest]"));
    assert!(text.contains("      ✗ Flaky"));
    assert!(text.contains("  ✗ test (3.12) (failure)  [ubuntu-latest]"));
    assert!(text.contains("      ✗ Tests"));
    assert!(text.contains("          error: assertion failed (src/lib.rs:42)\n"));
    assert!(!text.contains("slow"), "warnings stay in the log: {text}");
    assert!(
        text.contains("      – Deploy\n"),
        "skipped steps have no time: {text}"
    );
    assert!(text.contains("  ✗ docs (failure)  [ubuntu-latest]"));
    assert!(text.contains("      error: cannot pull image: no space left on device\n"));
    Ok(())
}

#[test]
fn a_daemon_run_says_its_attempt_and_fork() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let run = recorded_run(&store)?;
    let seed = RunSeed {
        check_sha: "abc".to_owned(),
        event: serde_json::json!({}),
        actor: "someone".to_owned(),
        head_ref: None,
        base_ref: None,
        run_attempt: 2,
        from_fork: true,
    };
    store
        .save_run_seed(run, &seed.to_text()?)
        .map_err(|error| error.to_string())?;
    let detail = load_detail(&store, run, Path::new("lcr.db"))?;
    assert_eq!(
        detail.origin,
        Origin::Daemon {
            attempt: 2,
            from_fork: true
        }
    );
    let jobs = select_jobs(&detail.jobs, None)?;
    assert!(
        render_run(&detail, &jobs, NOON, PLAIN).contains(
            "  started by  lcr daemon, attempt 2, pull request from a fork (read-only token, no secrets)\n"
        )
    );

    assert!(matches!(
        load_detail(&store, RunId(99), Path::new("lcr.db")),
        Err(message) if message == "run 99 is not in the history (lcr.db)"
    ));
    Ok(())
}

#[test]
fn jobs_are_picked_by_name_or_key_and_logs_prefer_failures() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let run = recorded_run(&store)?;
    let detail = load_detail(&store, run, Path::new("lcr.db"))?;
    let names = |jobs: &[&JobDetail]| -> Vec<String> {
        jobs.iter().map(|job| job.job.name.clone()).collect()
    };

    assert_eq!(
        names(&select_jobs(&detail.jobs, Some("test (3.12)"))?),
        ["test (3.12)"]
    );
    assert_eq!(
        names(&select_jobs(&detail.jobs, Some("test"))?),
        ["test (3.12)"]
    );
    assert_eq!(
        select_jobs(&detail.jobs, Some("build")).err().as_deref(),
        Some("this run has no job \"build\"; its jobs are: lint, test (3.12), docs")
    );

    let all = select_jobs(&detail.jobs, None)?;
    assert_eq!(names(&pick_logs(&all)), ["test (3.12)", "docs"]);
    let lint = select_jobs(&detail.jobs, Some("lint"))?;
    assert_eq!(names(&pick_logs(&lint)), ["lint"]);
    Ok(())
}

#[test]
fn the_log_has_a_header_per_step() -> Result<(), String> {
    let store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let run = recorded_run(&store)?;
    let detail = load_detail(&store, run, Path::new("lcr.db"))?;
    let test = select_jobs(&detail.jobs, Some("test"))?;
    let job = test.first().ok_or("no test job")?;
    let lines = store
        .job_log(job.job.id)
        .map_err(|error| error.to_string())?;
    let expected = "\
✗ test (3.12) (failure)
── Checkout
  cloning
── Tests
  running 3 tests
  warning: slow
  error: assertion failed (src/lib.rs:42)

";
    assert_eq!(render_log(job, &lines, PLAIN), expected);
    Ok(())
}

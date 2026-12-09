use std::path::PathBuf;

use indexmap::IndexMap;
use lcr_exec::{
    Annotation, AnnotationLevel, JobConclusion, JobEvent, JobResult, LogEntry, OutputLine,
    OutputStream, StepConclusion, StepPhase, StepResult,
};

use crate::{NewJob, NewRun, QueueError, RunQuery, SCHEMA_VERSION, Status, Store};

/// PID que no puede existir (Linux no pasa de 2^22).
const DEAD_PID: u32 = 0x7fff_fff0;

fn new_run(tied: bool) -> NewRun {
    NewRun {
        repository: "juanmmm21/infraping".to_owned(),
        workflow_path: ".github/workflows/ci.yml".to_owned(),
        workflow_name: "CI".to_owned(),
        event: "push".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        tied_to_process: tied,
    }
}

fn new_job(key: &str) -> NewJob {
    NewJob {
        job_key: key.to_owned(),
        name: key.to_owned(),
        runs_on: "ubuntu-latest".to_owned(),
    }
}

fn stdout(text: &str) -> LogEntry {
    LogEntry::Output(OutputLine {
        stream: OutputStream::Stdout,
        text: text.to_owned(),
    })
}

fn step_result(index: usize, name: &str, conclusion: StepConclusion) -> StepResult {
    StepResult {
        index,
        phase: StepPhase::Main,
        name: name.to_owned(),
        outcome: conclusion,
        conclusion,
        exit_code: Some(0),
        log: Vec::new(),
        summary: None,
        unsupported: None,
    }
}

fn job_result(conclusion: JobConclusion) -> JobResult {
    JobResult {
        conclusion,
        steps: Vec::new(),
        outputs: IndexMap::new(),
        continue_on_error: false,
        messages: Vec::new(),
    }
}

/// Carpeta temporal propia de cada prueba, borrada al soltarla.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lcr-queue-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_job_is_recorded_live_and_read_back() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let run = store.create_run(&new_run(true))?;
    let build = store.add_job(run, &new_job("build"))?;
    let lint = store.add_job(run, &new_job("lint"))?;
    assert_eq!(store.run(run)?.map(|run| run.status), Some(Status::Queued));

    let mut recorder = store.start_job(build)?;
    assert_eq!(
        store.run(run)?.map(|run| run.status),
        Some(Status::InProgress)
    );
    let annotation = LogEntry::Annotation(Annotation {
        level: AnnotationLevel::Warning,
        message: "deprecated".to_owned(),
        title: Some("lint".to_owned()),
        file: Some("src/main.rs".to_owned()),
        line: Some(3),
        end_line: Some(4),
        column: Some(1),
        end_column: None,
    });
    let masked = stdout("token=***");
    let skipped_reason = LogEntry::Runner("not run".to_owned());
    let job_note = LogEntry::Runner("job output skipped".to_owned());
    let mut first = step_result(0, "Run tests", StepConclusion::Success);
    first.summary = Some("## ok".to_owned());
    let mut second = step_result(1, "Deploy", StepConclusion::Skipped);
    second.exit_code = None;
    let mut post = step_result(0, "Post Run tests", StepConclusion::Success);
    post.phase = StepPhase::Post;

    let events = [
        JobEvent::StepStarted {
            index: 0,
            name: "Run tests",
        },
        JobEvent::StepLog {
            index: 0,
            entry: &masked,
        },
        JobEvent::StepLog {
            index: 0,
            entry: &LogEntry::GroupStart("details".to_owned()),
        },
        JobEvent::StepLog {
            index: 0,
            entry: &LogEntry::GroupEnd,
        },
        JobEvent::StepLog {
            index: 0,
            entry: &annotation,
        },
        JobEvent::StepFinished(&first),
        // Un paso saltado que escribe su motivo sin haberse anunciado.
        JobEvent::StepLog {
            index: 1,
            entry: &skipped_reason,
        },
        JobEvent::StepFinished(&second),
        JobEvent::StepFinished(&post),
        JobEvent::JobLog(&job_note),
    ];
    for event in &events {
        recorder.record(event)?;
    }
    recorder.finish(&job_result(JobConclusion::Success))?;

    let steps = store.steps(build)?;
    let names: Vec<_> = steps.iter().map(|step| step.name.as_str()).collect();
    assert_eq!(names, ["Run tests", "Deploy", "Post Run tests"]);
    assert_eq!(steps[0].summary.as_deref(), Some("## ok"));
    assert_eq!(steps[0].exit_code, Some(0));
    assert_eq!(steps[1].conclusion, Some(StepConclusion::Skipped));
    assert_eq!(steps[1].step_index, 1);
    assert_eq!(steps[2].phase, Some(StepPhase::Post));
    assert!(steps.iter().all(|step| step.status == Status::Completed));

    let log = store.job_log(build)?;
    let entries: Vec<_> = log.iter().map(|line| line.entry.clone()).collect();
    assert_eq!(
        entries,
        [
            masked,
            LogEntry::GroupStart("details".to_owned()),
            LogEntry::GroupEnd,
            annotation,
            skipped_reason,
            job_note
        ]
    );
    assert_eq!(log[0].step, Some(steps[0].id));
    assert_eq!(log[4].step, Some(steps[1].id));
    assert_eq!(log[5].step, None);
    assert_eq!(
        log.iter().map(|line| line.seq).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5]
    );

    let job = store.job(build)?.ok_or(QueueError::UnknownJob(build))?;
    assert_eq!(job.conclusion, Some(JobConclusion::Success));
    assert_eq!(job.owner_pid, Some(std::process::id()));
    assert!(job.started_at.is_some() && job.completed_at.is_some());

    assert!(matches!(
        store.complete_run(run),
        Err(QueueError::RunPending { pending: 1, .. })
    ));
    store.complete_unstarted_job(
        lint,
        JobConclusion::Skipped,
        Some(&LogEntry::Runner("if: false".to_owned())),
    )?;
    assert_eq!(store.job_log(lint)?.len(), 1);
    assert_eq!(store.complete_run(run)?, JobConclusion::Success);
    let stored = store.run(run)?.ok_or(QueueError::UnknownRun(run))?;
    assert_eq!(stored.status, Status::Completed);
    assert_eq!(stored.conclusion, Some(JobConclusion::Success));
    assert_eq!(store.recent_runs(10)?.len(), 1);
    Ok(())
}

#[test]
fn invalid_transitions_are_errors() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let run = store.create_run(&new_run(false))?;
    let job = store.add_job(run, &new_job("build"))?;
    assert!(matches!(
        store.finish_job(job, &job_result(JobConclusion::Success)),
        Err(QueueError::InvalidTransition {
            status: Status::Queued,
            ..
        })
    ));
    let recorder = store.start_job(job)?;
    assert!(matches!(
        store.start_job(job),
        Err(QueueError::InvalidTransition {
            status: Status::InProgress,
            ..
        })
    ));
    assert!(matches!(
        store.complete_unstarted_job(job, JobConclusion::Skipped, None),
        Err(QueueError::InvalidTransition { .. })
    ));
    recorder.finish(&job_result(JobConclusion::Failure))?;
    assert_eq!(store.complete_run(run)?, JobConclusion::Failure);
    assert!(matches!(
        store.add_job(run, &new_job("late")),
        Err(QueueError::RunCompleted { .. })
    ));
    assert!(matches!(
        store.complete_run(run),
        Err(QueueError::RunCompleted { .. })
    ));
    assert!(matches!(
        store.start_job(crate::JobId(999)),
        Err(QueueError::UnknownJob(_))
    ));
    Ok(())
}

#[test]
fn a_finished_job_closes_its_open_step_as_cancelled() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let run = store.create_run(&new_run(true))?;
    let job = store.add_job(run, &new_job("build"))?;
    let mut recorder = store.start_job(job)?;
    recorder.record(&JobEvent::StepStarted {
        index: 0,
        name: "Build",
    })?;
    recorder.finish(&job_result(JobConclusion::Cancelled))?;
    let steps = store.steps(job)?;
    assert_eq!(steps[0].status, Status::Completed);
    assert_eq!(steps[0].conclusion, Some(StepConclusion::Cancelled));
    assert_eq!(steps[0].phase, None);
    Ok(())
}

#[test]
fn a_runner_error_fails_the_job_with_the_reason() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let run = store.create_run(&new_run(true))?;
    let job = store.add_job(run, &new_job("build"))?;
    assert!(matches!(
        store.fail_job(job, "docker is down"),
        Err(QueueError::InvalidTransition { .. })
    ));
    let mut recorder = store.start_job(job)?;
    recorder.record(&JobEvent::JobLog(&LogEntry::Runner("pulling".to_owned())))?;
    store.fail_job(job, "docker is down")?;
    let log = store.job_log(job)?;
    assert_eq!(log.len(), 2);
    assert_eq!(
        log[1].entry,
        LogEntry::Annotation(Annotation::runner(AnnotationLevel::Error, "docker is down"))
    );
    assert_eq!(store.complete_run(run)?, JobConclusion::Failure);
    Ok(())
}

#[test]
fn state_survives_reopening_and_interrupted_jobs_are_recovered() -> Result<(), QueueError> {
    let dir = TempDir::new("recover");
    let path = dir.0.join("state").join("lcr.db");
    let (tied_run, running, waiting, alive_job, daemon_run, daemon_running, daemon_waiting);
    {
        let mut dead = Store::open(&path)?;
        dead.set_pid(DEAD_PID);
        tied_run = dead.create_run(&new_run(true))?;
        running = dead.add_job(tied_run, &new_job("build"))?;
        waiting = dead.add_job(tied_run, &new_job("deploy"))?;
        let mut recorder = dead.start_job(running)?;
        recorder.record(&JobEvent::StepStarted {
            index: 0,
            name: "Build",
        })?;
        recorder.record(&JobEvent::StepLog {
            index: 0,
            entry: &stdout("compiling"),
        })?;

        daemon_run = dead.create_run(&new_run(false))?;
        daemon_running = dead.add_job(daemon_run, &new_job("test"))?;
        daemon_waiting = dead.add_job(daemon_run, &new_job("publish"))?;
        dead.start_job(daemon_running)?;
    }
    {
        // Otro proceso vivo (éste) con su job en curso: no se toca.
        let live = Store::open(&path)?;
        let run = live.create_run(&new_run(true))?;
        alive_job = live.add_job(run, &new_job("lint"))?;
        live.start_job(alive_job)?;
    }

    let store = Store::open(&path)?;
    let version: u32 = store
        .conn()
        .pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(version, SCHEMA_VERSION);

    let recovery = store.recover_interrupted()?;
    assert_eq!(recovery.interrupted_jobs, [running, daemon_running]);
    assert_eq!(recovery.cancelled_jobs, [waiting]);
    assert_eq!(recovery.completed_runs, [tied_run]);

    let job = store.job(running)?.ok_or(QueueError::UnknownJob(running))?;
    assert_eq!(job.conclusion, Some(JobConclusion::Failure));
    assert!(job.interrupted);
    let steps = store.steps(running)?;
    assert_eq!(steps[0].conclusion, Some(StepConclusion::Cancelled));
    let log = store.job_log(running)?;
    assert_eq!(log[0].entry, stdout("compiling"));
    assert!(matches!(
        &log[1].entry,
        LogEntry::Annotation(Annotation { level: AnnotationLevel::Error, message, .. })
            if message.contains(&format!("process {DEAD_PID} is gone"))
    ));
    assert_eq!(log[1].step, None);

    let waiting = store.job(waiting)?.ok_or(QueueError::UnknownJob(waiting))?;
    assert_eq!(waiting.conclusion, Some(JobConclusion::Cancelled));
    let tied = store
        .run(tied_run)?
        .ok_or(QueueError::UnknownRun(tied_run))?;
    assert_eq!(tied.conclusion, Some(JobConclusion::Failure));

    // El demonio retoma su cola: la ejecución sigue abierta con el job pendiente.
    let daemon = store
        .run(daemon_run)?
        .ok_or(QueueError::UnknownRun(daemon_run))?;
    assert_eq!(daemon.status, Status::InProgress);
    let pending = store
        .job(daemon_waiting)?
        .ok_or(QueueError::UnknownJob(daemon_waiting))?;
    assert_eq!(pending.status, Status::Queued);

    let alive = store
        .job(alive_job)?
        .ok_or(QueueError::UnknownJob(alive_job))?;
    assert_eq!(alive.status, Status::InProgress);

    assert!(store.recover_interrupted()?.is_empty());
    Ok(())
}

#[test]
fn a_newer_schema_is_refused() -> Result<(), QueueError> {
    let dir = TempDir::new("newer");
    let path = dir.0.join("lcr.db");
    {
        let store = Store::open(&path)?;
        store
            .conn()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
    }
    assert!(matches!(
        Store::open(&path),
        Err(QueueError::NewerSchema { found, supported, .. })
            if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION
    ));
    Ok(())
}

/// Una ejecución de `repository` cerrada con un único job que acaba en `conclusion`.
fn closed_run(
    store: &Store,
    repository: &str,
    conclusion: JobConclusion,
) -> Result<crate::RunId, QueueError> {
    let run = store.create_run(&NewRun {
        repository: repository.to_owned(),
        ..new_run(false)
    })?;
    let job = store.add_job(run, &new_job("build"))?;
    store.complete_unstarted_job(job, conclusion, None)?;
    store.complete_run(run)?;
    Ok(run)
}

#[test]
fn runs_are_listed_newest_first_with_filters() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let first = closed_run(&store, "juanmmm21/infraping", JobConclusion::Success)?;
    let second = closed_run(&store, "juanmmm21/rvscope", JobConclusion::Failure)?;
    let third = closed_run(&store, "juanmmm21/infraping", JobConclusion::TimedOut)?;
    let open = store.create_run(&new_run(false))?;

    let ids = |query: &RunQuery| -> Result<Vec<_>, QueueError> {
        Ok(store.runs(query)?.into_iter().map(|run| run.id).collect())
    };
    let all = RunQuery {
        repository: None,
        failed_only: false,
        limit: 10,
    };
    assert_eq!(ids(&all)?, vec![open, third, second, first]);
    assert_eq!(
        ids(&RunQuery {
            limit: 2,
            ..all.clone()
        })?,
        vec![open, third]
    );

    // Sin distinguir mayúsculas y con o sin dueño, pero nunca por un trozo del nombre.
    for repository in ["JuanMMM21/InfraPing", "infraping", "INFRAPING"] {
        let query = RunQuery {
            repository: Some(repository.to_owned()),
            ..all.clone()
        };
        assert_eq!(ids(&query)?, vec![open, third, first], "{repository}");
    }
    for repository in ["ping", "juanmmm21", "other/infraping"] {
        let query = RunQuery {
            repository: Some(repository.to_owned()),
            ..all.clone()
        };
        assert!(ids(&query)?.is_empty(), "{repository}");
    }

    let failed = RunQuery {
        failed_only: true,
        ..all.clone()
    };
    assert_eq!(ids(&failed)?, vec![third, second]);
    Ok(())
}

#[test]
fn the_tally_counts_open_runs_and_recent_conclusions() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    closed_run(&store, "juanmmm21/a", JobConclusion::Success)?;
    closed_run(&store, "juanmmm21/b", JobConclusion::Success)?;
    closed_run(&store, "juanmmm21/c", JobConclusion::Failure)?;
    store.create_run(&new_run(false))?;
    let running = store.create_run(&new_run(false))?;
    let job = store.add_job(running, &new_job("build"))?;
    let _recorder = store.start_job(job)?;

    let tally = store.run_tally(0)?;
    assert_eq!(tally.queued, 1);
    assert_eq!(tally.in_progress, 1);
    assert_eq!(
        tally.completed,
        vec![(JobConclusion::Success, 2), (JobConclusion::Failure, 1)]
    );

    // Las cerradas antes del corte no cuentan; las abiertas, siempre.
    let later = store.run_tally(i64::MAX)?;
    assert_eq!((later.queued, later.in_progress), (1, 1));
    assert!(later.completed.is_empty());
    Ok(())
}

#[test]
fn a_read_only_store_reads_without_writing() -> Result<(), QueueError> {
    let dir = TempDir::new("read-only");
    let path = dir.0.join("lcr.db");
    assert!(matches!(
        Store::open_read_only(&path),
        Err(QueueError::Open { .. })
    ));
    let run = {
        let store = Store::open(&path)?;
        closed_run(&store, "juanmmm21/infraping", JobConclusion::Success)?
    };

    let reader = Store::open_read_only(&path)?;
    assert_eq!(reader.run(run)?.map(|found| found.id), Some(run));
    assert!(matches!(
        reader.create_run(&new_run(false)),
        Err(QueueError::Sqlite(_))
    ));

    // A la vez que otro proceso escribe (WAL): el lector ve lo ya confirmado.
    let writer = Store::open(&path)?;
    let next = closed_run(&writer, "juanmmm21/rvscope", JobConclusion::Failure)?;
    assert_eq!(reader.run(next)?.map(|found| found.id), Some(next));
    Ok(())
}

#[test]
fn a_read_only_store_refuses_what_is_not_its_database() -> Result<(), QueueError> {
    let dir = TempDir::new("read-only-foreign");
    let path = dir.0.join("lcr.db");
    std::fs::create_dir_all(&dir.0).map_err(|source| QueueError::CreateDir {
        path: dir.0.clone(),
        source,
    })?;
    drop(rusqlite::Connection::open(&path)?);
    assert!(matches!(
        Store::open_read_only(&path),
        Err(QueueError::NotADatabase { .. })
    ));

    let path = dir.0.join("newer.db");
    {
        let store = Store::open(&path)?;
        store
            .conn()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
    }
    assert!(matches!(
        Store::open_read_only(&path),
        Err(QueueError::NewerSchema { .. })
    ));
    Ok(())
}

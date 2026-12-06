use lcr_exec::{JobConclusion, LogEntry};
use lcr_workflow::ConcurrencyQueue;
use lcr_workflow::plan::ResolvedConcurrency;

use crate::{Admission, Claim, GroupHolder, NewJob, NewRun, QueueError, RunId, Status, Store};

/// PID que no puede existir (Linux no pasa de 2^22).
const DEAD_PID: u32 = 0x7fff_fff0;

fn run_in(store: &Store, repository: &str) -> Result<RunId, QueueError> {
    store.create_run(&NewRun {
        repository: repository.to_owned(),
        workflow_path: ".github/workflows/deploy.yml".to_owned(),
        workflow_name: "Deploy".to_owned(),
        event: "push".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        tied_to_process: false,
    })
}

fn run(store: &Store) -> Result<GroupHolder, QueueError> {
    run_in(store, "juanmmm21/rvscope").map(GroupHolder::Run)
}

fn group(name: &str, cancel_in_progress: bool, queue: ConcurrencyQueue) -> ResolvedConcurrency {
    ResolvedConcurrency {
        group: name.to_owned(),
        cancel_in_progress,
        queue,
    }
}

fn single(name: &str) -> ResolvedConcurrency {
    group(name, false, ConcurrencyQueue::Single)
}

fn claim(admission: Admission) -> Claim {
    Claim {
        admission,
        displaced: Vec::new(),
        cancel_running: None,
        started: Vec::new(),
    }
}

/// Quién está en el grupo: el que corre primero (`true`) y los que esperan por orden.
fn members(store: &Store, name: &str) -> Result<Vec<(GroupHolder, bool)>, QueueError> {
    Ok(store
        .group_slots("juanmmm21/rvscope", name)?
        .into_iter()
        .map(|slot| (slot.holder, slot.running))
        .collect())
}

#[test]
fn a_newer_run_replaces_the_one_that_was_waiting() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let (a, b, c) = (run(&store)?, run(&store)?, run(&store)?);

    assert_eq!(
        store.claim_group(a, &single("ci"))?,
        claim(Admission::Running)
    );
    assert_eq!(
        store.claim_group(b, &single("ci"))?,
        claim(Admission::Pending)
    );
    assert_eq!(
        store.claim_group(c, &single("ci"))?,
        Claim {
            displaced: vec![b],
            ..claim(Admission::Pending)
        }
    );
    assert_eq!(members(&store, "ci")?, [(a, true), (c, false)]);

    // Al terminar el que corre entra el que espera; al terminar éste el grupo queda vacío.
    assert_eq!(store.release_group(a)?, Some(c));
    assert_eq!(members(&store, "ci")?, [(c, true)]);
    assert_eq!(store.release_group(c)?, None);
    assert_eq!(store.release_group(c)?, None, "releasing twice is fine");
    assert!(members(&store, "ci")?.is_empty());
    Ok(())
}

#[test]
fn cancel_in_progress_asks_to_cancel_the_running_one_and_waits_for_it() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let (a, b) = (run(&store)?, run(&store)?);
    store.claim_group(a, &single("ci"))?;
    let cancelling = group("ci", true, ConcurrencyQueue::Single);
    assert_eq!(
        store.claim_group(b, &cancelling)?,
        Claim {
            cancel_running: Some(a),
            ..claim(Admission::Pending)
        }
    );
    // El cancelado ocupa el grupo hasta que suelta sus contenedores y se libera.
    assert_eq!(members(&store, "ci")?, [(a, true), (b, false)]);
    assert_eq!(store.release_group(a)?, Some(b));
    Ok(())
}

#[test]
fn queue_max_keeps_a_fifo_line_of_up_to_one_hundred() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let max = group("deploy", false, ConcurrencyQueue::Max);
    let first = run(&store)?;
    assert_eq!(
        store.claim_group(first, &max)?.admission,
        Admission::Running
    );
    let mut waiting = Vec::new();
    for _ in 0..ConcurrencyQueue::MAX_PENDING {
        let holder = run(&store)?;
        assert_eq!(store.claim_group(holder, &max)?, claim(Admission::Pending));
        waiting.push(holder);
    }
    let late = run(&store)?;
    assert_eq!(store.claim_group(late, &max)?, claim(Admission::Rejected));
    assert_eq!(
        store.group_slot(late)?,
        None,
        "a rejected run takes no slot"
    );

    // Salen por orden de llegada.
    assert_eq!(store.release_group(first)?, Some(waiting[0]));
    assert_eq!(store.release_group(waiting[0])?, Some(waiting[1]));

    // Uno con `queue: single` que llega después sustituye a toda la fila.
    let newest = run(&store)?;
    let replaced = store.claim_group(newest, &single("deploy"))?;
    assert_eq!(replaced.displaced, waiting[2..]);
    assert_eq!(
        members(&store, "deploy")?,
        [(waiting[1], true), (newest, false)]
    );
    Ok(())
}

#[test]
fn groups_belong_to_a_repo_and_ignore_case() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let (a, b) = (run(&store)?, run(&store)?);
    let other_repo = GroupHolder::Run(run_in(&store, "juanmmm21/infraping")?);
    store.claim_group(a, &single("Deploy"))?;
    assert_eq!(
        store.claim_group(b, &single("deploy"))?.admission,
        Admission::Pending
    );
    assert_eq!(
        store.claim_group(other_repo, &single("deploy"))?.admission,
        Admission::Running
    );
    // Se enseña como lo escribió el primero.
    let slots = store.group_slots("juanmmm21/rvscope", "DEPLOY")?;
    assert!(slots.iter().all(|slot| slot.group == "Deploy"), "{slots:?}");
    Ok(())
}

#[test]
fn jobs_of_different_runs_share_job_level_groups() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let job = |store: &Store| -> Result<GroupHolder, QueueError> {
        let run = run_in(store, "juanmmm21/rvscope")?;
        let job = store.add_job(
            run,
            &NewJob {
                job_key: "deploy".to_owned(),
                name: "deploy".to_owned(),
                runs_on: "ubuntu-latest".to_owned(),
            },
        )?;
        Ok(GroupHolder::Job(job))
    };
    let (first, second) = (job(&store)?, job(&store)?);
    assert_eq!(
        store.claim_group(first, &single("prod"))?.admission,
        Admission::Running
    );
    assert_eq!(
        store.claim_group(second, &single("prod"))?.admission,
        Admission::Pending
    );
    assert!(matches!(
        store.claim_group(second, &single("staging")),
        Err(QueueError::AlreadyInGroup { group, .. }) if group == "prod"
    ));
    Ok(())
}

#[test]
fn finished_or_unknown_holders_cannot_claim() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let GroupHolder::Run(done) = run(&store)? else {
        unreachable!("run() gives a run");
    };
    store.cancel_pending_run(done, "replaced")?;
    assert!(matches!(
        store.claim_group(GroupHolder::Run(done), &single("ci")),
        Err(QueueError::RunCompleted { .. })
    ));
    assert!(matches!(
        store.claim_group(GroupHolder::Run(RunId(999)), &single("ci")),
        Err(QueueError::UnknownRun(RunId(999)))
    ));
    Ok(())
}

#[test]
fn a_holder_that_finished_without_releasing_does_not_block_the_group() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let (a, b, c) = (run(&store)?, run(&store)?, run(&store)?);
    store.claim_group(a, &single("ci"))?;
    store.claim_group(b, &single("ci"))?;
    let GroupHolder::Run(a_run) = a else {
        unreachable!("run() gives a run");
    };
    // `a` termina por su cuenta y nadie llama a `release_group`.
    store.complete_run(a_run)?;
    assert_eq!(
        store.claim_group(c, &single("ci"))?,
        Claim {
            started: vec![b],
            ..claim(Admission::Pending)
        }
    );
    assert_eq!(members(&store, "ci")?, [(b, true), (c, false)]);
    Ok(())
}

#[test]
fn cancelling_a_pending_run_closes_its_jobs_and_frees_their_groups() -> Result<(), QueueError> {
    let store = Store::open_in_memory()?;
    let run = run_in(&store, "juanmmm21/rvscope")?;
    let new_job = |key: &str| NewJob {
        job_key: key.to_owned(),
        name: key.to_owned(),
        runs_on: "ubuntu-latest".to_owned(),
    };
    let build = store.add_job(run, &new_job("build"))?;
    let deploy = store.add_job(run, &new_job("deploy"))?;
    // `deploy` tenía el turno en `prod` y otro job, de otra ejecución, esperaba detrás.
    let other_run = run_in(&store, "juanmmm21/rvscope")?;
    let other = GroupHolder::Job(store.add_job(other_run, &new_job("deploy"))?);
    store.claim_group(GroupHolder::Job(deploy), &single("prod"))?;
    store.claim_group(other, &single("prod"))?;
    store.claim_group(GroupHolder::Run(run), &single("ci"))?;

    let started = store.cancel_pending_run(run, "replaced by a newer run in group ci")?;
    assert_eq!(started, [other]);

    let stored = store.run(run)?.ok_or(QueueError::UnknownRun(run))?;
    assert_eq!(stored.status, Status::Completed);
    assert_eq!(stored.conclusion, Some(JobConclusion::Cancelled));
    for job in [build, deploy] {
        let stored = store.job(job)?.ok_or(QueueError::UnknownJob(job))?;
        assert_eq!(stored.conclusion, Some(JobConclusion::Cancelled));
        assert_eq!(
            store.job_log(job)?[0].entry,
            LogEntry::Runner("replaced by a newer run in group ci".to_owned())
        );
    }
    assert!(members(&store, "ci")?.is_empty());
    assert_eq!(members(&store, "prod")?, [(other, true)]);

    // Una ejecución con un job en curso no se cancela así: hay que pararlo de verdad.
    let busy = run_in(&store, "juanmmm21/rvscope")?;
    let job = store.add_job(busy, &new_job("build"))?;
    store.start_job(job)?;
    assert!(matches!(
        store.cancel_pending_run(busy, "replaced"),
        Err(QueueError::RunPending { pending: 1, .. })
    ));
    Ok(())
}

#[test]
fn recovery_hands_the_group_to_the_next_in_line() -> Result<(), QueueError> {
    let mut store = Store::open_in_memory()?;
    // Un `lcr run` muerto ocupaba el grupo y una ejecución del demonio esperaba.
    store.set_pid(DEAD_PID);
    let dead = store.create_run(&NewRun {
        repository: "juanmmm21/rvscope".to_owned(),
        workflow_path: ".github/workflows/ci.yml".to_owned(),
        workflow_name: "CI".to_owned(),
        event: "push".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        tied_to_process: true,
    })?;
    store.set_pid(std::process::id());
    let waiting = run(&store)?;
    store.claim_group(GroupHolder::Run(dead), &single("ci"))?;
    store.claim_group(waiting, &single("ci"))?;

    let recovery = store.recover_with(|pid| pid != DEAD_PID)?;
    assert_eq!(recovery.completed_runs, [dead]);
    assert_eq!(recovery.started_in_groups, [waiting]);
    assert_eq!(members(&store, "ci")?, [(waiting, true)]);
    Ok(())
}

#[test]
fn two_processes_claiming_at_once_never_both_run() -> Result<(), QueueError> {
    let dir = std::env::temp_dir().join(format!("lcr-queue-groups-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("lcr.db");
    Store::open(&path)?;
    let claimers: Vec<_> = (0..2)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || -> Result<usize, QueueError> {
                let store = Store::open(&path)?;
                let mut running = 0;
                for _ in 0..25 {
                    let holder = run(&store)?;
                    if store.claim_group(holder, &single("ci"))?.admission == Admission::Running {
                        running += 1;
                    }
                }
                Ok(running)
            })
        })
        .collect();
    let mut granted = 0;
    for claimer in claimers {
        granted += claimer.join().expect("claimer thread")?;
    }
    let store = Store::open(&path)?;
    let slots = store.group_slots("juanmmm21/rvscope", "ci")?;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(granted, 1, "only the first claim of all runs");
    assert_eq!(slots.iter().filter(|slot| slot.running).count(), 1);
    assert_eq!(slots.len(), 2, "one running and the latest waiting");
    Ok(())
}

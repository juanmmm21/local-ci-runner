use lcr_exec::{CancelHandle, CancelToken};
use lcr_queue::{GroupHolder, JobId, NewJob, NewRun, RunId, Store};
use lcr_workflow::ConcurrencyQueue;
use lcr_workflow::plan::ResolvedConcurrency;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn groups() -> Result<(JobGroups, UnboundedReceiver<RunGroupEvent>), Box<dyn std::error::Error>> {
    Ok(JobGroups::new(Store::open_in_memory()?))
}

fn new_run(groups: &JobGroups) -> Result<RunId, Box<dyn std::error::Error>> {
    Ok(groups.store().create_run(&NewRun {
        repository: "juanmmm21/demo".to_owned(),
        workflow_path: ".github/workflows/deploy.yml".to_owned(),
        workflow_name: "Deploy".to_owned(),
        event: "push".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        tied_to_process: true,
    })?)
}

/// Una ejecución nueva con un job `deploy`.
fn new_job(groups: &JobGroups) -> Result<(RunId, JobId), Box<dyn std::error::Error>> {
    let run = new_run(groups)?;
    let job = groups.store().add_job(
        run,
        &NewJob {
            job_key: "deploy".to_owned(),
            name: "deploy".to_owned(),
            runs_on: "ubuntu-latest".to_owned(),
        },
    )?;
    Ok((run, job))
}

fn group(name: &str, cancel_in_progress: bool) -> ResolvedConcurrency {
    ResolvedConcurrency {
        group: name.to_owned(),
        cancel_in_progress,
        queue: ConcurrencyQueue::Single,
    }
}

fn claim(
    groups: &JobGroups,
    (run, job): (RunId, JobId),
    group: &ResolvedConcurrency,
) -> (Entry, CancelToken) {
    let (cancel, token) = CancelHandle::new();
    let claimant = Claimant {
        job,
        run,
        name: "deploy",
        cancel,
    };
    (groups.claim(claimant, group), token)
}

fn waiting(entry: Entry) -> Result<oneshot::Receiver<Turn>, String> {
    match entry {
        Entry::Waiting(turn) => Ok(turn),
        other => Err(format!("expected to wait, got {other:?}")),
    }
}

#[test]
fn a_job_of_another_run_waits_until_the_group_is_left() -> TestResult {
    let (groups, _) = groups()?;
    let first = new_job(&groups)?;
    let second = new_job(&groups)?;
    let prod = group("deploy-prod", false);

    assert!(matches!(claim(&groups, first, &prod).0, Entry::Admitted));
    let mut turn = waiting(claim(&groups, second, &prod).0)?;
    assert!(
        turn.try_recv().is_err(),
        "it must not start while the first runs"
    );

    groups.leave(first.1);
    assert_eq!(turn.try_recv()?, Turn::Go);
    let slots = groups
        .store()
        .group_slots("juanmmm21/demo", "deploy-prod")?;
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].holder, GroupHolder::Job(second.1));
    assert!(slots[0].running);
    Ok(())
}

#[test]
fn a_newer_job_takes_the_place_of_the_one_waiting() -> TestResult {
    let (groups, _) = groups()?;
    let prod = group("deploy-prod", false);
    let first = new_job(&groups)?;
    let second = new_job(&groups)?;
    let third = new_job(&groups)?;

    claim(&groups, first, &prod);
    let mut replaced = waiting(claim(&groups, second, &prod).0)?;
    let mut newest = waiting(claim(&groups, third, &prod).0)?;

    let Turn::Cancelled(reason) = replaced.try_recv()? else {
        return Err("the replaced job should be cancelled".into());
    };
    assert!(
        reason.starts_with("cancelled before it started"),
        "{reason}"
    );
    assert!(reason.contains(&format!("of run {}", third.0)), "{reason}");
    assert!(reason.contains("`deploy-prod`"), "{reason}");
    assert!(newest.try_recv().is_err());

    groups.leave(first.1);
    assert_eq!(newest.try_recv()?, Turn::Go);
    Ok(())
}

#[test]
fn cancel_in_progress_cancels_the_running_job_and_waits_for_it() -> TestResult {
    let (groups, _) = groups()?;
    let first = new_job(&groups)?;
    let second = new_job(&groups)?;

    let (entry, running) = claim(&groups, first, &group("deploy-prod", false));
    assert!(matches!(entry, Entry::Admitted));
    assert!(!running.is_cancelled());

    let mut turn = waiting(claim(&groups, second, &group("deploy-prod", true)).0)?;
    assert!(running.is_cancelled());
    assert!(
        turn.try_recv().is_err(),
        "it starts only once the cancelled one is gone"
    );

    groups.leave(first.1);
    assert_eq!(turn.try_recv()?, Turn::Go);
    Ok(())
}

#[test]
fn a_job_in_the_group_of_its_own_run_does_not_wait_for_itself() -> TestResult {
    let (groups, _) = groups()?;
    let (run, job) = new_job(&groups)?;
    let prod = group("Deploy-Prod", false);
    groups.store().claim_group(GroupHolder::Run(run), &prod)?;

    assert!(matches!(
        claim(&groups, (run, job), &group("deploy-prod", false)).0,
        Entry::Admitted
    ));
    assert_eq!(groups.store().group_slot(GroupHolder::Job(job))?, None);
    Ok(())
}

#[test]
fn runs_that_share_the_group_with_a_job_are_handed_to_the_daemon() -> TestResult {
    let (groups, mut events) = groups()?;
    let prod = group("deploy-prod", false);
    let first = new_job(&groups)?;
    claim(&groups, first, &prod);

    // Otra ejecución con ese grupo de workflow espera detrás del job…
    let waiting_run = new_run(&groups)?;
    groups
        .store()
        .claim_group(GroupHolder::Run(waiting_run), &prod)?;
    // …y un job más nuevo le quita el sitio.
    let second = new_job(&groups)?;
    let mut turn = waiting(claim(&groups, second, &prod).0)?;
    match events.try_recv()? {
        RunGroupEvent::Displaced { run, reason } => {
            assert_eq!(run, waiting_run);
            assert!(reason.contains("takes its place"), "{reason}");
        }
        other => return Err(format!("expected Displaced, got {other:?}").into()),
    }

    // Una ejecución que corre en el grupo se cancela por el demonio.
    groups.leave(first.1);
    assert_eq!(turn.try_recv()?, Turn::Go);
    let running_run = new_run(&groups)?;
    groups
        .store()
        .claim_group(GroupHolder::Run(running_run), &prod)?;
    groups.leave(second.1);
    assert_eq!(events.try_recv()?, RunGroupEvent::Start(running_run));
    let third = new_job(&groups)?;
    waiting(claim(&groups, third, &group("deploy-prod", true)).0)?;
    assert_eq!(events.try_recv()?, RunGroupEvent::Cancel(running_run));
    Ok(())
}

#[test]
fn a_group_that_cannot_be_claimed_does_not_let_the_job_run() -> TestResult {
    let (groups, _) = groups()?;
    let run = new_run(&groups)?;
    let (entry, _) = claim(&groups, (run, JobId(999)), &group("deploy-prod", false));
    match entry {
        Entry::Refused { cancelled, reason } => {
            assert!(!cancelled);
            assert!(reason.starts_with("not run: the concurrency group `deploy-prod`"));
        }
        other => return Err(format!("expected Refused, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn a_full_queue_cancels_the_job_without_running_it() -> TestResult {
    let (groups, _) = groups()?;
    let max = ResolvedConcurrency {
        group: "deploy-prod".to_owned(),
        cancel_in_progress: false,
        queue: ConcurrencyQueue::Max,
    };
    claim(&groups, new_job(&groups)?, &max);
    for _ in 0..ConcurrencyQueue::MAX_PENDING {
        waiting(claim(&groups, new_job(&groups)?, &max).0)?;
    }
    match claim(&groups, new_job(&groups)?, &max).0 {
        Entry::Refused { cancelled, reason } => {
            assert!(cancelled);
            assert!(reason.contains("already has 100 waiting"), "{reason}");
        }
        other => return Err(format!("expected Refused, got {other:?}").into()),
    }
    Ok(())
}

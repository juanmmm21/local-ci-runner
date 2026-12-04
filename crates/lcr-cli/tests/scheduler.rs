//! El planificador de punta a punta: `lcr run` de un workflow entero con `needs`, salidas entre
//! jobs, una matriz que sale de ellas, `max-parallel`, `fail-fast` y `if: always()`, comprobado
//! en el historial que deja.
//!
//! Necesita Docker (y bajar `alpine` la primera vez):
//! `cargo test -p lcr-cli --test scheduler -- --ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;

use lcr_exec::JobConclusion;
use lcr_queue::{Status, Store};

const WORKFLOW: &str = r#"
name: pipeline
on: push
jobs:
  setup:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.m.outputs.matrix }}
      version: ${{ steps.m.outputs.version }}
    steps:
      - id: m
        run: |
          echo 'matrix={"n":[1,2,3]}' >> "$GITHUB_OUTPUT"
          echo 'version=1.2.0' >> "$GITHUB_OUTPUT"
  build:
    needs: setup
    runs-on: ubuntu-latest
    strategy:
      max-parallel: 2
      matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}
    env:
      VERSION: ${{ needs.setup.outputs.version }}
    steps:
      - run: echo "built $VERSION for ${{ matrix.n }}"
  flaky:
    needs: setup
    runs-on: ubuntu-latest
    strategy:
      max-parallel: 1
      matrix:
        n: [1, 2, 3]
    steps:
      - run: test "${{ matrix.n }}" != 2
  deploy:
    needs: [build, flaky]
    runs-on: ubuntu-latest
    steps:
      - run: echo deploy
  report:
    needs: [build, flaky]
    if: always()
    runs-on: ubuntu-latest
    steps:
      - run: echo "report build=${{ needs.build.result }} flaky=${{ needs.flaky.result }}"
"#;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=lcr", "-c", "user.email=lcr@localhost"])
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn repo() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lcr-scheduler-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".github/workflows")).expect("repo dir");
    std::fs::write(dir.join(".github/workflows/ci.yml"), WORKFLOW).expect("workflow");
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "pipeline"]);
    dir
}

#[test]
#[ignore = "needs Docker"]
fn a_whole_workflow_runs_with_needs_outputs_fail_fast_and_always() {
    let dir = repo();
    let state_db = dir.with_extension("db");
    let output = Command::new(env!("CARGO_BIN_EXE_lcr"))
        .arg("run")
        .arg(dir.join(".github/workflows/ci.yml"))
        .arg("--workspace")
        .arg(&dir)
        .args(["--image", "ubuntu-latest=alpine:3.20", "--max-jobs", "3"])
        .arg("--state-db")
        .arg(&state_db)
        .output()
        .expect("lcr runs");
    let log = String::from_utf8_lossy(&output.stdout).into_owned();

    let store = Store::open(&state_db).expect("history");
    let run = store.recent_runs(1).expect("runs").remove(0);
    let jobs: Vec<(String, Status, Option<JobConclusion>)> = store
        .jobs(run.id)
        .expect("jobs")
        .into_iter()
        .map(|job| (job.name, job.status, job.conclusion))
        .collect();
    drop(store);
    std::fs::remove_dir_all(&dir).expect("repo removed");
    for suffix in ["", "-wal", "-shm"] {
        let mut path = state_db.clone().into_os_string();
        path.push(suffix);
        let _ = std::fs::remove_file(path);
    }

    assert!(!output.status.success(), "flaky fails the run\n{log}");
    assert_eq!(run.conclusion, Some(JobConclusion::Failure));
    let conclusion = |name: &str| {
        jobs.iter()
            .find(|(job, _, _)| job == name)
            .map(|(_, status, conclusion)| {
                assert_eq!(*status, Status::Completed, "{name}");
                *conclusion
            })
            .unwrap_or_else(|| panic!("{name} is not in the history: {jobs:?}"))
    };
    for name in [
        "setup",
        "build (1)",
        "build (2)",
        "build (3)",
        "flaky (1)",
        "report",
    ] {
        assert_eq!(
            conclusion(name),
            Some(JobConclusion::Success),
            "{name}\n{log}"
        );
    }
    assert_eq!(conclusion("flaky (2)"), Some(JobConclusion::Failure));
    assert_eq!(conclusion("flaky (3)"), Some(JobConclusion::Cancelled));
    assert_eq!(conclusion("deploy"), Some(JobConclusion::Skipped));
    assert_eq!(jobs.len(), 9, "{jobs:?}");

    assert!(log.contains("built 1.2.0 for 3"), "{log}");
    assert!(
        log.contains("cancelled by fail-fast: `flaky (2)` failed"),
        "{log}"
    );
    assert!(log.contains("report build=success flaky=failure"), "{log}");
}

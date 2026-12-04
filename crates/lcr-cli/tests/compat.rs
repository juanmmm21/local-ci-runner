//! Prueba de compatibilidad: los workflows de `tests/fixtures`, **sin tocar**, corridos con `lcr
//! run` sobre un clon de su repo público en un commit fijo. Cada job dice lo que se espera de él:
//! que pase, o que falle por una diferencia conocida del runner, con la explicación que da `lcr`.
//!
//! Necesita Docker y red, y tarda (compila Rust, instala Python, Node y Go):
//! `cargo test -p lcr-cli --test compat -- --ignored --test-threads 1`.
//!
//! Cada caso corre un job con `--job`; ninguno de los elegidos tiene `needs`, así que corre solo.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;

use lcr_exec::JobConclusion;
use lcr_queue::{Status, Store};

/// Lo que se espera de un job.
enum Expect {
    /// Todas sus combinaciones pasan.
    Success,
    /// Falla, y el log dice cada uno de estos textos (la causa que explica `lcr`).
    Failure(&'static [&'static str]),
}

struct Case {
    fixture: &'static str,
    repo: &'static str,
    sha: &'static str,
    job: &'static str,
    expect: Expect,
}

const SKIPPED_CHECKOUT: &str = "skipped: the workspace already holds the local checkout of";
const MISSING_TOOL: &str = "is not installed in the job image";

const LLM_EVAL_HARNESS: (&str, &str) = (
    "llm-eval-harness",
    "a5a9e1a0179cb57e41113cc40ef20bdafb4dcfb8",
);
const INFRAPING: (&str, &str) = ("infraping", "a05ccbdd58cfaaba743dc4291c5d0f061b5e2042");
const MONEYWATCHER: (&str, &str) = ("MoneyWatcher", "e29b3aa7c55d28613361b8d08b4742b2a39c8dc5");
const FLEET: (&str, &str) = ("fleet", "dab9dcd4bc81e4ecf10aacc39743e40346cda420");
const RVSCOPE: (&str, &str) = ("rvscope", "169ea6dd0f247bd2c5741529aefad3815cfa06b1");
const BPLUS: (&str, &str) = (
    "bplus-tree-storage-engine",
    "cd1a520576d6b7d8ca290b9b5a2026d6e354d756",
);

fn case(
    fixture: &'static str,
    (repo, sha): (&'static str, &'static str),
    job: &'static str,
    expect: Expect,
) -> Case {
    Case {
        fixture,
        repo,
        sha,
        job,
        expect,
    }
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

/// Clon superficial del commit fijado, con `origin` apuntando a GitHub para que `lcr run` sepa
/// qué repo es.
fn clone_at(repo: &str, sha: &str, job: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lcr-compat-{}-{repo}-{job}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("old clone removed");
    }
    std::fs::create_dir_all(&dir).expect("clone dir");
    git(&dir, &["init", "-q"]);
    git(
        &dir,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/juanmmm21/{repo}.git"),
        ],
    );
    git(&dir, &["fetch", "-q", "--depth", "1", "origin", sha]);
    git(&dir, &["checkout", "-q", "--detach", "FETCH_HEAD"]);
    dir
}

/// Conclusión de la última ejecución guardada y, por job, su estado y cuántas líneas de log tiene.
fn recorded(state_db: &Path) -> (Option<JobConclusion>, Vec<(Status, usize)>) {
    let store = Store::open(state_db).expect("history opens");
    let runs = store.recent_runs(1).expect("runs");
    let run = runs.first().expect("the run is in the history");
    let jobs = store
        .jobs(run.id)
        .expect("jobs")
        .into_iter()
        .map(|job| (job.status, store.job_log(job.id).expect("log").len()))
        .collect();
    (run.conclusion, jobs)
}

fn run(case: &Case) {
    let workspace = clone_at(case.repo, case.sha, case.job);
    // Historial propio de la prueba, para no mezclarlo con el de verdad.
    let state_db = workspace.with_extension("db");
    let output = Command::new(env!("CARGO_BIN_EXE_lcr"))
        .arg("run")
        .arg(fixtures_dir().join(case.fixture))
        .args(["--job", case.job, "--ref", "refs/heads/main", "--workspace"])
        .arg(&workspace)
        .arg("--state-db")
        .arg(&state_db)
        .output()
        .expect("lcr runs");
    let removed = std::fs::remove_dir_all(&workspace);
    let history = recorded(&state_db);
    for suffix in ["", "-wal", "-shm"] {
        let mut path = state_db.clone().into_os_string();
        path.push(suffix);
        let _ = std::fs::remove_file(path);
    }
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let tail: String = {
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(60)..].join("\n")
    };
    let name = format!("{} / {}", case.fixture, case.job);

    // Los workflows se corren tal cual: el `actions/checkout` del propio repo se salta y se dice.
    assert!(
        log.contains(SKIPPED_CHECKOUT),
        "{name}: actions/checkout was not skipped\n{tail}"
    );
    let (run_conclusion, jobs) = history;
    assert!(
        jobs.iter()
            .all(|(status, lines)| *status == Status::Completed && *lines > 0),
        "{name}: the history has unfinished jobs or empty logs: {jobs:?}"
    );
    match case.expect {
        Expect::Success => {
            assert!(output.status.success(), "{name}: expected success\n{tail}");
            assert_eq!(
                run_conclusion,
                Some(JobConclusion::Success),
                "{name}: history"
            );
        }
        Expect::Failure(reasons) => {
            assert!(
                !output.status.success(),
                "{name}: expected a failure\n{tail}"
            );
            for reason in reasons {
                assert!(log.contains(reason), "{name}: missing `{reason}`\n{tail}");
            }
            assert_eq!(
                run_conclusion,
                Some(JobConclusion::Failure),
                "{name}: history"
            );
        }
    }
    removed.expect("clone removed");
}

#[test]
#[ignore = "needs Docker and network access; slow"]
fn llm_eval_harness_test_python_matrix() {
    run(&case(
        "llm-eval-harness-ci.yml",
        LLM_EVAL_HARNESS,
        "test",
        Expect::Success,
    ));
}

#[test]
#[ignore = "needs Docker and network access; slow"]
fn infraping_test_go() {
    run(&case(
        "infraping-release.yml",
        INFRAPING,
        "test",
        Expect::Success,
    ));
}

#[test]
#[ignore = "needs Docker and network access; slow"]
fn moneywatcher_core_rust_with_actions_cache() {
    run(&case(
        "moneywatcher-ci.yml",
        MONEYWATCHER,
        "core",
        Expect::Success,
    ));
}

#[test]
#[ignore = "needs Docker and network access; slow"]
fn moneywatcher_frontend_node_with_npm_cache() {
    run(&case(
        "moneywatcher-ci.yml",
        MONEYWATCHER,
        "frontend",
        Expect::Success,
    ));
}

#[test]
#[ignore = "needs Docker and network access; slow"]
fn rvscope_rust_with_rust_cache() {
    run(&case("rvscope-ci.yml", RVSCOPE, "rust", Expect::Success));
}

/// La combinación de Ubuntu pasa; la de macOS no se puede correr y se dice.
#[test]
#[ignore = "needs Docker and network access; slow"]
fn fleet_check_ubuntu_passes_and_macos_is_unsupported() {
    run(&case(
        "fleet-ci.yml",
        FLEET,
        "check",
        Expect::Failure(&[
            "unsupported: `macos-latest` needs a macOS runner",
            "1 of 2 job(s) did not succeed",
        ]),
    ));
}

/// El Chromium de Playwright necesita librerías que el runner de GitHub trae y la imagen
/// `act-24.04` no (ADR 0002).
#[test]
#[ignore = "needs Docker and network access; slow"]
fn rvscope_web_misses_chromium_libraries_in_the_image() {
    run(&case(
        "rvscope-ci.yml",
        RVSCOPE,
        "web",
        Expect::Failure(&["the shared library `libnspr4.so` is missing from the job image"]),
    ));
}

/// `cargo` viene de serie en el runner de GitHub y no en `act-24.04` (ADR 0002).
#[test]
#[ignore = "needs Docker and network access; slow"]
fn bplus_lint_misses_cargo_in_the_image() {
    run(&case(
        "bplus-tree-native-wheels.yml",
        BPLUS,
        "lint",
        Expect::Failure(&[MISSING_TOOL, "`cargo`"]),
    ));
}

/// `PyO3/maturin-action` lanza `docker` dentro del job: no soportado (los jobs no tienen el
/// socket de Docker). La combinación de macOS, no soportada.
#[test]
#[ignore = "needs Docker and network access; slow"]
fn bplus_build_needs_docker_inside_the_job() {
    run(&case(
        "bplus-tree-native-wheels.yml",
        BPLUS,
        "build",
        Expect::Failure(&[
            "this step needs a Docker daemon inside the job, which lcr does not support",
            "unsupported: `macos-14` needs a macOS runner",
        ]),
    ));
}

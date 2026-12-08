//! `lcr daemon`: vigila los repos de la configuración y decide qué workflows dispara cada
//! cambio. Junta el sondeo con `ETag` (ADR 0013), los workflows leídos en el commit del evento
//! (sin checkout, ADR 0008) y los filtros de `on:`.
//!
//! De momento solo en seco (`--dry-run`): dice qué lanzaría sin ejecutar nada. Por eso solo
//! guarda la foto de un repo cuando el sondeo no trae eventos: así los cambios que ve en seco
//! no se dan por atendidos y el demonio de verdad los lanzará.

pub mod config;

use std::path::PathBuf;
use std::sync::Arc;

use lcr_github::{
    AccessToken, AppCredentials, DEFAULT_API_URL, GithubApp, GithubError, InstallationTokens,
    MergeCommit, PolledEvent, RepoEvent, RepoPoller, RepoSnapshot, WorkflowFile,
};
use lcr_queue::{Store, default_path};
use lcr_workflow::graph::job_stages;
use lcr_workflow::{TriggerDecision, parse_workflow, skip_instruction};

use crate::size::format_size;

pub use config::{DaemonConfig, RepoConfig, default_config_path};

pub struct DaemonArgs {
    pub config: PathBuf,
    pub once: bool,
}

/// Qué pasaría con un workflow ante un evento.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Run {
        name: String,
        jobs: usize,
    },
    Skip(String),
    /// El workflow no se puede leer: GitHub tampoco lo correría, y lcr lo dice.
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
        Some(count) => format!("at most {count} jobs at once"),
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

/// Un repo vigilado con su sondeo.
struct Watched {
    config: RepoConfig,
    installation: u64,
    poller: RepoPoller,
}

pub fn run(args: &DaemonArgs) -> Result<(), String> {
    let config = DaemonConfig::load(&args.config, crate::github::default_key_path())?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|problem| format!("cannot start the async runtime: {problem}"))?
        .block_on(run_async(&config, args.once))
}

async fn run_async(config: &DaemonConfig, once: bool) -> Result<(), String> {
    let pem = crate::github::read_key(&config.app_key)?;
    let credentials = AppCredentials::from_pem(config.app_id.to_string(), &pem)
        .map_err(|problem| problem.to_string())?;
    let api_url = config.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
    let app =
        Arc::new(GithubApp::new(credentials, api_url).map_err(|problem| problem.to_string())?);
    let tokens = InstallationTokens::new(app.clone());

    let db_path = config
        .state_db
        .clone()
        .or_else(default_path)
        .ok_or("cannot find a state directory for the database (set HOME or state-db)")?;
    let store =
        Store::open(&db_path).map_err(|problem| format!("{}: {problem}", db_path.display()))?;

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
        watched.push(Watched {
            config: repo.clone(),
            installation: installation.id,
            poller,
        });
    }
    if watched.is_empty() {
        return Err("none of the configured repositories can be watched".to_owned());
    }
    println!(
        "lcr daemon (dry run): watching {} repositories every {} s; nothing is run",
        watched.len(),
        config.poll_interval.as_secs()
    );
    println!("{}", describe_limits(config));

    loop {
        for repo in &mut watched {
            if let Err(problem) = poll_repo(&app, &tokens, &store, repo).await {
                eprintln!("{}: {problem}", repo.config.full_name());
            }
        }
        if once {
            return Ok(());
        }
        tokio::select! {
            () = tokio::time::sleep(config.poll_interval) => {}
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|problem| format!("cannot listen for Ctrl-C: {problem}"))?;
                println!("stopped");
                return Ok(());
            }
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

async fn poll_repo(
    app: &GithubApp,
    tokens: &InstallationTokens,
    store: &Store,
    repo: &mut Watched,
) -> Result<(), String> {
    let name = repo.config.full_name();
    let token = tokens
        .token(repo.installation)
        .await
        .map_err(|problem| problem.to_string())?;
    let report = match repo.poller.poll(&token).await {
        Ok(report) => report,
        Err(problem) => {
            if matches!(problem, GithubError::Api { status: 401, .. }) {
                tokens.forget(repo.installation).await;
            }
            return Err(format!("polling failed: {problem}"));
        }
    };
    if report.baseline {
        println!("{name}: first look, snapshot taken");
    }
    if report.events.is_empty()
        && let Some(snapshot) = repo.poller.snapshot()
    {
        let text = serde_json::to_string(snapshot)
            .map_err(|problem| format!("cannot save the snapshot: {problem}"))?;
        store
            .save_poll_snapshot(&name, &text)
            .map_err(|problem| format!("cannot save the snapshot: {problem}"))?;
    }
    for event in &report.events {
        println!("{name}: {}", describe_event(event, &name));
        match workflows_for(app, &token, &repo.config, event).await {
            Ok(Ok(files)) => {
                let outcomes = decide_workflows(event, &files, &repo.config);
                if outcomes.is_empty() {
                    println!("  no watched workflows in that commit");
                }
                for outcome in outcomes {
                    match outcome.verdict {
                        Verdict::Run { name, jobs } => {
                            println!(
                                "  would run  {} — {name} ({})",
                                outcome.path,
                                crate::plural(jobs, "job")
                            );
                        }
                        Verdict::Skip(reason) => {
                            println!("  skip       {}: {reason}", outcome.path)
                        }
                        Verdict::Invalid(reason) => {
                            println!("  invalid    {}: {reason}", outcome.path);
                        }
                    }
                }
            }
            Ok(Err(reason)) => println!("  nothing to run: {reason}"),
            Err(problem) => println!("  cannot read its workflows: {problem}"),
        }
    }
    Ok(())
}

/// Los workflows con los que GitHub atendería el evento: en un push, los del commit empujado;
/// en un pull request, los del commit de fusión de prueba. `Ok(Err(motivo))` cuando no se lanza
/// nada: el commit pide saltarse la CI o no hay commit del que leerlos (conflictos...).
async fn workflows_for(
    app: &GithubApp,
    token: &AccessToken,
    repo: &RepoConfig,
    event: &PolledEvent,
) -> Result<Result<Vec<WorkflowFile>, String>, GithubError> {
    let head = match &event.event {
        RepoEvent::Push { after, .. } => after,
        RepoEvent::PullRequest { pull, .. } => &pull.head_sha,
    };
    let message = app
        .commit_message(token, &repo.owner, &repo.name, head)
        .await?;
    if let Some(instruction) = skip_instruction(&message) {
        return Ok(Err(format!(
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
                    return Ok(Err(
                        "the pull request has conflicts with its base; GitHub does not run its \
                         workflows either"
                            .to_owned(),
                    ));
                }
                MergeCommit::NotReady => {
                    return Ok(Err(
                        "GitHub is still preparing the merge commit of the pull request".to_owned(),
                    ));
                }
            }
        }
    };
    let files = app
        .workflow_files(token, &repo.owner, &repo.name, &commit)
        .await?;
    Ok(Ok(files))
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
        assert_eq!(
            outcomes,
            [
                WorkflowOutcome {
                    path: ".github/workflows/ci.yml".into(),
                    verdict: Verdict::Run {
                        name: "CI".into(),
                        jobs: 2
                    },
                },
                WorkflowOutcome {
                    path: ".github/workflows/release.yml".into(),
                    verdict: Verdict::Skip("branch `main` does not pass the branch filters".into()),
                },
            ]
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

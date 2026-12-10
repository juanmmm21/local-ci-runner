mod checkout;
mod checks;
mod daemon;
mod execute;
mod github;
mod history;
mod job_groups;
mod run;
mod secrets;
mod size;
mod status;
mod stop;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use lcr_exec::ImageMap;
use lcr_workflow::expr::{Contexts, ExprValue};
use lcr_workflow::graph::job_stages;
use lcr_workflow::plan::{PlanEntry, plan_workflow};
use lcr_workflow::{JobBody, Workflow, parse_workflow};

/// Run GitHub Actions workflows on your own machine.
#[derive(Debug, Parser)]
#[command(name = "lcr", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Parse and validate workflow files: structure, job graph and action references.
    Check {
        /// Workflow files to check.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Show the jobs a workflow would run, stage by stage, with matrices expanded.
    Plan {
        /// Workflow file to plan.
        file: PathBuf,
        /// Event that triggers the run.
        #[arg(long, default_value = "push")]
        event: String,
        /// Git ref of the run.
        #[arg(long = "ref", default_value = "refs/heads/main")]
        git_ref: String,
        /// Run jobs with LABEL on IMAGE instead of the default (repeatable), e.g.
        /// `--image ubuntu-latest=catthehacker/ubuntu:full-24.04`.
        #[arg(long = "image", value_name = "LABEL=IMAGE")]
        images: Vec<String>,
    },
    /// Run a workflow in Docker on the local checkout, streaming its log.
    ///
    /// Jobs run in the order their `needs` allow, several at a time, with `if:`, `fail-fast`
    /// and `max-parallel` as on GitHub. Each job gets a fresh copy of the checkout (the
    /// current commit plus uncommitted changes, without ignored files), so the real one is
    /// never touched.
    Run {
        /// Workflow file.
        file: PathBuf,
        /// Run only this job (the key under `jobs:`) and the jobs it needs.
        #[arg(long)]
        job: Option<String>,
        /// Event that triggers the run.
        #[arg(long, default_value = "push")]
        event: String,
        /// Git ref of the run (default: the checked-out branch).
        #[arg(long = "ref")]
        git_ref: Option<String>,
        /// Run jobs with LABEL on IMAGE instead of the default (repeatable).
        #[arg(long = "image", value_name = "LABEL=IMAGE")]
        images: Vec<String>,
        /// Checkout to run on.
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        /// Mount the workspace itself instead of a copy: steps can change your files.
        #[arg(long)]
        bind: bool,
        /// Show `::debug::` messages.
        #[arg(long)]
        debug: bool,
        /// Most jobs running at once (default: as many 4-CPU jobs as fit in half the CPU cores,
        /// between 1 and 4).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..))]
        max_jobs: Option<u16>,
        /// `workflow_dispatch` input (repeatable).
        #[arg(long = "input", value_name = "NAME=VALUE")]
        inputs: Vec<String>,
        /// Secrets for `secrets.NAME`: a TOML file with one `NAME = "value"` per line that only
        /// you can read (chmod 600). Their values are masked in the log and never saved.
        #[arg(long, value_name = "PATH")]
        secrets_file: Option<PathBuf>,
        /// Do not save this run in the history (runs, jobs, steps and logs).
        #[arg(long, conflicts_with = "state_db")]
        no_history: bool,
        /// History database to use instead of `$XDG_STATE_HOME/lcr/lcr.db`.
        #[arg(long, value_name = "PATH")]
        state_db: Option<PathBuf>,
        /// Do not keep cargo, npm, pip and Go caches between runs of this repository.
        #[arg(long, conflicts_with = "dep_cache_max")]
        no_dep_cache: bool,
        /// Most disk for the dependency caches of all repositories; the least recently used are
        /// removed after the run when they go over it.
        #[arg(long, value_name = "SIZE", default_value = "20G", value_parser = size::parse_size)]
        dep_cache_max: u64,
        /// Most disk for the `actions/cache` entries of all repositories; the least recently
        /// used are removed after the run when they go over it.
        #[arg(long, value_name = "SIZE", default_value = "20G", value_parser = size::parse_size)]
        actions_cache_max: u64,
        /// Report each job as a check run of the GitHub App on the commit being tested (needs a
        /// clean, pushed checkout).
        #[arg(long, requires = "app_id")]
        checks: bool,
        /// The GitHub App's ID, for --checks.
        #[arg(long, env = "LCR_GITHUB_APP_ID")]
        app_id: Option<String>,
        /// The GitHub App's private key, for --checks (default:
        /// `~/.config/lcr/github-app.private-key.pem`).
        #[arg(long, env = "LCR_GITHUB_APP_KEY", value_name = "PATH")]
        app_key: Option<PathBuf>,
    },
    /// Watch the repositories of a configuration file and run the workflows each change
    /// triggers, reporting every job as a check run (`$XDG_CONFIG_HOME/lcr/daemon.toml` by
    /// default).
    ///
    /// The first look at a repository only takes a snapshot; from then on every push and pull
    /// request is checked against the `on:` filters of the workflows in its commit, and the
    /// ones that pass run in Docker. Stop it with Ctrl-C or SIGTERM: running jobs are
    /// cancelled and their checks closed; a second signal quits at once.
    #[command(args_conflicts_with_subcommands = true)]
    Daemon {
        #[command(subcommand)]
        action: Option<DaemonCommand>,
        /// Configuration file.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Poll every repository once, wait for the runs it starts and exit.
        #[arg(long)]
        once: bool,
        /// Only say what would run; nothing is run and no check is created.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show what lcr has run, from its history: the latest runs, or one run with its jobs and
    /// steps (and with --log, the saved log of its failed jobs).
    ///
    /// It reads the same database `lcr run` and `lcr daemon` write, without changing it, so it
    /// is safe to use while the daemon runs.
    Status {
        /// Run to show in detail (the number in the `run` column).
        #[arg(value_name = "RUN")]
        run: Option<i64>,
        /// Only runs of this repository (`owner/name`, or just `name`).
        #[arg(long, value_name = "REPO", conflicts_with = "run")]
        repo: Option<String>,
        /// Only runs that failed.
        #[arg(long, conflicts_with = "run")]
        failed: bool,
        /// How many runs to list.
        #[arg(
            long,
            short = 'n',
            value_name = "N",
            default_value_t = 20,
            conflicts_with = "run",
            value_parser = clap::value_parser!(u32).range(1..=1000)
        )]
        limit: u32,
        /// Print the saved log of the run's failed jobs (of all its jobs if none failed, or of
        /// the one given with --job).
        #[arg(long, requires = "run")]
        log: bool,
        /// Only this job of the run: its check name (`test (3.12)`) or its key under `jobs:`.
        #[arg(long, value_name = "JOB", requires = "run")]
        job: Option<String>,
        /// History database to read instead of `$XDG_STATE_HOME/lcr/lcr.db`.
        #[arg(long, value_name = "PATH")]
        state_db: Option<PathBuf>,
    },
    /// Talk to GitHub as the GitHub App.
    Github {
        #[command(subcommand)]
        command: GithubCommand,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Write the systemd user unit (`~/.config/systemd/user/lcr.service`) that runs this lcr
    /// binary as `lcr daemon --config PATH`. It only writes the file: enable it with
    /// `systemctl --user enable --now lcr.service`.
    Install {
        /// Configuration file the service uses; it must already be valid.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Folder for the unit (default: `$XDG_CONFIG_HOME/systemd/user`).
        #[arg(long, value_name = "DIR")]
        unit_dir: Option<PathBuf>,
        /// Replace an existing unit that differs.
        #[arg(long)]
        force: bool,
    },
    /// Print the nftables rules that keep the jobs away from the home network, Tailscale and
    /// the services of this machine: only the internet and lcr's own results service stay
    /// open. lcr runs without root, so it only prints them: load them with
    /// `lcr daemon firewall | sudo nft -f -`, or keep them across reboots with `--unit`.
    Firewall {
        /// Print a systemd system unit that loads the rules at boot, for
        /// `/etc/systemd/system/lcr-firewall.service`.
        #[arg(long)]
        unit: bool,
    },
    /// Send the failure notice of a saved run to the `[notify]` command, as the daemon does
    /// when a run fails: a way to try the command without waiting for something to break.
    Notify {
        /// The run (its number in `lcr status`); it must have failed.
        #[arg(value_name = "RUN")]
        run: i64,
        /// Configuration file with the `[notify]` command.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// History database instead of the configuration's.
        #[arg(long, value_name = "PATH")]
        state_db: Option<PathBuf>,
        /// Only print the JSON the command would get on its standard input.
        #[arg(long)]
        print: bool,
    },
}

#[derive(Debug, Subcommand)]
enum GithubCommand {
    /// Check the app end to end: its key, permissions, installations, and a poll of each
    /// installed repository.
    Check {
        /// The App ID shown on the app's settings page.
        #[arg(long, env = "LCR_GITHUB_APP_ID")]
        app_id: String,
        /// The app's private key (default: `~/.config/lcr/github-app.private-key.pem`).
        #[arg(long, env = "LCR_GITHUB_APP_KEY", value_name = "PATH")]
        key: Option<PathBuf>,
        /// GitHub API URL, for GitHub Enterprise.
        #[arg(long, value_name = "URL")]
        api_url: Option<String>,
        /// Only poll these repositories (`owner/name`, repeatable).
        #[arg(long = "repo", value_name = "OWNER/NAME")]
        repos: Vec<String>,
    },
    /// Show the re-runs asked for on GitHub (the `Re-run` buttons of the app's checks) on
    /// some commits. Without webhooks lcr sees them by polling the app's check suite.
    Reruns {
        /// The App ID shown on the app's settings page.
        #[arg(long, env = "LCR_GITHUB_APP_ID")]
        app_id: u64,
        /// The app's private key (default: `~/.config/lcr/github-app.private-key.pem`).
        #[arg(long, env = "LCR_GITHUB_APP_KEY", value_name = "PATH")]
        key: Option<PathBuf>,
        /// GitHub API URL, for GitHub Enterprise.
        #[arg(long, value_name = "URL")]
        api_url: Option<String>,
        /// Repository (`owner/name`); default, the `origin` of the checkout in --workspace.
        #[arg(long, value_name = "OWNER/NAME")]
        repo: Option<String>,
        /// Commits to look at (full SHA, repeatable); default, HEAD of --workspace.
        #[arg(long = "commit", value_name = "SHA")]
        commits: Vec<String>,
        /// Checkout used for the defaults.
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Check { files } => check(&files),
        Command::Plan {
            file,
            event,
            git_ref,
            images,
        } => plan(&file, &event, &git_ref, &images),
        Command::Run {
            file,
            job,
            event,
            git_ref,
            images,
            workspace,
            bind,
            debug,
            max_jobs,
            inputs,
            secrets_file,
            no_history,
            state_db,
            no_dep_cache,
            dep_cache_max,
            actions_cache_max,
            checks,
            app_id,
            app_key,
        } => load(&file).and_then(|workflow| {
            run::run(
                &workflow,
                &run::RunArgs {
                    file,
                    job,
                    event,
                    git_ref,
                    images,
                    workspace,
                    bind,
                    debug,
                    inputs,
                    secrets_file,
                    max_jobs: max_jobs.map(usize::from),
                    dep_cache_max: (!no_dep_cache).then_some(dep_cache_max),
                    actions_cache_max,
                    checks: match (checks, app_id) {
                        (true, Some(app_id)) => Some(checks::CheckTarget {
                            app_id,
                            key: app_key.unwrap_or_else(github::default_key_path),
                        }),
                        _ => None,
                    },
                    history: match (no_history, state_db) {
                        (true, _) => None,
                        (false, Some(path)) => Some(run::HistoryTarget::Path(path)),
                        (false, None) => Some(run::HistoryTarget::Default),
                    },
                },
            )
        }),
        Command::Daemon {
            action:
                Some(DaemonCommand::Install {
                    config,
                    unit_dir,
                    force,
                }),
            ..
        } => daemon::unit::install(&daemon::unit::InstallArgs {
            config: config.unwrap_or_else(daemon::default_config_path),
            unit_dir,
            force,
        }),
        Command::Daemon {
            action: Some(DaemonCommand::Firewall { unit }),
            ..
        } => daemon::firewall::firewall_command(&daemon::firewall::FirewallArgs { unit }),
        Command::Daemon {
            action:
                Some(DaemonCommand::Notify {
                    run,
                    config,
                    state_db,
                    print,
                }),
            ..
        } => daemon::notify::notify_command(&daemon::notify::NotifyArgs {
            config: config.unwrap_or_else(daemon::default_config_path),
            run,
            state_db,
            print,
        }),
        Command::Daemon {
            action: None,
            config,
            once,
            dry_run,
        } => daemon::run(&daemon::DaemonArgs {
            config: config.unwrap_or_else(daemon::default_config_path),
            once,
            dry_run,
        }),
        Command::Status {
            run,
            repo,
            failed,
            limit,
            log,
            job,
            state_db,
        } => status::status(&status::StatusArgs {
            run,
            repository: repo,
            failed_only: failed,
            limit,
            log,
            job,
            state_db,
        }),
        Command::Github {
            command:
                GithubCommand::Check {
                    app_id,
                    key,
                    api_url,
                    repos,
                },
        } => github::check(&github::CheckArgs {
            app_id,
            key: key.unwrap_or_else(github::default_key_path),
            api_url,
            repos,
        }),
        Command::Github {
            command:
                GithubCommand::Reruns {
                    app_id,
                    key,
                    api_url,
                    repo,
                    commits,
                    workspace,
                },
        } => github::reruns(&github::RerunsArgs {
            app_id,
            key: key.unwrap_or_else(github::default_key_path),
            api_url,
            repo,
            commits,
            workspace,
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn load(file: &Path) -> Result<Workflow, String> {
    let source = std::fs::read_to_string(file)
        .map_err(|error| format!("{}: cannot read file: {error}", file.display()))?;
    let workflow =
        parse_workflow(&source).map_err(|error| format!("{}: {error}", file.display()))?;
    job_stages(&workflow).map_err(|error| format!("{}: {error}", file.display()))?;
    Ok(workflow)
}

fn check(files: &[PathBuf]) -> Result<(), String> {
    let mut failures = 0usize;
    for file in files {
        match load(file) {
            Ok(workflow) => {
                let name = workflow.name.as_deref().unwrap_or("(unnamed)");
                let steps: usize = workflow
                    .jobs
                    .values()
                    .map(|job| match &job.body {
                        JobBody::Steps(steps) => steps.len(),
                        JobBody::Reusable { .. } => 0,
                    })
                    .sum();
                println!(
                    "ok    {} — {name}: {}, {}",
                    file.display(),
                    plural(workflow.jobs.len(), "job"),
                    plural(steps, "step")
                );
            }
            Err(message) => {
                eprintln!("error {message}");
                failures += 1;
            }
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!(
            "{failures} of {} workflows have errors",
            files.len()
        ))
    }
}

fn plan(file: &Path, event: &str, git_ref: &str, images: &[String]) -> Result<(), String> {
    let mut image_map = ImageMap::github_hosted();
    for spec in images {
        image_map
            .apply_override(spec)
            .map_err(|error| format!("--image: {error}"))?;
    }
    let workflow = load(file)?;
    if workflow.on.get(event).is_none() {
        let events: Vec<&str> = workflow.on.events.keys().map(String::as_str).collect();
        println!(
            "note: `{event}` is not one of this workflow's triggers ({})",
            events.join(", ")
        );
    }
    let ref_name = git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(git_ref);
    let mut contexts = Contexts::new();
    contexts.insert(
        "github",
        ExprValue::from(serde_json::json!({
            "event_name": event,
            "ref": git_ref,
            "ref_name": ref_name,
            "event": {},
        })),
    );
    let plan = plan_workflow(&workflow, &contexts)
        .map_err(|error| format!("{}: {error}", file.display()))?;
    println!(
        "{}",
        workflow.name.as_deref().unwrap_or("(unnamed workflow)")
    );
    let mut unsupported = 0usize;
    for (index, stage) in plan.stages.iter().enumerate() {
        println!("stage {}", index + 1);
        for entry in stage {
            match entry {
                PlanEntry::Job(job) => {
                    let labels = job.runs_on.join(", ");
                    match image_map.resolve(&job.runs_on) {
                        Ok(image) => println!("  {}  [{labels}] on {image}", job.name),
                        Err(reason) => {
                            unsupported += 1;
                            println!("  {}  [{labels}] unsupported: {reason}", job.name);
                        }
                    }
                }
                PlanEntry::Deferred { job_id, reason } => {
                    println!("  {job_id}  (expanded later: {reason})");
                }
                PlanEntry::Reusable { job_id, uses } => println!("  {job_id}  (calls {uses})"),
            }
        }
    }
    let total = plan
        .jobs()
        .filter(|entry| matches!(entry, PlanEntry::Job(_)))
        .count();
    if unsupported == 0 {
        println!("{}", plural(total, "job"));
    } else {
        println!("{} ({unsupported} unsupported)", plural(total, "job"));
    }
    Ok(())
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        return format!("1 {noun}");
    }
    // Consonante + «y» hace «-ies» en inglés («repository» → «repositories»; «key» → «keys»).
    match noun.strip_suffix('y') {
        Some(stem) if !stem.ends_with(['a', 'e', 'i', 'o', 'u']) => format!("{count} {stem}ies"),
        _ => format!("{count} {noun}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::plural;

    #[test]
    fn plurals_read_as_english() {
        assert_eq!(plural(1, "repository"), "1 repository");
        assert_eq!(plural(34, "repository"), "34 repositories");
        assert_eq!(plural(2, "key"), "2 keys");
        assert_eq!(plural(0, "job"), "0 jobs");
    }
}

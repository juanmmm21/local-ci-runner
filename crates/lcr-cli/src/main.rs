use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use lcr_workflow::{JobBody, RunsOn, Workflow, parse_workflow};

/// Run GitHub Actions workflows on your own machine.
#[derive(Debug, Parser)]
#[command(name = "lcr", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Parse and validate workflow files, printing their jobs.
    Check {
        /// Workflow files to check.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Check { files } => check(&files),
    }
}

fn check(files: &[PathBuf]) -> ExitCode {
    let mut failures = 0usize;
    for file in files {
        let source = match std::fs::read_to_string(file) {
            Ok(source) => source,
            Err(error) => {
                eprintln!("{}: cannot read file: {error}", file.display());
                failures += 1;
                continue;
            }
        };
        match parse_workflow(&source) {
            Ok(workflow) => print_summary(file, &workflow),
            Err(error) => {
                eprintln!("{}: {error}", file.display());
                failures += 1;
            }
        }
    }
    if failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_summary(file: &std::path::Path, workflow: &Workflow) {
    let name = workflow.name.as_deref().unwrap_or("(unnamed)");
    let events: Vec<&str> = workflow.on.events.keys().map(String::as_str).collect();
    println!(
        "{}: ok — {name} [on: {}]",
        file.display(),
        events.join(", ")
    );
    for job in workflow.jobs.values() {
        let target = match &job.runs_on {
            RunsOn::Labels(labels) => labels.join(", "),
            RunsOn::Expr(expr) => expr.clone(),
            RunsOn::Group { group, labels } => {
                format!(
                    "group {} {}",
                    group.as_deref().unwrap_or("-"),
                    labels.join(", ")
                )
            }
        };
        let detail = match &job.body {
            JobBody::Steps(steps) => format!("{} steps", steps.len()),
            JobBody::Reusable { uses, .. } => format!("calls {uses}"),
        };
        let needs = if job.needs.is_empty() {
            String::new()
        } else {
            format!(", needs {}", job.needs.join(", "))
        };
        println!("  {} ({target}): {detail}{needs}", job.id);
    }
}

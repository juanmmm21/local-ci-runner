//! `lcr run --checks`: publica cada job como check run de la GitHub App en el commit que se
//! prueba (ADR 0014). Un fallo al hablar con GitHub se avisa y nunca para la ejecución.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use lcr_exec::{
    Annotation, AnnotationLevel, JobConclusion, JobEvent, JobResult, LogEntry, RunInfo,
    StepConclusion,
};
use lcr_github::{
    AppCredentials, CheckAnnotation, CheckAnnotationLevel, CheckConclusion, CheckOutput,
    CheckRunRef, DEFAULT_API_URL, GithubApp, InstallationTokens, LcrJobRef, NewCheckRun,
    StepAnnotation, log_text,
};
use lcr_queue::UnitId;

/// La App con la que se publican los checks.
#[derive(Debug, Clone)]
pub struct CheckTarget {
    pub app_id: String,
    pub key: PathBuf,
}

pub struct CheckReporter {
    app: Arc<GithubApp>,
    tokens: Arc<InstallationTokens>,
    installation_id: u64,
    owner: String,
    repo: String,
    head_sha: String,
    workflow_path: String,
    run_id: u64,
    checks: Mutex<HashMap<UnitId, CheckRunRef>>,
}

/// Dónde se cuelgan los checks: el commit de un repo y la instalación de la App que escribe.
pub struct CheckSite {
    pub app: Arc<GithubApp>,
    pub tokens: Arc<InstallationTokens>,
    pub installation_id: u64,
    pub owner: String,
    pub repo: String,
    /// En un pull request, la punta de su rama: ahí es donde GitHub enseña los checks.
    pub head_sha: String,
}

/// Lo que va saliendo de un job, para su check.
#[derive(Debug, Default)]
pub struct JobLog {
    lines: Vec<String>,
    annotations: Vec<(CheckAnnotationLevel, StepAnnotation)>,
}

impl JobLog {
    /// Una nota del runner que no sale de `run_job` (permisos rebajados del token...).
    pub fn note(&mut self, text: &str) {
        self.lines.push(format!("[lcr] {text}"));
    }

    pub fn record(&mut self, event: &JobEvent<'_>) {
        match event {
            JobEvent::StepStarted { name, .. } => self.lines.push(format!("── {name}")),
            JobEvent::StepLog { entry, .. } | JobEvent::JobLog(entry) => self.entry(entry),
            JobEvent::StepFinished(step) => {
                self.lines
                    .push(format!("   {} {}", step.conclusion.as_str(), step.name))
            }
        }
    }

    fn entry(&mut self, entry: &LogEntry) {
        match entry {
            LogEntry::Output(line) => self.lines.push(line.text.clone()),
            LogEntry::GroupStart(title) => self.lines.push(format!("▸ {title}")),
            LogEntry::GroupEnd | LogEntry::Debug(_) => {}
            LogEntry::Runner(text) => self.lines.push(format!("[lcr] {text}")),
            LogEntry::Annotation(annotation) => {
                self.lines.push(format!(
                    "{}: {}",
                    annotation.level.as_str(),
                    annotation.message
                ));
                self.annotations
                    .push((check_level(annotation.level), step_annotation(annotation)));
            }
        }
    }
}

fn check_level(level: AnnotationLevel) -> CheckAnnotationLevel {
    match level {
        AnnotationLevel::Error => CheckAnnotationLevel::Failure,
        AnnotationLevel::Warning => CheckAnnotationLevel::Warning,
        AnnotationLevel::Notice => CheckAnnotationLevel::Notice,
    }
}

fn step_annotation(annotation: &Annotation) -> StepAnnotation {
    StepAnnotation {
        message: annotation.message.clone(),
        title: annotation.title.clone(),
        file: annotation.file.clone(),
        line: annotation.line,
        end_line: annotation.end_line,
        column: annotation.column,
        end_column: annotation.end_column,
    }
}

pub fn check_conclusion(conclusion: JobConclusion) -> CheckConclusion {
    match conclusion {
        JobConclusion::Success => CheckConclusion::Success,
        JobConclusion::Failure => CheckConclusion::Failure,
        JobConclusion::Cancelled => CheckConclusion::Cancelled,
        JobConclusion::TimedOut => CheckConclusion::TimedOut,
        JobConclusion::Skipped => CheckConclusion::Skipped,
    }
}

/// La salida del check de un job que corrió. Lo no soportado se cuenta en el resumen con su
/// motivo: nunca queda escondido detrás de un verde.
pub fn job_output(result: &JobResult, log: &JobLog, workflow_path: &str) -> CheckOutput {
    let ran: Vec<_> = result
        .steps
        .iter()
        .filter(|step| step.conclusion != StepConclusion::Skipped)
        .collect();
    let failed = result
        .steps
        .iter()
        .find(|step| step.outcome == StepConclusion::Failure);
    let title = match (result.conclusion, failed) {
        (JobConclusion::Success, Some(step)) => {
            format!("Passed; `{}` failed but may continue on error", step.name)
        }
        (JobConclusion::Success, None) => format!("All {} steps passed", ran.len()),
        (JobConclusion::Failure, Some(step)) => format!("Failed at `{}`", step.name),
        (JobConclusion::Failure, None) => "Failed".to_owned(),
        (JobConclusion::Cancelled, _) => "Cancelled".to_owned(),
        (JobConclusion::TimedOut, _) => "Timed out".to_owned(),
        (JobConclusion::Skipped, _) => "Skipped".to_owned(),
    };
    let mut summary =
        String::from("Run by [local-ci-runner](https://github.com/juanmmm21/local-ci-runner).\n\n");
    for step in &result.steps {
        let mark = match step.conclusion {
            StepConclusion::Success if step.outcome == StepConclusion::Failure => "⚠️",
            StepConclusion::Success => "✅",
            StepConclusion::Failure => "❌",
            StepConclusion::Cancelled => "🚫",
            StepConclusion::Skipped => "⏭️",
        };
        summary.push_str(&format!("- {mark} {}", step.name));
        if let Some(reason) = &step.unsupported {
            summary.push_str(&format!(" — **not supported by lcr:** {reason}"));
        }
        summary.push('\n');
    }
    for message in &result.messages {
        let text = match message {
            LogEntry::Runner(text) => text.clone(),
            LogEntry::Annotation(annotation) => annotation.message.clone(),
            _ => continue,
        };
        summary.push_str(&format!("\n> {text}\n"));
    }
    for step in &result.steps {
        if let Some(step_summary) = step
            .summary
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            summary.push_str(&format!("\n---\n\n{step_summary}\n"));
        }
    }
    CheckOutput {
        title,
        summary,
        text: Some(log_text(&log.lines)),
        annotations: log
            .annotations
            .iter()
            .map(|(level, annotation)| {
                CheckAnnotation::from_step(annotation, *level, workflow_path)
            })
            .collect(),
    }
}

/// El check de un job que no llegó a correr (no soportado, `if:` falso, cancelado en cola).
pub fn not_run_output(conclusion: JobConclusion, reason: &str) -> CheckOutput {
    let title = match conclusion {
        JobConclusion::Skipped => "Skipped",
        JobConclusion::Cancelled => "Cancelled before it started",
        _ if reason.starts_with("unsupported: ") => "Not supported by lcr",
        _ => "Could not run",
    };
    CheckOutput {
        title: title.to_owned(),
        summary: format!(
            "Run by [local-ci-runner](https://github.com/juanmmm21/local-ci-runner).\n\n{}",
            reason.strip_prefix("unsupported: ").unwrap_or(reason)
        ),
        text: None,
        annotations: Vec::new(),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Los checks se cuelgan de un commit: con cambios sin guardar, lo probado no sería ese commit.
fn ensure_clean(workspace: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .map_err(|error| format!("--checks: cannot run git: {error}"))?;
    if !output.status.success() {
        return Err("--checks needs a git checkout".to_owned());
    }
    if !output.stdout.is_empty() {
        return Err(
            "--checks reports on a commit, and this checkout has uncommitted changes: commit them (and push) or run without --checks"
                .to_owned(),
        );
    }
    Ok(())
}

impl CheckReporter {
    pub async fn connect(
        target: &CheckTarget,
        run: &RunInfo,
        workspace: &Path,
        workflow_file: &Path,
    ) -> Result<Self, String> {
        ensure_clean(workspace)?;
        let (owner, repo) = run
            .repository
            .split_once('/')
            .ok_or_else(|| format!("--checks: `{}` is not owner/repo", run.repository))?;
        let pem = std::fs::read(&target.key).map_err(|error| {
            format!(
                "{}: cannot read the app's private key: {error}",
                target.key.display()
            )
        })?;
        let credentials =
            AppCredentials::from_pem(&target.app_id, &pem).map_err(|error| error.to_string())?;
        let app = Arc::new(
            GithubApp::new(credentials, DEFAULT_API_URL).map_err(|error| error.to_string())?,
        );
        let installation = app
            .repo_installation(owner, repo)
            .await
            .map_err(|error| format!("--checks: {error}"))?;
        let workflow_path = workflow_file
            .strip_prefix(workspace)
            .unwrap_or(workflow_file)
            .to_string_lossy()
            .trim_start_matches("./")
            .to_owned();
        let tokens = Arc::new(InstallationTokens::new(app.clone()));
        Ok(Self::new(
            CheckSite {
                app,
                tokens,
                installation_id: installation.id,
                owner: owner.to_owned(),
                repo: repo.to_owned(),
                head_sha: run.sha.clone(),
            },
            workflow_path,
            run.run_id,
        ))
    }

    /// Para el demonio, que ya tiene la App y su instalación y no corre sobre un checkout.
    pub fn new(site: CheckSite, workflow_path: String, run_id: u64) -> Self {
        Self {
            app: site.app,
            tokens: site.tokens,
            installation_id: site.installation_id,
            owner: site.owner,
            repo: site.repo,
            head_sha: site.head_sha,
            workflow_path,
            run_id,
            checks: Mutex::new(HashMap::new()),
        }
    }

    pub fn commit_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/commit/{}",
            self.owner, self.repo, self.head_sha
        )
    }

    fn known(&self, unit: UnitId) -> Option<CheckRunRef> {
        self.checks.lock().ok()?.get(&unit).cloned()
    }

    /// Crea el check en cola, si no existe ya.
    pub async fn queued(&self, unit: UnitId, name: &str) -> Option<CheckRunRef> {
        if let Some(check) = self.known(unit) {
            return Some(check);
        }
        let new = NewCheckRun {
            name: name.to_owned(),
            head_sha: self.head_sha.clone(),
            external_id: LcrJobRef {
                run_id: self.run_id,
                unit: unit.0,
            }
            .external_id(),
        };
        let created = match self.tokens.token(self.installation_id).await {
            Ok(token) => {
                self.app
                    .create_check_run(&token, &self.owner, &self.repo, &new)
                    .await
            }
            Err(error) => Err(error),
        };
        match created {
            Ok(check) => {
                if let Ok(mut checks) = self.checks.lock() {
                    checks.insert(unit, check.clone());
                }
                Some(check)
            }
            Err(error) => {
                eprintln!("warning: could not create the check for `{name}`: {error}");
                None
            }
        }
    }

    pub async fn started(&self, unit: UnitId, name: &str) {
        let Some(check) = self.queued(unit, name).await else {
            return;
        };
        let result = match self.tokens.token(self.installation_id).await {
            Ok(token) => self.app.start_check_run(&token, &check, now()).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!("warning: could not mark the check of `{name}` in progress: {error}");
        }
    }

    pub async fn completed(
        &self,
        unit: UnitId,
        name: &str,
        conclusion: CheckConclusion,
        output: &CheckOutput,
    ) {
        let Some(check) = self.queued(unit, name).await else {
            return;
        };
        let result = match self.tokens.token(self.installation_id).await {
            Ok(token) => {
                self.app
                    .complete_check_run(&token, &check, conclusion, now(), output)
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!("warning: could not complete the check of `{name}`: {error}");
        }
    }

    pub fn workflow_path(&self) -> &str {
        &self.workflow_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use lcr_exec::{StepPhase, StepResult};

    fn step(name: &str, outcome: StepConclusion, conclusion: StepConclusion) -> StepResult {
        StepResult {
            index: 0,
            phase: StepPhase::Main,
            name: name.to_owned(),
            outcome,
            conclusion,
            exit_code: None,
            log: Vec::new(),
            summary: None,
            unsupported: None,
        }
    }

    fn result(conclusion: JobConclusion, steps: Vec<StepResult>) -> JobResult {
        JobResult {
            conclusion,
            steps,
            outputs: IndexMap::new(),
            continue_on_error: false,
            messages: Vec::new(),
        }
    }

    #[test]
    fn a_failed_job_names_its_step_and_keeps_the_unsupported_reason() {
        let mut unsupported = step(
            "Run PyO3/maturin-action@v1",
            StepConclusion::Failure,
            StepConclusion::Failure,
        );
        unsupported.unsupported = Some("needs Docker inside the job".to_owned());
        let job = result(
            JobConclusion::Failure,
            vec![
                step(
                    "Run actions/checkout@v4",
                    StepConclusion::Success,
                    StepConclusion::Success,
                ),
                unsupported,
                step("Upload", StepConclusion::Skipped, StepConclusion::Skipped),
            ],
        );
        let mut log = JobLog::default();
        log.record(&JobEvent::JobLog(&LogEntry::Annotation(
            Annotation::runner(AnnotationLevel::Error, "the step needs a Docker daemon"),
        )));
        let output = job_output(&job, &log, ".github/workflows/ci.yml");
        assert_eq!(output.title, "Failed at `Run PyO3/maturin-action@v1`");
        assert!(output.summary.contains("- ❌ Run PyO3/maturin-action@v1 — **not supported by lcr:** needs Docker inside the job"));
        assert!(output.summary.contains("- ⏭️ Upload"));
        assert_eq!(output.annotations.len(), 1);
        assert_eq!(output.annotations[0].path, ".github/workflows/ci.yml");
        assert_eq!(
            output.annotations[0].annotation_level,
            CheckAnnotationLevel::Failure
        );
        assert!(
            output
                .text
                .unwrap_or_default()
                .contains("error: the step needs a Docker daemon")
        );
    }

    #[test]
    fn a_passing_job_counts_the_steps_that_ran() {
        let job = result(
            JobConclusion::Success,
            vec![
                step("a", StepConclusion::Success, StepConclusion::Success),
                step("b", StepConclusion::Failure, StepConclusion::Success),
                step("c", StepConclusion::Skipped, StepConclusion::Skipped),
            ],
        );
        let output = job_output(&job, &JobLog::default(), "ci.yml");
        assert_eq!(output.title, "Passed; `b` failed but may continue on error");
        assert!(output.summary.contains("- ⚠️ b"));
    }

    #[test]
    fn jobs_that_never_ran_say_why() {
        let output = not_run_output(
            JobConclusion::Failure,
            "unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware",
        );
        assert_eq!(output.title, "Not supported by lcr");
        assert!(
            output
                .summary
                .ends_with("`macos-14` needs a macOS runner, which only runs on Apple hardware")
        );
        assert_eq!(
            check_conclusion(JobConclusion::Failure),
            CheckConclusion::Failure
        );
        assert_eq!(
            not_run_output(JobConclusion::Skipped, "if: false").title,
            "Skipped"
        );
    }
}

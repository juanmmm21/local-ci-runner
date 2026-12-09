//! Aviso de una ejecución fallida del demonio (ADR 0023): al acabar mal, `lcr daemon` lanza la
//! orden de `[notify]` y le pasa por la entrada estándar un JSON con qué falló y dónde. Qué se
//! hace con él (Telegram, correo, un fichero) es cosa de esa orden: lcr no sabe de ninguno.
//!
//! El aviso sale del historial, así que lleva lo mismo que `lcr status N`: los jobs que tiraron
//! la ejecución, su paso roto y sus errores. El log viene ya enmascarado de `lcr-exec`, así que
//! ningún secreto llega a la orden.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lcr_exec::{JobConclusion, StepConclusion};
use lcr_queue::{RunId, Store};
use serde::Serialize;

use crate::daemon::rerun::RunSeed;
use crate::status::{Origin, RunDetail, is_failure, load_detail, short_ref};

/// Versión del formato del JSON: sube si cambia algo que rompa a quien lo lee.
pub const NOTICE_VERSION: u32 = 1;
pub const DEFAULT_NOTIFY_TIMEOUT_SECS: u64 = 30;
/// Un aviso es para el móvil: lo justo para saber qué mirar, el resto en `lcr status`.
const MAX_ERRORS_PER_JOB: usize = 5;
const MAX_ERROR_CHARS: usize = 300;
/// Lo que se guarda de la salida de error de la orden para decir por qué falló.
const MAX_STDERR_CHARS: usize = 500;

/// La orden que recibe los avisos, sin shell: el primer elemento es el programa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyConfig {
    pub command: Vec<String>,
    pub timeout: Duration,
}

/// Lo que llega a la orden, en JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailureNotice {
    pub version: u32,
    /// Siempre `run_failed` por ahora; el campo deja sitio a otros avisos.
    pub event: &'static str,
    pub run: i64,
    pub repository: String,
    pub workflow: String,
    pub workflow_path: String,
    pub event_name: String,
    pub git_ref: String,
    /// La rama o el tag, o `#N` en un pull request.
    pub branch: String,
    pub sha: String,
    /// `failure` o `timed_out`.
    pub conclusion: &'static str,
    /// Intento del demonio (sube con cada «Re-run»); `None` si no se sabe.
    pub attempt: Option<u32>,
    pub from_fork: bool,
    /// Los checks del commit en GitHub (en un pull request, de la punta de su rama).
    pub checks_url: String,
    /// Por qué no llegó a correr ningún job (un workflow que no se puede planificar).
    pub reason: Option<String>,
    /// Los jobs que tiraron la ejecución (los fallos permitidos no cuentan).
    pub jobs: Vec<FailedJob>,
    pub status_command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedJob {
    pub name: String,
    pub conclusion: &'static str,
    /// El primer paso que falló, si fue un paso.
    pub step: Option<String>,
    /// Errores de ese paso y del job entero (no soportado, Docker...), recortados.
    pub errors: Vec<String>,
}

/// Si una conclusión merece aviso: los fallos de verdad, no las cancelaciones ni los saltos.
pub fn should_notify(conclusion: JobConclusion) -> bool {
    matches!(conclusion, JobConclusion::Failure | JobConclusion::TimedOut)
}

/// El aviso de una ejecución leída del historial. `check_sha` es donde van los checks (la
/// semilla lo sabe); `reason`, por qué no corrió nada si no se pudo planificar.
pub fn build_notice(
    detail: &RunDetail,
    check_sha: Option<&str>,
    reason: Option<&str>,
) -> FailureNotice {
    let run = &detail.run;
    let jobs: Vec<FailedJob> = detail
        .jobs
        .iter()
        .filter(|job| is_failure(job.job.conclusion) && !job.job.continue_on_error)
        .map(|job| {
            let failed = job
                .steps
                .iter()
                .find(|step| step.step.conclusion == Some(StepConclusion::Failure));
            let mut errors: Vec<String> = Vec::new();
            if let Some(step) = failed {
                if let Some(reason) = &step.step.unsupported {
                    errors.push(format!("unsupported: {reason}"));
                }
                errors.extend(step.errors.iter().cloned());
            }
            errors.extend(job.errors.iter().cloned());
            errors.dedup();
            FailedJob {
                name: job.job.name.clone(),
                conclusion: conclusion_str(job.job.conclusion),
                step: failed.map(|step| step.step.name.clone()),
                errors: errors
                    .into_iter()
                    .take(MAX_ERRORS_PER_JOB)
                    .map(|error| clip(&error, MAX_ERROR_CHARS))
                    .collect(),
            }
        })
        .collect();
    // Sin jobs que lo expliquen, la ejecución falló entera (no se pudo planificar).
    let conclusion = match (reason, run.conclusion) {
        (Some(_), _) => "failure",
        (None, conclusion) => conclusion_str(conclusion),
    };
    let (attempt, from_fork) = match detail.origin {
        Origin::Daemon { attempt, from_fork } => (Some(attempt), from_fork),
        Origin::Manual | Origin::Unknown => (None, false),
    };
    let check_sha = check_sha.unwrap_or(&run.sha);
    FailureNotice {
        version: NOTICE_VERSION,
        event: "run_failed",
        run: run.id.0,
        repository: run.repository.clone(),
        workflow: run.workflow_name.clone(),
        workflow_path: run.workflow_path.clone(),
        event_name: run.event.clone(),
        git_ref: run.git_ref.clone(),
        branch: short_ref(&run.git_ref),
        sha: run.sha.clone(),
        conclusion,
        attempt,
        from_fork,
        checks_url: format!(
            "https://github.com/{}/commit/{check_sha}/checks",
            run.repository
        ),
        reason: reason.map(|reason| clip(reason, MAX_ERROR_CHARS)),
        jobs,
        status_command: format!("lcr status {}", run.id),
    }
}

/// Lee la ejecución del historial y monta su aviso.
pub fn notice_from_history(
    db_path: &Path,
    run: RunId,
    reason: Option<&str>,
) -> Result<FailureNotice, String> {
    let store = Store::open_read_only(db_path).map_err(|problem| problem.to_string())?;
    let detail = load_detail(&store, run, db_path)?;
    let check_sha = store
        .run_seed(run)
        .ok()
        .flatten()
        .and_then(|text| RunSeed::parse(&text).ok())
        .map(|seed| seed.check_sha);
    Ok(build_notice(&detail, check_sha.as_deref(), reason))
}

/// Lanza la orden con el aviso por la entrada estándar y espera a que acabe, como mucho
/// `timeout`; si se pasa, se mata. Bloquea: en el demonio va en un hilo aparte.
pub fn send(config: &NotifyConfig, notice: &FailureNotice) -> Result<(), String> {
    let (program, args) = config
        .command
        .split_first()
        .ok_or("the notify command is empty")?;
    let payload = serde_json::to_vec(notice)
        .map_err(|problem| format!("cannot write the notice: {problem}"))?;
    let mut child = Command::new(program)
        .args(args)
        .env("LCR_NOTICE_EVENT", notice.event)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|problem| format!("cannot start `{program}`: {problem}"))?;
    // La salida de error se lee mientras corre: si llenara la tubería, la orden se quedaría
    // parada esperando y acabaría por tiempo.
    let stderr_reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });
    if let Some(mut stdin) = child.stdin.take() {
        // Una orden que no lee la entrada la cierra pronto: no es un error del aviso.
        if let Err(problem) = stdin.write_all(&payload)
            && problem.kind() != std::io::ErrorKind::BrokenPipe
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("cannot pass the notice to `{program}`: {problem}"));
        }
    }
    let deadline = Instant::now() + config.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "`{program}` did not finish in {} s and was stopped",
                    config.timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(problem) => return Err(format!("cannot wait for `{program}`: {problem}")),
        }
    };
    if status.success() {
        return Ok(());
    }
    let stderr = stderr_reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    let stderr = stderr.trim();
    let tail: String = {
        let chars: Vec<char> = stderr.chars().collect();
        let start = chars.len().saturating_sub(MAX_STDERR_CHARS);
        chars.get(start..).unwrap_or_default().iter().collect()
    };
    if tail.is_empty() {
        Err(format!("`{program}` failed ({status})"))
    } else {
        Err(format!("`{program}` failed ({status}): {tail}"))
    }
}

/// `lcr daemon notify`: el aviso de una ejecución guardada, para probar la orden de
/// `[notify]` sin esperar a que algo falle, o para ver el JSON que recibe.
pub struct NotifyArgs {
    pub config: std::path::PathBuf,
    pub run: i64,
    pub state_db: Option<std::path::PathBuf>,
    pub print: bool,
}

pub fn notify_command(args: &NotifyArgs) -> Result<(), String> {
    let config =
        crate::daemon::DaemonConfig::load(&args.config, crate::github::default_key_path())?;
    let db_path = args
        .state_db
        .clone()
        .or_else(|| config.state_db.clone())
        .or_else(lcr_queue::default_path)
        .ok_or("cannot find the history: set HOME, state-db or --state-db")?;
    let run = RunId(args.run);
    let notice = notice_from_history(&db_path, run, None)?;
    if args.print {
        let text = serde_json::to_string_pretty(&notice)
            .map_err(|problem| format!("cannot write the notice: {problem}"))?;
        println!("{text}");
        return Ok(());
    }
    let notify = config.notify.as_ref().ok_or_else(|| {
        format!(
            "{}: no [notify] command to send it to (use --print to see the notice)",
            args.config.display()
        )
    })?;
    // Solo se avisa de fallos: mandar un «run_failed» de una ejecución buena engañaría a quien
    // lo recibe.
    if notice.conclusion != "failure" && notice.conclusion != "timed_out" {
        return Err(format!(
            "run {run} did not fail ({}); nothing to notify (use --print to see the notice)",
            notice.conclusion
        ));
    }
    send(notify, &notice)?;
    println!(
        "sent the notice of run {run} to `{}`",
        notify.command.join(" ")
    );
    Ok(())
}

fn conclusion_str(conclusion: Option<JobConclusion>) -> &'static str {
    conclusion.map_or("unknown", JobConclusion::as_str)
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
#[path = "notify_tests.rs"]
mod tests;

//! `lcr status`: el historial de la base de datos de estado en la terminal. Lista las últimas
//! ejecuciones (de `lcr run` y del demonio) o enseña una con sus jobs, sus pasos y, si se pide,
//! su log, sin ir al journal de systemd.
//!
//! Solo lee: abre la base de datos en modo de solo lectura para no poder estorbar al demonio que
//! la está escribiendo. Lo que se pinta lo hacen funciones puras que reciben la hora, para
//! poder probarlas.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lcr_exec::{AnnotationLevel, JobConclusion, LogEntry, StepConclusion};
use lcr_queue::{
    RunId, RunQuery, RunTally, Status, Store, StoredJob, StoredLogLine, StoredRun, StoredStep,
    default_path,
};

use crate::daemon::rerun::RunSeed;

/// Las conclusiones de las últimas 24 horas que salen en la cabecera.
const TALLY_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct StatusArgs {
    pub run: Option<i64>,
    pub repository: Option<String>,
    pub failed_only: bool,
    pub limit: u32,
    pub log: bool,
    pub job: Option<String>,
    pub state_db: Option<PathBuf>,
}

pub fn status(args: &StatusArgs) -> Result<(), String> {
    let path = match args.state_db.clone().or_else(default_path) {
        Some(path) => path,
        None => return Err("cannot find the history: set HOME or use --state-db".to_owned()),
    };
    if !path.exists() {
        println!(
            "no history yet: {} does not exist (lcr run and lcr daemon create it)",
            path.display()
        );
        return Ok(());
    }
    let store = Store::open_read_only(&path).map_err(|error| error.to_string())?;
    let style = Style::detect();
    let now = now_ms();
    let text = match args.run {
        None => {
            let query = RunQuery {
                repository: args.repository.clone(),
                failed_only: args.failed_only,
                limit: args.limit,
            };
            let rows = load_rows(&store, &query).map_err(|error| error.to_string())?;
            let tally = store
                .run_tally(now - TALLY_WINDOW_MS)
                .map_err(|error| error.to_string())?;
            render_list(&rows, &tally, &query, now, style)
        }
        Some(id) => {
            let detail = load_detail(&store, RunId(id), &path)?;
            let jobs = select_jobs(&detail.jobs, args.job.as_deref())?;
            if args.log {
                let mut text = String::new();
                for job in pick_logs(&jobs) {
                    let lines = store
                        .job_log(job.job.id)
                        .map_err(|error| error.to_string())?;
                    text.push_str(&render_log(job, &lines, style));
                }
                text
            } else {
                render_run(&detail, &jobs, now, style)
            }
        }
    };
    print!("{text}");
    Ok(())
}

/// Una fila de la lista: la ejecución y, si falló, qué jobs la tiraron.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub run: StoredRun,
    pub failed_jobs: Vec<String>,
}

/// Quién lanzó una ejecución.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// El demonio, con su semilla de re-run (ADR 0018).
    Daemon { attempt: u32, from_fork: bool },
    /// `lcr run` a mano (no guarda semilla).
    Manual,
    /// Hay semilla pero no se puede leer: se calla en vez de adivinar.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunDetail {
    pub run: StoredRun,
    pub origin: Origin,
    pub jobs: Vec<JobDetail>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobDetail {
    pub job: StoredJob,
    pub steps: Vec<StepDetail>,
    /// Anotaciones de error del job entero (no de un paso), ya con su texto.
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StepDetail {
    pub step: StoredStep,
    pub errors: Vec<String>,
}

fn load_rows(store: &Store, query: &RunQuery) -> Result<Vec<RunRow>, lcr_queue::QueueError> {
    let mut rows = Vec::new();
    for run in store.runs(query)? {
        let failed_jobs = if is_failure(run.conclusion) {
            store
                .jobs(run.id)?
                .into_iter()
                .filter(|job| is_failure(job.conclusion) && !job.continue_on_error)
                .map(|job| job.name)
                .collect()
        } else {
            Vec::new()
        };
        rows.push(RunRow { run, failed_jobs });
    }
    Ok(rows)
}

pub fn load_detail(store: &Store, id: RunId, path: &Path) -> Result<RunDetail, String> {
    let error = |error: lcr_queue::QueueError| error.to_string();
    let run = store
        .run(id)
        .map_err(error)?
        .ok_or_else(|| format!("run {id} is not in the history ({})", path.display()))?;
    // Un esquema viejo sin la tabla de semillas no debe impedir ver la ejecución.
    let origin = match store.run_seed(id) {
        Ok(Some(text)) => match RunSeed::parse(&text) {
            Ok(seed) => Origin::Daemon {
                attempt: seed.run_attempt,
                from_fork: seed.from_fork,
            },
            Err(_) => Origin::Unknown,
        },
        Ok(None) => Origin::Manual,
        Err(_) => Origin::Unknown,
    };
    let mut jobs = Vec::new();
    for job in store.jobs(id).map_err(error)? {
        let steps = store.steps(job.id).map_err(error)?;
        // El log solo hace falta para las anotaciones de error de lo que no acabó bien.
        let lines =
            if is_failure(job.conclusion) || job.conclusion == Some(JobConclusion::Cancelled) {
                store.job_log(job.id).map_err(error)?
            } else {
                Vec::new()
            };
        jobs.push(job_detail(job, steps, &lines));
    }
    Ok(RunDetail { run, origin, jobs })
}

fn job_detail(job: StoredJob, steps: Vec<StoredStep>, lines: &[StoredLogLine]) -> JobDetail {
    let errors_of = |step: Option<lcr_queue::StepId>| -> Vec<String> {
        lines
            .iter()
            .filter(|line| line.step == step)
            .filter_map(|line| match &line.entry {
                LogEntry::Annotation(annotation) if annotation.level == AnnotationLevel::Error => {
                    Some(annotation_text(annotation))
                }
                _ => None,
            })
            .collect()
    };
    let steps = steps
        .into_iter()
        .map(|step| StepDetail {
            errors: errors_of(Some(step.id)),
            step,
        })
        .collect();
    JobDetail {
        errors: errors_of(None),
        steps,
        job,
    }
}

/// Los jobs que pide `--job` (por nombre del check o por clave en `jobs:`; con matriz, la
/// clave da todas sus combinaciones), o todos.
pub fn select_jobs<'a>(
    jobs: &'a [JobDetail],
    wanted: Option<&str>,
) -> Result<Vec<&'a JobDetail>, String> {
    let Some(wanted) = wanted else {
        return Ok(jobs.iter().collect());
    };
    let by_name: Vec<&JobDetail> = jobs.iter().filter(|job| job.job.name == wanted).collect();
    if !by_name.is_empty() {
        return Ok(by_name);
    }
    let by_key: Vec<&JobDetail> = jobs
        .iter()
        .filter(|job| job.job.job_key == wanted)
        .collect();
    if !by_key.is_empty() {
        return Ok(by_key);
    }
    let names: Vec<&str> = jobs.iter().map(|job| job.job.name.as_str()).collect();
    Err(format!(
        "this run has no job {wanted:?}; its jobs are: {}",
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    ))
}

/// De qué jobs se enseña el log: de los que fallaron si los hay, y si no, de todos.
pub fn pick_logs<'a>(jobs: &[&'a JobDetail]) -> Vec<&'a JobDetail> {
    let failed: Vec<&JobDetail> = jobs
        .iter()
        .copied()
        .filter(|job| is_failure(job.job.conclusion))
        .collect();
    if failed.is_empty() {
        jobs.to_vec()
    } else {
        failed
    }
}

pub fn render_list(
    rows: &[RunRow],
    tally: &RunTally,
    query: &RunQuery,
    now: i64,
    style: Style,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", tally_line(tally, style));
    if rows.is_empty() {
        let what = match (&query.repository, query.failed_only) {
            (Some(repo), true) => format!("no failed runs of {repo}"),
            (Some(repo), false) => format!("no runs of {repo}"),
            (None, true) => "no failed runs".to_owned(),
            (None, false) => "no runs yet".to_owned(),
        };
        let _ = writeln!(out, "{what}");
        return out;
    }
    let mut table = vec![
        [
            "run",
            "result",
            "repository",
            "workflow",
            "event",
            "ref",
            "commit",
            "took",
            "started",
        ]
        .map(|title| Cell::plain(title).paint(Paint::Dim, style))
        .to_vec(),
    ];
    for row in rows {
        let run = &row.run;
        let mut cells = vec![
            Cell::plain(&format!("#{}", run.id)),
            result_cell(run.status, run.conclusion, style),
            Cell::plain(&run.repository),
            Cell::plain(&run.workflow_name),
            Cell::plain(&run.event),
            Cell::plain(&short_ref(&run.git_ref)),
            Cell::plain(short_sha(&run.sha)),
            Cell::plain(&took(run.started_at, run.completed_at, run.status, now)),
            Cell::plain(&ago(run.created_at, now)),
        ];
        if !row.failed_jobs.is_empty() {
            cells.push(
                Cell::plain(&format!("✗ {}", row.failed_jobs.join(", "))).paint(Paint::Red, style),
            );
        }
        table.push(cells);
    }
    out.push_str(&render_table(&table));
    out
}

fn tally_line(tally: &RunTally, style: Style) -> String {
    let now = if tally.queued + tally.in_progress == 0 {
        "nothing running".to_owned()
    } else {
        format!("{} running, {} queued", tally.in_progress, tally.queued)
    };
    let recent = if tally.completed.is_empty() {
        "no runs in the last 24 h".to_owned()
    } else {
        let parts: Vec<String> = tally
            .completed
            .iter()
            .map(|(conclusion, count)| {
                Cell::plain(&format!("{count} {}", conclusion_word(*conclusion)))
                    .paint(conclusion_paint(*conclusion), style)
                    .text
            })
            .collect();
        format!("last 24 h: {}", parts.join(" · "))
    };
    format!("{now} · {recent}")
}

pub fn render_run(detail: &RunDetail, jobs: &[&JobDetail], now: i64, style: Style) -> String {
    let run = &detail.run;
    let mut out = String::new();
    let result = result_cell(run.status, run.conclusion, style);
    let _ = writeln!(out, "run #{}  {}", run.id, result.text);
    let mut fields: Vec<(&str, String)> = vec![
        ("repository", run.repository.clone()),
        (
            "workflow",
            format!("{}  ({})", run.workflow_name, run.workflow_path),
        ),
        ("event", format!("{} on {}", run.event, run.git_ref)),
        ("commit", run.sha.clone()),
    ];
    match detail.origin {
        Origin::Daemon { attempt, from_fork } => {
            let mut text = format!("lcr daemon, attempt {attempt}");
            if from_fork {
                text.push_str(", pull request from a fork (read-only token, no secrets)");
            }
            fields.push(("started by", text));
        }
        Origin::Manual => fields.push(("started by", "lcr run".to_owned())),
        Origin::Unknown => {}
    }
    fields.push((
        "queued",
        format!(
            "{} ({})",
            utc_minute(run.created_at),
            ago(run.created_at, now)
        ),
    ));
    let mut timing = took(run.started_at, run.completed_at, run.status, now);
    if let Some(started) = run.started_at {
        let waited = started - run.created_at;
        if waited >= 1000 {
            timing.push_str(&format!(", after waiting {}", duration(waited)));
        }
    }
    fields.push(("took", timing));
    for (label, value) in fields {
        let _ = writeln!(out, "  {label:<11} {value}");
    }
    let _ = writeln!(out);
    if detail.jobs.is_empty() {
        let _ = writeln!(out, "no jobs: the run ended before planning any");
        return out;
    }
    let _ = writeln!(out, "{}", Cell::plain("jobs").paint(Paint::Dim, style).text);
    for job in jobs {
        render_job(&mut out, job, now, style);
    }
    out
}

fn render_job(out: &mut String, detail: &JobDetail, now: i64, style: Style) {
    let job = &detail.job;
    let mut line = format!(
        "  {}  [{}]  {}",
        job_title(job, style),
        job.runs_on,
        took(job.started_at, job.completed_at, job.status, now)
    );
    if job.interrupted {
        line.push_str("  (interrupted: the lcr running it stopped)");
    } else if job.continue_on_error && is_failure(job.conclusion) {
        line.push_str("  (allowed by continue-on-error)");
    }
    let _ = writeln!(out, "{line}");
    for error in &detail.errors {
        let _ = writeln!(
            out,
            "      {}",
            Cell::plain(error).paint(Paint::Red, style).text
        );
    }
    for step in &detail.steps {
        let StoredStep {
            name,
            status,
            outcome,
            conclusion,
            unsupported,
            started_at,
            completed_at,
            ..
        } = &step.step;
        let mark = step_mark(*status, *outcome, *conclusion, style);
        let mut line = format!("      {} {name}", mark.text);
        if *conclusion != Some(StepConclusion::Skipped) {
            let took = match completed_at {
                Some(end) => duration(end - started_at),
                None => format!("running for {}", duration(now - started_at)),
            };
            line.push_str(&format!("  {took}"));
        }
        let _ = writeln!(out, "{line}");
        if let Some(reason) = unsupported {
            let text = format!("unsupported: {reason}");
            let _ = writeln!(
                out,
                "          {}",
                Cell::plain(&text).paint(Paint::Red, style).text
            );
        }
        for error in &step.errors {
            let _ = writeln!(
                out,
                "          {}",
                Cell::plain(error).paint(Paint::Red, style).text
            );
        }
    }
}

/// El log guardado de un job, con una cabecera por paso, como se vio al ejecutarlo.
pub fn render_log(detail: &JobDetail, lines: &[StoredLogLine], style: Style) -> String {
    let mut out = String::new();
    let job = &detail.job;
    let _ = writeln!(out, "{}", job_title(job, style));
    let mut current = None;
    for line in lines {
        if line.step != current {
            current = line.step;
            if let Some(step) = detail
                .steps
                .iter()
                .find(|step| Some(step.step.id) == line.step)
            {
                let title = format!("── {}", step.step.name);
                let _ = writeln!(out, "{}", Cell::plain(&title).paint(Paint::Dim, style).text);
            }
        }
        let text = match &line.entry {
            LogEntry::Output(output) => output.text.clone(),
            LogEntry::GroupStart(title) => format!("▸ {title}"),
            LogEntry::GroupEnd | LogEntry::Debug(_) => continue,
            LogEntry::Annotation(annotation) => {
                let paint = match annotation.level {
                    AnnotationLevel::Error => Paint::Red,
                    AnnotationLevel::Warning => Paint::Yellow,
                    AnnotationLevel::Notice => Paint::Dim,
                };
                Cell::plain(&annotation_text(annotation))
                    .paint(paint, style)
                    .text
            }
            LogEntry::Runner(text) => format!("[lcr] {text}"),
        };
        let _ = writeln!(out, "  {text}");
    }
    if lines.is_empty() {
        let _ = writeln!(out, "  (no log saved)");
    }
    let _ = writeln!(out);
    out
}

fn annotation_text(annotation: &lcr_exec::Annotation) -> String {
    let level = match annotation.level {
        AnnotationLevel::Error => "error",
        AnnotationLevel::Warning => "warning",
        AnnotationLevel::Notice => "notice",
    };
    let mut text = format!("{level}: ");
    if let Some(title) = &annotation.title {
        text.push_str(title);
        text.push_str(": ");
    }
    text.push_str(&annotation.message);
    if let Some(file) = &annotation.file {
        match annotation.line {
            Some(line) => text.push_str(&format!(" ({file}:{line})")),
            None => text.push_str(&format!(" ({file})")),
        }
    }
    text
}

pub fn is_failure(conclusion: Option<JobConclusion>) -> bool {
    matches!(
        conclusion,
        Some(JobConclusion::Failure | JobConclusion::TimedOut)
    )
}

fn conclusion_word(conclusion: JobConclusion) -> &'static str {
    match conclusion {
        JobConclusion::Success => "success",
        JobConclusion::Failure => "failure",
        JobConclusion::Cancelled => "cancelled",
        JobConclusion::TimedOut => "timed out",
        JobConclusion::Skipped => "skipped",
    }
}

fn conclusion_paint(conclusion: JobConclusion) -> Paint {
    match conclusion {
        JobConclusion::Success => Paint::Green,
        JobConclusion::Failure | JobConclusion::TimedOut => Paint::Red,
        JobConclusion::Cancelled => Paint::Yellow,
        JobConclusion::Skipped => Paint::Dim,
    }
}

/// Símbolo, palabra y color de un estado: `✓ success`, `● running`...
fn outcome(
    status: Status,
    conclusion: Option<JobConclusion>,
) -> (&'static str, &'static str, Option<Paint>) {
    match (status, conclusion) {
        (Status::Completed, Some(conclusion)) => {
            let mark = match conclusion {
                JobConclusion::Success => "✓",
                JobConclusion::Failure | JobConclusion::TimedOut => "✗",
                JobConclusion::Cancelled => "⊘",
                JobConclusion::Skipped => "–",
            };
            (
                mark,
                conclusion_word(conclusion),
                Some(conclusion_paint(conclusion)),
            )
        }
        (Status::InProgress, _) => ("●", "running", Some(Paint::Yellow)),
        (Status::Queued, _) => ("·", "queued", Some(Paint::Dim)),
        (Status::Completed, None) => ("?", "unknown", None),
    }
}

fn result_cell(status: Status, conclusion: Option<JobConclusion>, style: Style) -> Cell {
    let (mark, word, paint) = outcome(status, conclusion);
    let cell = Cell::plain(&format!("{mark} {word}"));
    match paint {
        Some(paint) => cell.paint(paint, style),
        None => cell,
    }
}

/// El símbolo de un job con su nombre, y la palabra solo si no acabó bien (lo normal no se
/// repite en cada línea).
fn job_title(job: &StoredJob, style: Style) -> String {
    let (mark, word, paint) = outcome(job.status, job.conclusion);
    // Un fallo permitido no tira la ejecución: se marca, pero sin el rojo de un fallo de verdad.
    let paint = if job.continue_on_error && is_failure(job.conclusion) {
        Some(Paint::Yellow)
    } else {
        paint
    };
    let text = if job.conclusion == Some(JobConclusion::Success) {
        format!("{mark} {}", job.name)
    } else {
        format!("{mark} {} ({word})", job.name)
    };
    match paint {
        Some(paint) => Cell::plain(&text).paint(paint, style).text,
        None => text,
    }
}

fn step_mark(
    status: Status,
    outcome: Option<StepConclusion>,
    conclusion: Option<StepConclusion>,
    style: Style,
) -> Cell {
    match (status, outcome, conclusion) {
        (Status::Completed, Some(StepConclusion::Failure), Some(StepConclusion::Success)) => {
            Cell::plain("✗").paint(Paint::Yellow, style)
        }
        (Status::Completed, _, Some(StepConclusion::Success)) => {
            Cell::plain("✓").paint(Paint::Green, style)
        }
        (Status::Completed, _, Some(StepConclusion::Failure)) => {
            Cell::plain("✗").paint(Paint::Red, style)
        }
        (Status::Completed, _, Some(StepConclusion::Cancelled)) => {
            Cell::plain("⊘").paint(Paint::Yellow, style)
        }
        (Status::Completed, _, Some(StepConclusion::Skipped)) => {
            Cell::plain("–").paint(Paint::Dim, style)
        }
        (Status::Completed, _, None) => Cell::plain("?"),
        (Status::InProgress | Status::Queued, _, _) => Cell::plain("●").paint(Paint::Yellow, style),
    }
}

/// `refs/heads/main` → `main`; `refs/pull/7/merge` → `#7`; lo demás, tal cual.
pub fn short_ref(git_ref: &str) -> String {
    if let Some(number) = git_ref.strip_prefix("refs/pull/").and_then(|rest| {
        rest.strip_suffix("/merge")
            .or_else(|| rest.strip_suffix("/head"))
    }) {
        return format!("#{number}");
    }
    git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(git_ref)
        .to_owned()
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Lo que tardó (o lleva) algo, o `-` si no ha empezado.
fn took(started: Option<i64>, completed: Option<i64>, status: Status, now: i64) -> String {
    match (started, completed) {
        (Some(start), Some(end)) => duration(end - start),
        (Some(start), None) if status == Status::InProgress => {
            format!("{}…", duration(now - start))
        }
        _ => "-".to_owned(),
    }
}

/// `850ms`, `4.2s`, `28s`, `1m 12s`, `2h 05m`.
pub fn duration(millis: i64) -> String {
    let millis = millis.max(0);
    if millis < 1000 {
        return format!("{millis}ms");
    }
    if millis < 10_000 {
        return format!("{}.{}s", millis / 1000, millis % 1000 / 100);
    }
    let seconds = millis / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    if seconds < 3600 {
        return format!("{}m {:02}s", seconds / 60, seconds % 60);
    }
    format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60)
}

/// Cuánto hace, para la lista: relativo durante una semana y luego la fecha (UTC).
pub fn ago(then: i64, now: i64) -> String {
    let seconds = (now - then).max(0) / 1000;
    match seconds {
        0..10 => "just now".to_owned(),
        10..60 => format!("{seconds}s ago"),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86_400 => format!("{} h ago", seconds / 3600),
        86_400..604_800 => match seconds / 86_400 {
            1 => "yesterday".to_owned(),
            days => format!("{days} days ago"),
        },
        _ => utc_minute(then).get(..10).unwrap_or_default().to_owned(),
    }
}

/// `2026-12-09 18:50 UTC`. Sin crate de fechas no hay zona local, así que se dice que es UTC.
fn utc_minute(millis: i64) -> String {
    let stamp = lcr_results::format_rfc3339(u64::try_from(millis).unwrap_or(0));
    match (stamp.get(..10), stamp.get(11..16)) {
        (Some(day), Some(minute)) => format!("{day} {minute} UTC"),
        _ => stamp,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Si se pinta con colores: solo en una terminal y sin `NO_COLOR` (<https://no-color.org>).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
}

impl Style {
    fn detect() -> Self {
        Self {
            color: std::io::stdout().is_terminal()
                && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Paint {
    Green,
    Red,
    Yellow,
    Dim,
}

/// Un texto de la tabla con lo que ocupa en pantalla, que no cuenta los códigos de color.
#[derive(Debug, Clone)]
struct Cell {
    text: String,
    width: usize,
}

impl Cell {
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            width: text.chars().count(),
        }
    }

    fn paint(self, paint: Paint, style: Style) -> Self {
        if !style.color {
            return self;
        }
        let code = match paint {
            Paint::Green => "32",
            Paint::Red => "31",
            Paint::Yellow => "33",
            Paint::Dim => "2",
        };
        Self {
            text: format!("\x1b[{code}m{}\x1b[0m", self.text),
            width: self.width,
        }
    }
}

/// Columnas alineadas a la izquierda, separadas por dos espacios y sin espacios al final.
fn render_table(rows: &[Vec<Cell>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| cell.width)
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (column, cell) in row.iter().enumerate() {
            if column > 0 {
                line.push_str("  ");
            }
            line.push_str(&cell.text);
            if column + 1 < row.len() {
                let width = widths.get(column).copied().unwrap_or(0);
                let pad = width.saturating_sub(cell.width);
                line.push_str(&" ".repeat(pad));
            }
        }
        let _ = writeln!(out, "{}", line.trim_end());
    }
    out
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;

//! Check runs (ADR 0014): uno por job, que pasa por en cola → en curso → resultado, con el log
//! del job (recortado a lo que GitHub admite) y sus anotaciones en lotes de 50.

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::app::{read_json, send};
use crate::{AccessToken, GithubApp, GithubError};

/// Tope de GitHub para `output.summary` y `output.text`, en caracteres.
pub const MAX_OUTPUT_CHARS: usize = 65_535;
/// Tope de GitHub para `output.title`.
pub const MAX_TITLE_CHARS: usize = 255;
/// Anotaciones por petición: GitHub rechaza más de 50, y las de varias peticiones se suman.
pub const ANNOTATIONS_PER_REQUEST: usize = 50;
/// Tope de GitHub para el mensaje de una anotación (64 KiB).
const MAX_ANNOTATION_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckConclusion {
    Success,
    Failure,
    Cancelled,
    TimedOut,
    Skipped,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckAnnotationLevel {
    Notice,
    Warning,
    Failure,
}

/// Anotación tal como la pide la API: siempre con fichero y líneas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckAnnotation {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_column: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_column: Option<u32>,
    pub annotation_level: CheckAnnotationLevel,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Una anotación de un paso (`::error file=…,line=…::`), antes de adaptarla a la API.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StepAnnotation {
    pub message: String,
    pub title: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub end_line: Option<u32>,
    pub column: Option<u32>,
    pub end_column: Option<u32>,
}

impl CheckAnnotation {
    /// Adapta una anotación de un paso. GitHub exige fichero y línea: las que no los tienen (las
    /// del propio runner, un `::warning::` suelto) van a la línea 1 del workflow, como hace el
    /// runner oficial con `.github`.
    pub fn from_step(
        annotation: &StepAnnotation,
        level: CheckAnnotationLevel,
        workflow_path: &str,
    ) -> Self {
        let (path, start_line) = match (&annotation.file, annotation.line) {
            (Some(file), line) if !file.trim().is_empty() => (
                file.trim_start_matches("./").to_owned(),
                line.unwrap_or(1).max(1),
            ),
            _ => (workflow_path.to_owned(), 1),
        };
        let end_line = annotation
            .end_line
            .filter(|end| *end >= start_line)
            .unwrap_or(start_line);
        // Las columnas solo valen si la anotación es de una sola línea.
        let (start_column, end_column) = if end_line == start_line {
            (
                annotation.column,
                annotation.end_column.or(annotation.column),
            )
        } else {
            (None, None)
        };
        Self {
            path,
            start_line,
            end_line,
            start_column,
            end_column,
            annotation_level: level,
            message: truncate_bytes(&annotation.message, MAX_ANNOTATION_MESSAGE_BYTES),
            title: annotation.title.clone(),
        }
    }
}

/// Lo que se enseña en la página del check.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckOutput {
    pub title: String,
    pub summary: String,
    pub text: Option<String>,
    pub annotations: Vec<CheckAnnotation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCheckRun {
    /// El nombre del check del plan (`build (ubuntu-latest, 3.13)`).
    pub name: String,
    pub head_sha: String,
    /// Id del job en lcr, para encontrarlo luego (re-ejecutar desde GitHub).
    pub external_id: String,
}

/// Un check run ya creado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRunRef {
    pub owner: String,
    pub repo: String,
    pub id: u64,
}

#[derive(Serialize)]
struct CreateBody<'a> {
    name: &'a str,
    head_sha: &'a str,
    external_id: &'a str,
    status: &'static str,
}

#[derive(Serialize)]
struct OutputBody<'a> {
    title: &'a str,
    summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    annotations: &'a [CheckAnnotation],
}

#[derive(Serialize, Default)]
struct UpdateBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<CheckConclusion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<OutputBody<'a>>,
}

#[derive(Deserialize)]
struct CheckRunBody {
    id: u64,
}

impl GithubApp {
    /// Crea el check del job en cola.
    pub async fn create_check_run(
        &self,
        token: &AccessToken,
        owner: &str,
        repo: &str,
        check: &NewCheckRun,
    ) -> Result<CheckRunRef, GithubError> {
        let endpoint = format!("/repos/{owner}/{repo}/check-runs");
        let body = CreateBody {
            name: &check.name,
            head_sha: &check.head_sha,
            external_id: &check.external_id,
            status: "queued",
        };
        let request = self.json_request(Method::POST, &endpoint, token, &body)?;
        let created: CheckRunBody = read_json(send(request, &endpoint).await?, &endpoint).await?;
        Ok(CheckRunRef {
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            id: created.id,
        })
    }

    /// El job ha arrancado; `started_at` en segundos Unix.
    pub async fn start_check_run(
        &self,
        token: &AccessToken,
        check: &CheckRunRef,
        started_at: u64,
    ) -> Result<(), GithubError> {
        let body = UpdateBody {
            status: Some("in_progress"),
            started_at: Some(timestamp(started_at)),
            ..Default::default()
        };
        self.update_check_run(token, check, &body).await
    }

    /// Cierra el check con su conclusión y su salida. Las anotaciones van de 50 en 50: la
    /// primera tanda con la conclusión y el resto en actualizaciones que GitHub va sumando.
    pub async fn complete_check_run(
        &self,
        token: &AccessToken,
        check: &CheckRunRef,
        conclusion: CheckConclusion,
        completed_at: u64,
        output: &CheckOutput,
    ) -> Result<(), GithubError> {
        let title = truncate_chars(&output.title, MAX_TITLE_CHARS);
        let summary = truncate_chars(&output.summary, MAX_OUTPUT_CHARS);
        let text = output
            .text
            .as_deref()
            .map(|text| truncate_chars(text, MAX_OUTPUT_CHARS));
        let mut batches = output.annotations.chunks(ANNOTATIONS_PER_REQUEST);
        let first = batches.next().unwrap_or_default();
        let body = UpdateBody {
            status: Some("completed"),
            completed_at: Some(timestamp(completed_at)),
            conclusion: Some(conclusion),
            output: Some(OutputBody {
                title: &title,
                summary: &summary,
                text: text.as_deref(),
                annotations: first,
            }),
            ..Default::default()
        };
        self.update_check_run(token, check, &body).await?;
        for batch in batches {
            let body = UpdateBody {
                output: Some(OutputBody {
                    title: &title,
                    summary: &summary,
                    text: None,
                    annotations: batch,
                }),
                ..Default::default()
            };
            self.update_check_run(token, check, &body).await?;
        }
        Ok(())
    }

    async fn update_check_run(
        &self,
        token: &AccessToken,
        check: &CheckRunRef,
        body: &UpdateBody<'_>,
    ) -> Result<(), GithubError> {
        let endpoint = format!(
            "/repos/{}/{}/check-runs/{}",
            check.owner, check.repo, check.id
        );
        let request = self.json_request(Method::PATCH, &endpoint, token, body)?;
        let _: CheckRunBody = read_json(send(request, &endpoint).await?, &endpoint).await?;
        Ok(())
    }

    fn json_request(
        &self,
        method: Method,
        endpoint: &str,
        token: &AccessToken,
        body: &impl Serialize,
    ) -> Result<reqwest::RequestBuilder, GithubError> {
        let bytes = serde_json::to_vec(body).map_err(|error| GithubError::Encode {
            endpoint: endpoint.to_owned(),
            reason: error.to_string(),
        })?;
        Ok(self
            .request(method, endpoint, token.expose())
            .header("Content-Type", "application/json")
            .body(bytes))
    }
}

fn timestamp(seconds: u64) -> String {
    lcr_results::format_rfc3339(seconds.saturating_mul(1000))
}

/// El log del job para `output.text`: las últimas líneas que caben, en un bloque de código, con
/// cuántas se han quedado fuera. Lo último del log es lo que explica un fallo.
pub fn log_text(lines: &[String]) -> String {
    const OPEN: &str = "```text\n";
    const CLOSE: &str = "```\n";
    // Margen para la cabecera de líneas omitidas, que se escribe después de saber cuántas son.
    const HEADER_ROOM: usize = 100;
    let budget = MAX_OUTPUT_CHARS - OPEN.len() - CLOSE.len() - HEADER_ROOM;
    let mut used = 0usize;
    let mut kept: Vec<String> = Vec::new();
    for line in lines.iter().rev() {
        // Las comillas invertidas triples cerrarían el bloque antes de tiempo.
        let line = line.replace("```", "`\u{200b}``");
        let cost = line.chars().count() + 1;
        if used + cost > budget {
            if kept.is_empty() {
                // Una sola línea enorme: se queda su final.
                let tail: String = line.chars().skip(cost.saturating_sub(budget)).collect();
                kept.push(tail);
            }
            break;
        }
        used += cost;
        kept.push(line);
    }
    kept.reverse();
    let omitted = lines.len() - kept.len();
    let mut text = String::new();
    if omitted > 0 {
        text.push_str(&format!(
            "_{omitted} earlier log lines omitted: GitHub keeps {MAX_OUTPUT_CHARS} characters; `lcr` has the full log._\n\n"
        ));
    }
    text.push_str(OPEN);
    for line in kept {
        text.push_str(&line);
        text.push('\n');
    }
    text.push_str(CLOSE);
    text
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotations_without_a_place_go_to_the_workflow() {
        let loose = StepAnnotation {
            message: "Node 16 is deprecated".to_owned(),
            ..Default::default()
        };
        let adapted = CheckAnnotation::from_step(
            &loose,
            CheckAnnotationLevel::Warning,
            ".github/workflows/ci.yml",
        );
        assert_eq!(adapted.path, ".github/workflows/ci.yml");
        assert_eq!((adapted.start_line, adapted.end_line), (1, 1));

        let placed = StepAnnotation {
            message: "unused import".to_owned(),
            title: Some("ruff".to_owned()),
            file: Some("./src/app.py".to_owned()),
            line: Some(12),
            column: Some(5),
            ..Default::default()
        };
        let adapted = CheckAnnotation::from_step(&placed, CheckAnnotationLevel::Failure, "w.yml");
        assert_eq!(adapted.path, "src/app.py");
        assert_eq!((adapted.start_line, adapted.end_line), (12, 12));
        assert_eq!(
            (adapted.start_column, adapted.end_column),
            (Some(5), Some(5))
        );

        let spanning = StepAnnotation {
            file: Some("lib.rs".to_owned()),
            line: Some(3),
            end_line: Some(9),
            column: Some(1),
            end_column: Some(4),
            ..Default::default()
        };
        let adapted = CheckAnnotation::from_step(&spanning, CheckAnnotationLevel::Notice, "w.yml");
        assert_eq!((adapted.start_line, adapted.end_line), (3, 9));
        assert_eq!((adapted.start_column, adapted.end_column), (None, None));
    }

    #[test]
    fn a_short_log_goes_whole_in_a_code_block() {
        let lines = vec!["one".to_owned(), "two ```fence```".to_owned()];
        let text = log_text(&lines);
        assert!(text.starts_with("```text\none\n"));
        assert!(text.ends_with("```\n"));
        assert_eq!(text.matches("```").count(), 2);
    }

    #[test]
    fn a_long_log_keeps_its_end_within_the_limit() {
        let lines: Vec<String> = (0..20_000)
            .map(|index| format!("line {index:05}"))
            .collect();
        let text = log_text(&lines);
        assert!(text.chars().count() <= MAX_OUTPUT_CHARS);
        assert!(text.contains("line 19999\n"));
        assert!(!text.contains("line 00000"));
        assert!(text.starts_with('_') && text.contains("earlier log lines omitted"));

        let huge = vec!["x".repeat(200_000) + "END"];
        let text = log_text(&huge);
        assert!(text.chars().count() <= MAX_OUTPUT_CHARS);
        assert!(text.contains("END"));
    }

    #[test]
    fn truncation_respects_characters() {
        assert_eq!(truncate_chars("ñandú", 10), "ñandú");
        assert_eq!(truncate_chars("ñandú", 3), "ña…");
        let cut = truncate_bytes(&"é".repeat(10), 7);
        assert!(cut.len() <= 7 && cut.ends_with('…'));
    }
}

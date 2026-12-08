//! Los workflows de un commit, leídos con la API de contenidos. El demonio no tiene un checkout
//! local del repo (ADR 0008): para saber qué workflows dispara un evento los pide a GitHub en el
//! commit exacto del evento, que es de donde GitHub Actions los lee. Y el mensaje del commit, que
//! puede pedir que no se lance nada (`[skip ci]`).

use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::app::{check_status, read_json, send};
use crate::{AccessToken, GithubApp, GithubError};

/// GitHub solo mira los ficheros que están directamente en esta carpeta, no en subcarpetas.
pub const WORKFLOWS_DIR: &str = ".github/workflows";

const RAW_MEDIA_TYPE: &str = "application/vnd.github.raw+json";

/// Un fichero de workflow en un commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowFile {
    /// Ruta desde la raíz del repo (`.github/workflows/ci.yml`).
    pub path: String,
    pub source: String,
}

impl WorkflowFile {
    /// Nombre del fichero sin la carpeta (`ci.yml`).
    pub fn file_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// El commit de prueba que GitHub hace al fusionar un pull request con su base. Los workflows
/// de `pull_request` se leen (y se corren) en ese commit, no en la punta de la rama.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeCommit {
    Ready(String),
    /// Hay conflictos: GitHub no corre los workflows de `pull_request` hasta que se resuelvan.
    Conflicts,
    /// GitHub aún lo está calculando (acaba de abrirse o de cambiar la rama).
    NotReady,
}

#[derive(Deserialize)]
struct EntryBody {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    path: String,
}

#[derive(Deserialize)]
struct PullBody {
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
}

#[derive(Deserialize)]
struct CommitBody {
    message: String,
}

impl GithubApp {
    /// El mensaje de un commit, para ver si pide saltarse la CI (`[skip ci]`).
    pub async fn commit_message(
        &self,
        token: &AccessToken,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<String, GithubError> {
        let endpoint = format!("/repos/{owner}/{repo}/git/commits/{}", encode_path(sha));
        let request = self.request(Method::GET, &endpoint, token.expose());
        let response = send(request, &endpoint).await?;
        let body: CommitBody = read_json(response, &endpoint).await?;
        Ok(body.message)
    }

    /// Los workflows (`.yml`/`.yaml` de [`WORKFLOWS_DIR`]) del repo en `git_ref`, ordenados por
    /// ruta. Sin la carpeta, ninguno.
    pub async fn workflow_files(
        &self,
        token: &AccessToken,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<Vec<WorkflowFile>, GithubError> {
        let endpoint = format!(
            "/repos/{owner}/{repo}/contents/{WORKFLOWS_DIR}?ref={}",
            encode_path(git_ref)
        );
        let request = self.request(Method::GET, &endpoint, token.expose());
        let response = send(request, &endpoint).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        let mut entries: Vec<EntryBody> = read_json(response, &endpoint).await?;
        entries.retain(|entry| entry.kind == "file" && is_workflow_name(&entry.name));
        entries.sort_by(|a, b| a.path.cmp(&b.path));

        let mut files = Vec::with_capacity(entries.len());
        for entry in entries {
            let source = self
                .raw_file(token, owner, repo, &entry.path, git_ref)
                .await?;
            files.push(WorkflowFile {
                path: entry.path,
                source,
            });
        }
        Ok(files)
    }

    /// El commit de fusión de prueba de un pull request.
    pub async fn merge_commit(
        &self,
        token: &AccessToken,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<MergeCommit, GithubError> {
        let endpoint = format!("/repos/{owner}/{repo}/pulls/{number}");
        let request = self.request(Method::GET, &endpoint, token.expose());
        let response = send(request, &endpoint).await?;
        let body: PullBody = read_json(response, &endpoint).await?;
        Ok(match (body.mergeable, body.merge_commit_sha) {
            (Some(false), _) => MergeCommit::Conflicts,
            (Some(true), Some(sha)) => MergeCommit::Ready(sha),
            // Con `mergeable` a `null` el `merge_commit_sha` puede ser el de antes del último
            // push: usarlo leería workflows viejos.
            _ => MergeCommit::NotReady,
        })
    }

    async fn raw_file(
        &self,
        token: &AccessToken,
        owner: &str,
        repo: &str,
        path: &str,
        git_ref: &str,
    ) -> Result<String, GithubError> {
        let endpoint = format!(
            "/repos/{owner}/{repo}/contents/{}?ref={}",
            encode_path(path),
            encode_path(git_ref)
        );
        let request =
            self.request_accepting(Method::GET, &endpoint, token.expose(), RAW_MEDIA_TYPE);
        let response = check_status(send(request, &endpoint).await?, &endpoint).await?;
        let bytes = response.bytes().await.map_err(|source| GithubError::Http {
            endpoint: endpoint.clone(),
            source,
        })?;
        String::from_utf8(bytes.to_vec()).map_err(|_| GithubError::UnexpectedResponse {
            endpoint,
            reason: "the file is not UTF-8 text".to_owned(),
        })
    }
}

fn is_workflow_name(name: &str) -> bool {
    name.ends_with(".yml") || name.ends_with(".yaml")
}

/// Codifica para la URL todo lo que no sea seguro en una ruta (espacios, `#`, `?`…), dejando
/// las `/` que separan carpetas.
fn encode_path(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_yaml_files_are_workflows() {
        assert!(is_workflow_name("ci.yml"));
        assert!(is_workflow_name("release.yaml"));
        assert!(!is_workflow_name("README.md"));
        assert!(!is_workflow_name("ci.yml.bak"));
    }

    #[test]
    fn paths_are_encoded_but_keep_their_slashes() {
        assert_eq!(
            encode_path(".github/workflows/my ci#1.yml"),
            ".github/workflows/my%20ci%231.yml"
        );
        assert_eq!(encode_path("refs/heads/feat/ñ"), "refs/heads/feat/%C3%B1");
    }

    #[test]
    fn the_file_name_drops_the_folder() {
        let file = WorkflowFile {
            path: ".github/workflows/ci.yml".to_owned(),
            source: String::new(),
        };
        assert_eq!(file.file_name(), "ci.yml");
    }
}

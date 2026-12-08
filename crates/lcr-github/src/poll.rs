//! Sondeo de un repo con peticiones condicionales (ADR 0013): cada `GET` lleva el `ETag` de la
//! última respuesta en `If-None-Match`, y un 304 no gasta cuota de la API. De las respuestas sale
//! una [`RepoSnapshot`] y, comparándola con la anterior, los eventos (pushes y pull requests) con
//! sus ficheros cambiados para los filtros de `paths`.

use std::collections::HashMap;
use std::sync::Arc;

use lcr_workflow::TriggerEvent;
use serde::Deserialize;

use crate::fetch::{CachedPage, Fetched, Fetcher, decode};
use crate::snapshot::{PullRequest, RepoEvent, RepoSnapshot};
use crate::{AccessToken, GithubApp, GithubError};

/// GitHub solo filtra por los primeros 300 ficheros; no hace falta pedir más.
const MAX_CHANGED_FILES: usize = lcr_workflow::trigger::MAX_FILTERED_FILES;
const FILES_PER_PAGE: usize = 100;

/// Un evento del repo con lo que hace falta para decidir qué workflows dispara.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolledEvent {
    pub event: RepoEvent,
    /// `None` si no se pudieron saber (o no aplica, como en los tags): entonces los filtros de
    /// rutas no frenan el workflow.
    pub changed_files: Option<Vec<String>>,
}

impl PolledEvent {
    /// El evento en la forma que entiende `Triggers::decide`.
    pub fn trigger_event(&self) -> TriggerEvent<'_> {
        let files = self.changed_files.as_deref();
        match &self.event {
            RepoEvent::Push { git_ref, .. } => TriggerEvent::push(git_ref, files),
            RepoEvent::PullRequest { action, pull } => {
                TriggerEvent::pull_request(action.as_str(), &pull.base_ref, files)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollReport {
    /// El primer sondeo solo toma la foto de partida: si diera eventos, al arrancar el demonio
    /// se lanzarían los workflows de todas las ramas.
    pub baseline: bool,
    pub events: Vec<PolledEvent>,
    /// Peticiones hechas y cuántas fueron 304 (gratis).
    pub requests: usize,
    pub not_modified: usize,
}

/// Sondea un repo. Guarda en memoria la última foto y los `ETag`; si un sondeo falla a medias no
/// se guarda nada, así el siguiente vuelve a ver los mismos cambios.
#[derive(Debug)]
pub struct RepoPoller {
    app: Arc<GithubApp>,
    owner: String,
    repo: String,
    snapshot: Option<RepoSnapshot>,
    pages: HashMap<String, CachedPage>,
}

#[derive(Deserialize)]
struct RepoBody {
    default_branch: String,
}

#[derive(Deserialize)]
struct RefBody {
    #[serde(rename = "ref")]
    git_ref: String,
    object: ObjectBody,
}

#[derive(Deserialize)]
struct ObjectBody {
    sha: String,
}

#[derive(Deserialize)]
struct PullBody {
    number: u64,
    head: PullSideBody,
    base: PullSideBody,
}

#[derive(Deserialize)]
struct PullSideBody {
    #[serde(rename = "ref")]
    git_ref: String,
    sha: String,
    #[serde(default)]
    repo: Option<PullRepoBody>,
}

#[derive(Deserialize)]
struct PullRepoBody {
    full_name: String,
}

#[derive(Deserialize)]
struct FileBody {
    filename: String,
}

#[derive(Deserialize)]
struct CompareBody {
    #[serde(default)]
    files: Vec<FileBody>,
}

impl RepoPoller {
    pub fn new(app: Arc<GithubApp>, owner: &str, repo: &str) -> Self {
        Self {
            app,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            snapshot: None,
            pages: HashMap::new(),
        }
    }

    /// Arranca desde una foto guardada (el demonio la conserva entre reinicios): así lo que se
    /// empujó con el demonio parado también se ve.
    pub fn with_snapshot(mut self, snapshot: RepoSnapshot) -> Self {
        self.snapshot = Some(snapshot);
        self
    }

    pub fn snapshot(&self) -> Option<&RepoSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn repository(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    pub async fn poll(&mut self, token: &AccessToken) -> Result<PollReport, GithubError> {
        let mut fetcher = Fetcher {
            app: &self.app,
            token,
            pages: self.pages.clone(),
            requests: 0,
            not_modified: 0,
        };
        let base = format!("/repos/{}/{}", self.owner, self.repo);
        let repo: RepoBody = fetcher.json(&base).await?;
        let heads: Vec<RefBody> = empty_if_no_git(
            fetcher
                .all_pages(&format!("{base}/git/matching-refs/heads"))
                .await,
        )?;
        let tags: Vec<RefBody> = empty_if_no_git(
            fetcher
                .all_pages(&format!("{base}/git/matching-refs/tags"))
                .await,
        )?;
        let pulls: Vec<PullBody> = fetcher
            .all_pages(&format!("{base}/pulls?state=open&per_page=100"))
            .await?;

        let next = RepoSnapshot {
            default_branch: repo.default_branch,
            branches: refs_map(heads, "refs/heads/"),
            tags: refs_map(tags, "refs/tags/"),
            pulls: pulls
                .into_iter()
                .map(|body| (body.number, pull_request(body)))
                .collect(),
            closed_pulls: Default::default(),
        };
        let (baseline, raw_events, saved) = match &self.snapshot {
            None => (true, Vec::new(), next),
            Some(previous) => {
                let (events, saved) = previous.advance(next);
                (false, events, saved)
            }
        };

        let mut events = Vec::with_capacity(raw_events.len());
        for event in raw_events {
            let changed_files = fetcher
                .changed_files(&base, &event, &saved.default_branch)
                .await?;
            events.push(PolledEvent {
                event,
                changed_files,
            });
        }

        let report = PollReport {
            baseline,
            events,
            requests: fetcher.requests,
            not_modified: fetcher.not_modified,
        };
        self.pages = fetcher.pages;
        self.snapshot = Some(saved);
        Ok(report)
    }
}

/// Un repo recién creado sin ningún commit contesta 409 («Git Repository is empty») a las
/// refs: para el sondeo es un repo sin ramas ni tags, no un error.
fn empty_if_no_git<T>(result: Result<Vec<T>, GithubError>) -> Result<Vec<T>, GithubError> {
    match result {
        Err(GithubError::Api { status: 409, .. }) => Ok(Vec::new()),
        other => other,
    }
}

fn refs_map(refs: Vec<RefBody>, prefix: &str) -> std::collections::BTreeMap<String, String> {
    refs.into_iter()
        .filter_map(|body| {
            let name = body.git_ref.strip_prefix(prefix)?.to_owned();
            Some((name, body.object.sha))
        })
        .collect()
}

fn pull_request(body: PullBody) -> PullRequest {
    PullRequest {
        number: body.number,
        head_ref: body.head.git_ref,
        head_sha: body.head.sha,
        head_repo: body.head.repo.map(|repo| repo.full_name),
        base_ref: body.base.git_ref,
        base_sha: body.base.sha,
    }
}

impl Fetcher<'_> {
    /// Ficheros cambiados según las reglas de GitHub: en un push a una rama existente, lo que
    /// cambia entre el SHA anterior y el nuevo; en una rama nueva, frente a la rama por defecto;
    /// en un pull request, sus ficheros. Los tags no tienen (GitHub no filtra sus rutas).
    async fn changed_files(
        &mut self,
        base: &str,
        event: &RepoEvent,
        default_branch: &str,
    ) -> Result<Option<Vec<String>>, GithubError> {
        match event {
            RepoEvent::Push {
                git_ref,
                before,
                after,
            } => {
                let Some(branch) = git_ref.strip_prefix("refs/heads/") else {
                    return Ok(None);
                };
                let from = match before {
                    Some(sha) => sha.as_str(),
                    // La rama por defecto recién creada no tiene con qué compararse.
                    None if branch == default_branch => return Ok(None),
                    None => default_branch,
                };
                let endpoint = format!("{base}/compare/{from}...{after}");
                match self.page(&endpoint, false).await? {
                    Fetched::Missing => Ok(None),
                    Fetched::Page(page) => {
                        let body: CompareBody = decode(&page.body, &endpoint)?;
                        Ok(Some(
                            body.files
                                .into_iter()
                                .take(MAX_CHANGED_FILES)
                                .map(|file| file.filename)
                                .collect(),
                        ))
                    }
                }
            }
            RepoEvent::PullRequest { pull, .. } => {
                let mut files = Vec::new();
                for page_number in 1..=MAX_CHANGED_FILES.div_ceil(FILES_PER_PAGE) {
                    let endpoint = format!(
                        "{base}/pulls/{}/files?per_page={FILES_PER_PAGE}&page={page_number}",
                        pull.number
                    );
                    let page = match self.page(&endpoint, false).await? {
                        Fetched::Page(page) => page,
                        Fetched::Missing => return Ok(None),
                    };
                    let batch: Vec<FileBody> = decode(&page.body, &endpoint)?;
                    let full = batch.len() == FILES_PER_PAGE;
                    files.extend(batch.into_iter().map(|file| file.filename));
                    if !full {
                        break;
                    }
                }
                Ok(Some(files))
            }
        }
    }
}

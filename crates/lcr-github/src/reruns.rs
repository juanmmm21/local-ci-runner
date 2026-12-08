//! Re-ejecuciones pedidas desde GitHub sin webhooks (ADR 0015).
//!
//! Los botones «Re-run» de un check y «Re-run all checks» solo mandan un webhook, que no llega
//! al PC tras NAT. Pero dejan rastro en la API: el check run no cambia y el **check suite** de la
//! App en ese commit vuelve a `queued` sin conclusión. Con todos sus checks terminados, un suite
//! en cola solo puede ser eso, y se ve sondeando cada commit vigilado con `ETag` (un 304 es
//! gratis). Lo que no se ve es qué botón fue: se re-ejecuta todo lo de lcr en ese commit.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::Deserialize;

use crate::fetch::{CachedPage, Fetched, Fetcher, decode};
use crate::{AccessToken, GithubApp, GithubError};

/// Commits vigilados por repo como mucho: al pasarse, se olvida el que lleva más tiempo.
pub const MAX_WATCHED_COMMITS: usize = 50;

const RUNS_PER_PAGE: usize = 100;

/// Un check run de lcr que GitHub pide repetir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerunCheck {
    pub id: u64,
    pub name: String,
    /// `lcr-<ejecución>-<unidad>` (ADR 0014), o lo que hubiera si no lo creó lcr.
    pub external_id: Option<String>,
    pub conclusion: Option<String>,
}

impl RerunCheck {
    /// La ejecución y la unidad de lcr que hay detrás del check, si lo creó lcr.
    pub fn lcr_job(&self) -> Option<LcrJobRef> {
        LcrJobRef::parse(self.external_id.as_deref()?)
    }
}

/// Lo que lcr guarda en el `external_id` de cada check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LcrJobRef {
    pub run_id: u64,
    pub unit: usize,
}

impl LcrJobRef {
    pub fn external_id(self) -> String {
        format!("lcr-{}-{}", self.run_id, self.unit)
    }

    pub fn parse(external_id: &str) -> Option<Self> {
        let (run_id, unit) = external_id.strip_prefix("lcr-")?.split_once('-')?;
        Some(Self {
            run_id: run_id.parse().ok()?,
            unit: unit.parse().ok()?,
        })
    }
}

/// GitHub pide re-ejecutar los checks de lcr en un commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerunRequest {
    pub head_sha: String,
    pub head_branch: Option<String>,
    pub suite_id: u64,
    /// Los últimos checks de la App en el commit, uno por nombre.
    pub checks: Vec<RerunCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RerunReport {
    pub requests: Vec<RerunRequest>,
    /// Peticiones hechas y cuántas fueron 304.
    pub api_requests: usize,
    pub not_modified: usize,
    /// Commits que GitHub ya no tiene (un force push): se dejan de vigilar.
    pub gone: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct SuiteBody {
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) head_branch: Option<String>,
    pub(crate) head_sha: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
    #[serde(default)]
    pub(crate) latest_check_runs_count: u64,
    #[serde(default)]
    pub(crate) updated_at: Option<String>,
}

#[derive(Deserialize)]
struct SuitesBody {
    check_suites: Vec<SuiteBody>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct RunBody {
    pub(crate) id: u64,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) external_id: Option<String>,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
}

#[derive(Deserialize)]
struct RunsBody {
    check_runs: Vec<RunBody>,
}

/// Un suite que *puede* ser una re-ejecución: en cola, sin conclusión y con checks ya creados
/// (uno recién creado por GitHub, antes de que lcr cree el primero, también está en cola pero
/// sin checks).
pub(crate) fn suite_looks_rerequested(suite: &SuiteBody) -> bool {
    suite.status.as_deref() == Some("queued")
        && suite.conclusion.is_none()
        && suite.latest_check_runs_count > 0
}

/// Lo confirma con sus checks: si alguno no ha terminado, el suite está en cola porque lcr
/// tiene trabajo en marcha, no porque alguien lo pidiera.
pub(crate) fn runs_confirm_rerequest(runs: &[RunBody]) -> bool {
    !runs.is_empty() && runs.iter().all(|run| run.status == "completed")
}

#[derive(Debug, Clone)]
struct Watched {
    since: u64,
}

/// Vigila los commits en los que lcr ha dejado checks. El demonio llama a [`watch`] al crear
/// los checks de un commit y a [`poll`] cada cierto tiempo.
///
/// [`watch`]: RerunWatcher::watch
/// [`poll`]: RerunWatcher::poll
#[derive(Debug)]
pub struct RerunWatcher {
    app: Arc<GithubApp>,
    owner: String,
    repo: String,
    app_id: u64,
    watched: BTreeMap<String, Watched>,
    pages: HashMap<String, CachedPage>,
    /// Suites ya entregados, con su `updated_at`: un suite sigue en cola hasta que lcr crea
    /// checks nuevos, y no hay que pedir lo mismo dos veces. Si alguien vuelve a pulsar, cambia
    /// `updated_at`.
    delivered: HashMap<u64, Option<String>>,
}

impl RerunWatcher {
    pub fn new(app: Arc<GithubApp>, owner: &str, repo: &str, app_id: u64) -> Self {
        Self {
            app,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            app_id,
            watched: BTreeMap::new(),
            pages: HashMap::new(),
            delivered: HashMap::new(),
        }
    }

    /// Empieza a vigilar un commit (o renueva su fecha). `now` en segundos Unix.
    pub fn watch(&mut self, sha: &str, now: u64) {
        self.watched
            .insert(sha.to_ascii_lowercase(), Watched { since: now });
        while self.watched.len() > MAX_WATCHED_COMMITS {
            let oldest = self
                .watched
                .iter()
                .min_by_key(|(sha, watched)| (watched.since, (*sha).clone()))
                .map(|(sha, _)| sha.clone());
            match oldest {
                Some(sha) => self.forget(&sha),
                None => break,
            }
        }
    }

    pub fn forget(&mut self, sha: &str) {
        let sha = sha.to_ascii_lowercase();
        self.watched.remove(&sha);
        self.pages.remove(&self.suites_endpoint(&sha));
    }

    /// Deja de vigilar lo que se empezó a vigilar antes de `cutoff`.
    pub fn expire_before(&mut self, cutoff: u64) {
        let old: Vec<String> = self
            .watched
            .iter()
            .filter(|(_, watched)| watched.since < cutoff)
            .map(|(sha, _)| sha.clone())
            .collect();
        for sha in old {
            self.forget(&sha);
        }
    }

    pub fn watched(&self) -> impl Iterator<Item = &str> {
        self.watched.keys().map(String::as_str)
    }

    /// Mira el suite de la App en cada commit vigilado. Si una petición falla, no se guarda
    /// nada: el siguiente sondeo vuelve a ver lo mismo.
    pub async fn poll(&mut self, token: &AccessToken) -> Result<RerunReport, GithubError> {
        let mut fetcher = Fetcher {
            app: &self.app,
            token,
            pages: self.pages.clone(),
            requests: 0,
            not_modified: 0,
        };
        let mut report = RerunReport::default();
        let mut delivered = self.delivered.clone();
        let shas: Vec<String> = self.watched.keys().cloned().collect();
        for sha in shas {
            let endpoint = self.suites_endpoint(&sha);
            let suites: SuitesBody = match fetcher.page(&endpoint, true).await {
                Ok(Fetched::Page(page)) => decode(&page.body, &endpoint)?,
                Ok(Fetched::Missing) => {
                    report.gone.push(sha);
                    continue;
                }
                Err(GithubError::Api {
                    status: 404 | 422, ..
                }) => {
                    report.gone.push(sha);
                    continue;
                }
                Err(error) => return Err(error),
            };
            for suite in suites.check_suites {
                if !suite_looks_rerequested(&suite) {
                    delivered.remove(&suite.id);
                    continue;
                }
                if delivered.get(&suite.id) == Some(&suite.updated_at) {
                    continue;
                }
                let runs = self.latest_runs(&mut fetcher, suite.id).await?;
                if !runs_confirm_rerequest(&runs) {
                    continue;
                }
                delivered.insert(suite.id, suite.updated_at.clone());
                report.requests.push(RerunRequest {
                    head_sha: suite.head_sha,
                    head_branch: suite.head_branch,
                    suite_id: suite.id,
                    checks: runs
                        .into_iter()
                        .map(|run| RerunCheck {
                            id: run.id,
                            name: run.name,
                            external_id: run.external_id,
                            conclusion: run.conclusion,
                        })
                        .collect(),
                });
            }
        }
        report.api_requests = fetcher.requests;
        report.not_modified = fetcher.not_modified;
        self.pages = fetcher.pages;
        self.delivered = delivered;
        for sha in &report.gone {
            self.forget(sha);
        }
        Ok(report)
    }

    fn suites_endpoint(&self, sha: &str) -> String {
        format!(
            "/repos/{}/{}/commits/{sha}/check-suites?app_id={}&per_page=100",
            self.owner, self.repo, self.app_id
        )
    }

    /// Los últimos checks del suite (uno por nombre). Sin `ETag`: solo se piden cuando el suite
    /// ha cambiado, y entonces sus checks también.
    async fn latest_runs(
        &self,
        fetcher: &mut Fetcher<'_>,
        suite_id: u64,
    ) -> Result<Vec<RunBody>, GithubError> {
        let mut runs = Vec::new();
        let mut page_number = 1;
        loop {
            let endpoint = format!(
                "/repos/{}/{}/check-suites/{suite_id}/check-runs?filter=latest&per_page={RUNS_PER_PAGE}&page={page_number}",
                self.owner, self.repo
            );
            let page = match fetcher.page(&endpoint, false).await? {
                Fetched::Page(page) => page,
                Fetched::Missing => return Ok(Vec::new()),
            };
            let body: RunsBody = decode(&page.body, &endpoint)?;
            let full = body.check_runs.len() == RUNS_PER_PAGE;
            runs.extend(body.check_runs);
            if !full {
                return Ok(runs);
            }
            page_number += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite(status: &str, conclusion: Option<&str>, runs: u64) -> SuiteBody {
        SuiteBody {
            id: 7,
            head_branch: Some("main".to_owned()),
            head_sha: "a".repeat(40),
            status: Some(status.to_owned()),
            conclusion: conclusion.map(str::to_owned),
            latest_check_runs_count: runs,
            updated_at: None,
        }
    }

    fn run(status: &str) -> RunBody {
        RunBody {
            id: 1,
            name: "rust".to_owned(),
            external_id: Some("lcr-1796745420-0".to_owned()),
            status: status.to_owned(),
            conclusion: None,
        }
    }

    #[test]
    fn only_a_queued_suite_with_checks_and_no_conclusion_may_be_a_rerun() {
        assert!(suite_looks_rerequested(&suite("queued", None, 1)));
        assert!(!suite_looks_rerequested(&suite("queued", None, 0)));
        assert!(!suite_looks_rerequested(&suite(
            "completed",
            Some("success"),
            1
        )));
        assert!(!suite_looks_rerequested(&suite("in_progress", None, 1)));
    }

    #[test]
    fn a_check_still_running_means_lcr_is_busy_not_a_rerun() {
        assert!(runs_confirm_rerequest(&[
            run("completed"),
            run("completed")
        ]));
        assert!(!runs_confirm_rerequest(&[run("completed"), run("queued")]));
        assert!(!runs_confirm_rerequest(&[]));
    }

    #[test]
    fn external_ids_round_trip() {
        let job = LcrJobRef {
            run_id: 1_796_745_420,
            unit: 3,
        };
        assert_eq!(LcrJobRef::parse(&job.external_id()), Some(job));
        assert_eq!(LcrJobRef::parse("ci-42"), None);
        assert_eq!(LcrJobRef::parse("lcr-x-1"), None);
        assert_eq!(
            run("completed")
                .external_id
                .as_deref()
                .and_then(LcrJobRef::parse),
            Some(LcrJobRef {
                run_id: 1_796_745_420,
                unit: 0
            })
        );
    }

    #[test]
    fn the_oldest_commit_is_forgotten_past_the_limit() {
        let app = Arc::new(
            GithubApp::new(
                crate::AppCredentials::from_pem(
                    "1",
                    include_bytes!("../tests/fixtures/test-only-app-key.pem"),
                )
                .unwrap(),
                "http://127.0.0.1:9",
            )
            .unwrap(),
        );
        let mut watcher = RerunWatcher::new(app, "o", "r", 1);
        for index in 0..=MAX_WATCHED_COMMITS {
            watcher.watch(&format!("{index:040}"), index as u64);
        }
        assert_eq!(watcher.watched().count(), MAX_WATCHED_COMMITS);
        assert!(!watcher.watched().any(|sha| sha == format!("{:040}", 0)));
        watcher.expire_before(10);
        assert_eq!(watcher.watched().count(), MAX_WATCHED_COMMITS - 9);
    }
}

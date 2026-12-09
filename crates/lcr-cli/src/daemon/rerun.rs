//! Repetir desde el historial una ejecución del demonio cuando alguien pulsa «Re-run» en GitHub
//! (ADR 0015 y 0018). Lógica pura: qué se guarda de cada ejecución y cómo se rehace su `RunInfo`.

use std::collections::BTreeSet;

use lcr_exec::RunInfo;
use lcr_github::RerunRequest;
use lcr_queue::StoredRun;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// Días que el demonio sigue vigilando un commit en el que dejó checks. GitHub deja pulsar
/// «Re-run» mucho después, pero cada commit vigilado cuesta una petición por vuelta (un 304 si
/// no cambia) y lo normal es repetir algo reciente.
pub const RERUN_WINDOW_DAYS: u64 = 7;

/// Lo que hace falta, además de la fila de `runs`, para repetir una ejecución tal cual: la carga
/// del evento, dónde van los checks y si venía de un fork (que no se olvide al repetir).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSeed {
    /// El commit donde se cuelgan los checks (en un pull request, la punta de su rama).
    pub check_sha: String,
    pub event: JsonValue,
    pub actor: String,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub run_attempt: u32,
    pub from_fork: bool,
}

impl RunSeed {
    pub fn new(run: &RunInfo, check_sha: &str, from_fork: bool) -> Self {
        Self {
            check_sha: check_sha.to_owned(),
            event: run.event.clone(),
            actor: run.actor.clone(),
            head_ref: run.head_ref.clone(),
            base_ref: run.base_ref.clone(),
            run_attempt: run.run_attempt,
            from_fork,
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|problem| format!("unreadable run seed: {problem}"))
    }

    pub fn to_text(&self) -> Result<String, String> {
        serde_json::to_string(self)
            .map_err(|problem| format!("cannot save the run seed: {problem}"))
    }
}

/// El `RunInfo` de la repetición: el mismo commit, ref, evento y carga que la original, con el
/// intento siguiente. Como en GitHub, no se vuelven a mirar los filtros de `on:` ni `[skip ci]`:
/// se repite lo que ya corrió. `run_id` y `run_number` los pone el historial.
pub fn rerun_info(stored: &StoredRun, seed: &RunSeed) -> RunInfo {
    RunInfo {
        repository: stored.repository.clone(),
        sha: stored.sha.clone(),
        git_ref: stored.git_ref.clone(),
        event_name: stored.event.clone(),
        event: seed.event.clone(),
        actor: seed.actor.clone(),
        workflow: stored.workflow_name.clone(),
        run_id: 0,
        run_number: 0,
        run_attempt: seed.run_attempt.saturating_add(1),
        head_ref: seed.head_ref.clone(),
        base_ref: seed.base_ref.clone(),
        server_url: "https://github.com".to_owned(),
    }
}

/// Las ejecuciones de lcr que hay que repetir: una por id, aunque tengan varios checks. Los
/// checks que no son de lcr (sin `external_id` suyo) no cuentan.
pub fn runs_to_repeat(request: &RerunRequest) -> Vec<u64> {
    request
        .checks
        .iter()
        .filter_map(|check| check.lcr_job())
        .map(|job| job.run_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use lcr_github::RerunCheck;
    use lcr_queue::{RunId, Status};
    use serde_json::json;

    use super::*;

    fn original() -> RunInfo {
        RunInfo {
            repository: "juanmmm21/demo".into(),
            sha: "1".repeat(40),
            git_ref: "refs/pull/7/merge".into(),
            event_name: "pull_request".into(),
            event: json!({ "action": "opened", "number": 7 }),
            actor: "juanmmm21".into(),
            workflow: "CI".into(),
            run_id: 12,
            run_number: 12,
            run_attempt: 1,
            head_ref: Some("feat/x".into()),
            base_ref: Some("main".into()),
            server_url: "https://github.com".into(),
        }
    }

    fn stored(run: &RunInfo) -> StoredRun {
        StoredRun {
            id: RunId(12),
            repository: run.repository.clone(),
            workflow_path: ".github/workflows/ci.yml".into(),
            workflow_name: run.workflow.clone(),
            event: run.event_name.clone(),
            git_ref: run.git_ref.clone(),
            sha: run.sha.clone(),
            status: Status::Completed,
            conclusion: None,
            owner_pid: None,
            created_at: 0,
            started_at: None,
            completed_at: None,
        }
    }

    #[test]
    fn a_rerun_repeats_the_same_event_with_the_next_attempt() -> Result<(), String> {
        let run = original();
        let seed = RunSeed::new(&run, &"2".repeat(40), true);
        let seed = RunSeed::parse(&seed.to_text()?)?;
        assert!(seed.from_fork);
        assert_eq!(seed.check_sha, "2".repeat(40));

        let again = rerun_info(&stored(&run), &seed);
        assert_eq!(again.run_attempt, 2);
        assert_eq!(
            RunInfo {
                run_attempt: 1,
                run_id: 12,
                run_number: 12,
                ..again
            },
            run
        );
        Ok(())
    }

    #[test]
    fn a_broken_seed_is_an_error_not_a_panic() {
        assert!(RunSeed::parse("{\"check_sha\": 1}").is_err());
    }

    #[test]
    fn each_lcr_run_is_repeated_once() {
        let check = |external_id: Option<&str>| RerunCheck {
            id: 1,
            name: "x".into(),
            external_id: external_id.map(str::to_owned),
            conclusion: Some("failure".into()),
        };
        let request = RerunRequest {
            head_sha: "a".repeat(40),
            head_branch: Some("main".into()),
            suite_id: 3,
            checks: vec![
                check(Some("lcr-9-0")),
                check(Some("lcr-4-1")),
                check(Some("lcr-9-1")),
                check(Some("ci-42")),
                check(None),
            ],
        };
        assert_eq!(runs_to_repeat(&request), vec![4, 9]);
    }
}

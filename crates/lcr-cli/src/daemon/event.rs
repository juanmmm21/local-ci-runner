//! El contexto `github` de una ejecución que lanza el demonio, sacado del evento sondeado: lo
//! que GitHub pondría en `github.ref`, `github.sha` y `github.event` para ese push o pull request.
//! Lógica pura.

use lcr_exec::RunInfo;
use lcr_github::{PolledEvent, RepoEvent};
use serde_json::{Value as JsonValue, json};

use crate::run::ZERO_SHA;

/// Lo que se sabe del repo y del commit en el que se leyeron los workflows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSite<'a> {
    /// `owner/repo`.
    pub repository: &'a str,
    pub default_branch: &'a str,
    /// En un push, el commit empujado; en un pull request, el commit de fusión de prueba.
    pub commit: &'a str,
}

/// El commit donde se cuelgan los checks: en un pull request, la punta de su rama (el de fusión
/// no sale en la página del pull request).
pub fn check_sha(event: &PolledEvent) -> &str {
    match &event.event {
        RepoEvent::Push { after, .. } => after,
        RepoEvent::PullRequest { pull, .. } => &pull.head_sha,
    }
}

/// El `RunInfo` del evento. `run_id` y `run_number` quedan a 0: los pone el historial.
pub fn event_run_info(site: &EventSite<'_>, event: &PolledEvent, workflow: String) -> RunInfo {
    let (owner, name) = site
        .repository
        .split_once('/')
        .unwrap_or((site.repository, site.repository));
    let repository = json!({
        "full_name": site.repository,
        "name": name,
        "owner": { "login": owner },
        "default_branch": site.default_branch,
    });
    let (git_ref, payload, head_ref, base_ref) = match &event.event {
        RepoEvent::Push {
            git_ref,
            before,
            after,
        } => (
            git_ref.clone(),
            json!({
                "ref": git_ref,
                "before": before.as_deref().unwrap_or(ZERO_SHA),
                "after": after,
                "created": before.is_none(),
                "deleted": false,
                "head_commit": { "id": after },
                "repository": repository,
            }),
            None,
            None,
        ),
        RepoEvent::PullRequest { action, pull } => {
            let side = |git_ref: &str, sha: &str, repo: Option<&str>| {
                json!({
                    "ref": git_ref,
                    "sha": sha,
                    "repo": repo.map_or(JsonValue::Null, |full_name| json!({ "full_name": full_name })),
                })
            };
            (
                // Como en GitHub: los workflows de `pull_request` corren sobre la fusión de prueba.
                format!("refs/pull/{}/merge", pull.number),
                json!({
                    "action": action.as_str(),
                    "number": pull.number,
                    "pull_request": {
                        "number": pull.number,
                        "head": side(&pull.head_ref, &pull.head_sha, pull.head_repo.as_deref()),
                        "base": side(&pull.base_ref, &pull.base_sha, Some(site.repository)),
                    },
                    "repository": repository,
                }),
                Some(pull.head_ref.clone()),
                Some(pull.base_ref.clone()),
            )
        }
    };
    RunInfo {
        repository: site.repository.to_owned(),
        sha: site.commit.to_owned(),
        git_ref,
        event_name: match &event.event {
            RepoEvent::Push { .. } => "push",
            RepoEvent::PullRequest { .. } => "pull_request",
        }
        .to_owned(),
        event: payload,
        actor: owner.to_owned(),
        workflow,
        run_id: 0,
        run_number: 0,
        run_attempt: 1,
        head_ref,
        base_ref,
        server_url: "https://github.com".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use lcr_github::{PullRequest, PullRequestAction};

    use super::*;

    const SITE: EventSite<'static> = EventSite {
        repository: "juanmmm21/demo",
        default_branch: "main",
        commit: "1111111111111111111111111111111111111111",
    };

    #[test]
    fn a_push_runs_on_the_pushed_commit() {
        let event = PolledEvent {
            event: RepoEvent::Push {
                git_ref: "refs/heads/main".into(),
                before: None,
                after: SITE.commit.into(),
            },
            changed_files: None,
        };
        let run = event_run_info(&SITE, &event, "CI".into());
        assert_eq!(run.git_ref, "refs/heads/main");
        assert_eq!(run.sha, SITE.commit);
        assert_eq!(run.event_name, "push");
        assert_eq!(run.event["before"], ZERO_SHA);
        assert_eq!(run.event["created"], true);
        assert_eq!(run.event["repository"]["default_branch"], "main");
        assert_eq!(run.actor, "juanmmm21");
        assert_eq!(check_sha(&event), SITE.commit);
    }

    #[test]
    fn a_pull_request_runs_on_the_merge_commit_and_reports_on_its_head() {
        let event = PolledEvent {
            event: RepoEvent::PullRequest {
                action: PullRequestAction::Synchronize,
                pull: PullRequest {
                    number: 7,
                    head_ref: "feat/x".into(),
                    head_sha: "2".repeat(40),
                    head_repo: Some("someone/demo".into()),
                    base_ref: "main".into(),
                    base_sha: "3".repeat(40),
                },
            },
            changed_files: None,
        };
        let run = event_run_info(&SITE, &event, "CI".into());
        assert_eq!(run.git_ref, "refs/pull/7/merge");
        assert_eq!(run.sha, SITE.commit);
        assert_eq!(run.event_name, "pull_request");
        assert_eq!(run.head_ref.as_deref(), Some("feat/x"));
        assert_eq!(run.base_ref.as_deref(), Some("main"));
        assert_eq!(run.event["action"], "synchronize");
        assert_eq!(
            run.event["pull_request"]["head"]["repo"]["full_name"],
            "someone/demo"
        );
        assert_eq!(run.event["pull_request"]["base"]["sha"], "3".repeat(40));
        assert_eq!(check_sha(&event), "2".repeat(40));
    }
}

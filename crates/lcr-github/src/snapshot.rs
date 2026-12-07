//! Foto del estado de un repo (ramas, tags y pull requests abiertos) y los eventos que salen de
//! comparar dos fotos. Es lógica pura: el sondeo HTTP la rellena y aquí solo se compara.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Un pull request abierto tal como lo ve el sondeo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub head_ref: String,
    pub head_sha: String,
    /// `dueño/repo` de donde viene la rama; `None` si el fork ya no existe.
    pub head_repo: Option<String>,
    pub base_ref: String,
    pub base_sha: String,
}

impl PullRequest {
    /// Si viene de otro repo. A estos nunca se les dan secretos ni token con permisos (ni la
    /// caché de dependencias, ADR 0011): el código lo ha escrito alguien de fuera.
    pub fn is_from_fork(&self, repository: &str) -> bool {
        self.head_repo
            .as_deref()
            .is_none_or(|head| !head.eq_ignore_ascii_case(repository))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSnapshot {
    pub default_branch: String,
    /// Rama → SHA de su punta.
    pub branches: BTreeMap<String, String>,
    /// Tag → SHA al que apunta (el objeto tag si es anotado).
    pub tags: BTreeMap<String, String>,
    pub pulls: BTreeMap<u64, PullRequest>,
    /// Pull requests que estaban abiertos y se cerraron: si vuelven, es un `reopened`.
    pub closed_pulls: BTreeSet<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestAction {
    Opened,
    Synchronize,
    Reopened,
}

impl PullRequestAction {
    pub fn as_str(self) -> &'static str {
        match self {
            PullRequestAction::Opened => "opened",
            PullRequestAction::Synchronize => "synchronize",
            PullRequestAction::Reopened => "reopened",
        }
    }
}

/// Lo que ha pasado en el repo entre dos sondeos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoEvent {
    Push {
        /// `refs/heads/...` o `refs/tags/...`.
        git_ref: String,
        /// SHA anterior; `None` si la ref es nueva.
        before: Option<String>,
        after: String,
    },
    PullRequest {
        action: PullRequestAction,
        pull: PullRequest,
    },
}

impl RepoSnapshot {
    /// Eventos de `self` (lo anterior) a `next`, y la foto que hay que guardar (`next` con el
    /// registro de pull requests cerrados al día). Las ramas y tags borrados no disparan nada,
    /// igual que en GitHub Actions.
    pub fn advance(&self, mut next: RepoSnapshot) -> (Vec<RepoEvent>, RepoSnapshot) {
        let mut events = Vec::new();
        push_events(&self.branches, &next.branches, "refs/heads/", &mut events);
        push_events(&self.tags, &next.tags, "refs/tags/", &mut events);

        let mut closed = self.closed_pulls.clone();
        for (number, pull) in &next.pulls {
            let action = match self.pulls.get(number) {
                Some(previous) if previous.head_sha == pull.head_sha => continue,
                Some(_) => PullRequestAction::Synchronize,
                None if closed.remove(number) => PullRequestAction::Reopened,
                None => PullRequestAction::Opened,
            };
            events.push(RepoEvent::PullRequest {
                action,
                pull: pull.clone(),
            });
        }
        closed.extend(
            self.pulls
                .keys()
                .filter(|number| !next.pulls.contains_key(number)),
        );
        next.closed_pulls = closed;
        (events, next)
    }
}

fn push_events(
    previous: &BTreeMap<String, String>,
    next: &BTreeMap<String, String>,
    prefix: &str,
    events: &mut Vec<RepoEvent>,
) {
    for (name, sha) in next {
        let before = previous.get(name);
        if before == Some(sha) {
            continue;
        }
        events.push(RepoEvent::Push {
            git_ref: format!("{prefix}{name}"),
            before: before.cloned(),
            after: sha.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(number: u64, sha: &str) -> PullRequest {
        PullRequest {
            number,
            head_ref: format!("feat/{number}"),
            head_sha: sha.to_owned(),
            head_repo: Some("juanmmm21/demo".to_owned()),
            base_ref: "main".to_owned(),
            base_sha: "base".to_owned(),
        }
    }

    fn snapshot(
        branches: &[(&str, &str)],
        tags: &[(&str, &str)],
        pulls: &[PullRequest],
    ) -> RepoSnapshot {
        let map = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(name, sha)| ((*name).to_owned(), (*sha).to_owned()))
                .collect()
        };
        RepoSnapshot {
            default_branch: "main".to_owned(),
            branches: map(branches),
            tags: map(tags),
            pulls: pulls
                .iter()
                .map(|pull| (pull.number, pull.clone()))
                .collect(),
            closed_pulls: BTreeSet::new(),
        }
    }

    #[test]
    fn pushes_are_new_or_moved_refs() {
        let old = snapshot(
            &[("main", "a1"), ("gone", "g1"), ("same", "s1")],
            &[("v1", "t1")],
            &[],
        );
        let new = snapshot(
            &[("main", "a2"), ("new", "n1"), ("same", "s1")],
            &[("v1", "t1"), ("v2", "t2")],
            &[],
        );
        let (events, _) = old.advance(new);
        assert_eq!(
            events,
            vec![
                RepoEvent::Push {
                    git_ref: "refs/heads/main".to_owned(),
                    before: Some("a1".to_owned()),
                    after: "a2".to_owned(),
                },
                RepoEvent::Push {
                    git_ref: "refs/heads/new".to_owned(),
                    before: None,
                    after: "n1".to_owned(),
                },
                RepoEvent::Push {
                    git_ref: "refs/tags/v2".to_owned(),
                    before: None,
                    after: "t2".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn pull_requests_open_synchronize_close_and_reopen() {
        let empty = snapshot(&[], &[], &[]);
        let (events, opened) = empty.advance(snapshot(&[], &[], &[pull(1, "h1"), pull(2, "x")]));
        let actions: Vec<_> = events
            .iter()
            .map(|event| match event {
                RepoEvent::PullRequest { action, pull } => (pull.number, *action),
                RepoEvent::Push { .. } => (0, PullRequestAction::Opened),
            })
            .collect();
        assert_eq!(
            actions,
            vec![
                (1, PullRequestAction::Opened),
                (2, PullRequestAction::Opened)
            ]
        );

        let (events, moved) = opened.advance(snapshot(&[], &[], &[pull(1, "h2"), pull(2, "x")]));
        assert_eq!(
            events,
            vec![RepoEvent::PullRequest {
                action: PullRequestAction::Synchronize,
                pull: pull(1, "h2"),
            }]
        );

        let (events, closed) = moved.advance(snapshot(&[], &[], &[pull(2, "x")]));
        assert!(events.is_empty());
        assert!(closed.closed_pulls.contains(&1));

        let (events, reopened) = closed.advance(snapshot(&[], &[], &[pull(1, "h2"), pull(2, "x")]));
        assert_eq!(
            events,
            vec![RepoEvent::PullRequest {
                action: PullRequestAction::Reopened,
                pull: pull(1, "h2"),
            }]
        );
        assert!(reopened.closed_pulls.is_empty());
    }

    #[test]
    fn forks_are_told_apart() {
        let mut from_fork = pull(3, "f");
        assert!(!from_fork.is_from_fork("JuanMMM21/Demo"));
        from_fork.head_repo = Some("someone/demo".to_owned());
        assert!(from_fork.is_from_fork("juanmmm21/demo"));
        from_fork.head_repo = None;
        assert!(from_fork.is_from_fork("juanmmm21/demo"));
    }
}

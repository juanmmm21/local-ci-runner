//! Si un evento de GitHub dispara un workflow según su `on:`: tipos de actividad, ramas, tags y
//! ficheros cambiados, con las reglas de la documentación de GitHub.

use std::fmt;

use crate::error::WorkflowError;
use crate::filter::PatternList;
use crate::model::{EventFilter, Triggers};

/// GitHub solo mira los primeros 300 ficheros del diff: si lo que coincide está más allá, el
/// workflow no corre.
pub const MAX_FILTERED_FILES: usize = 300;

/// Tipos de `pull_request` y `pull_request_target` cuando el workflow no pone `types`.
pub const DEFAULT_PULL_REQUEST_TYPES: &[&str] = &["opened", "synchronize", "reopened"];

/// Frases que, en el mensaje del commit, hacen que GitHub no lance los workflows de `push` ni de
/// `pull_request` (en este último, las del commit de la punta de la rama).
pub const SKIP_CI_PHRASES: &[&str] = &[
    "[skip ci]",
    "[ci skip]",
    "[no ci]",
    "[skip actions]",
    "[actions skip]",
];

/// La instrucción de saltarse la CI que lleva un mensaje de commit, si lleva alguna: una de
/// [`SKIP_CI_PHRASES`] en cualquier sitio, o el trailer `skip-checks: true` en el último
/// párrafo. GitHub no distingue mayúsculas en ninguna de las dos.
pub fn skip_instruction(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    if let Some(phrase) = SKIP_CI_PHRASES
        .iter()
        .find(|phrase| lower.contains(*phrase))
    {
        return Some((*phrase).to_owned());
    }
    let trimmed = lower.trim_end();
    let last_paragraph = trimmed
        .rsplit_once("\n\n")
        .map_or(trimmed, |(_, paragraph)| paragraph);
    // Sin cuerpo no hay trailers: un asunto que diga «skip-checks: true» no cuenta.
    if last_paragraph.len() == trimmed.len() {
        return None;
    }
    last_paragraph
        .lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(key, value)| key.trim() == "skip-checks" && value.trim() == "true")
        .then(|| "skip-checks: true".to_owned())
}

/// Lo que se sabe del evento para decidir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerEvent<'a> {
    /// `push`, `pull_request`, `workflow_dispatch`...
    pub name: &'a str,
    /// Tipo de actividad (`opened`, `synchronize`...), si el evento lo tiene.
    pub action: Option<&'a str>,
    /// En `push`, la ref empujada (`refs/heads/main`, `refs/tags/v1`); en `pull_request`, la
    /// rama base.
    pub git_ref: Option<&'a str>,
    /// Ficheros cambiados; `None` si no se pudieron saber.
    pub changed_files: Option<&'a [String]>,
}

impl<'a> TriggerEvent<'a> {
    pub fn push(git_ref: &'a str, changed_files: Option<&'a [String]>) -> Self {
        Self {
            name: "push",
            action: None,
            git_ref: Some(git_ref),
            changed_files,
        }
    }

    pub fn pull_request(
        action: &'a str,
        base_ref: &'a str,
        changed_files: Option<&'a [String]>,
    ) -> Self {
        Self {
            name: "pull_request",
            action: Some(action),
            git_ref: Some(base_ref),
            changed_files,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerDecision {
    Run,
    Skip(SkipReason),
}

/// Por qué un evento no dispara el workflow; va al log del sondeo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    EventNotListed,
    ActivityType(String),
    Branch(String),
    Tag(String),
    /// Una ref que no es ni rama ni tag (`refs/notes/...`).
    OtherRef(String),
    /// Ningún fichero cambiado pasa `paths`/`paths-ignore`.
    Paths,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkipReason::EventNotListed => write!(formatter, "the event is not in `on:`"),
            SkipReason::ActivityType(action) => {
                write!(formatter, "activity type `{action}` is not in `types`")
            }
            SkipReason::Branch(branch) => {
                write!(
                    formatter,
                    "branch `{branch}` does not pass the branch filters"
                )
            }
            SkipReason::Tag(tag) => write!(formatter, "tag `{tag}` does not pass the tag filters"),
            SkipReason::OtherRef(git_ref) => {
                write!(formatter, "`{git_ref}` is neither a branch nor a tag")
            }
            SkipReason::Paths => write!(formatter, "no changed file passes the path filters"),
        }
    }
}

enum PushedRef<'a> {
    Branch(&'a str),
    Tag(&'a str),
}

impl Triggers {
    /// Decide si `event` dispara el workflow. Solo falla si un patrón está roto, cosa que
    /// `parse_workflow` ya rechaza; el error lleva la ruta del campo.
    ///
    /// Con ficheros cambiados desconocidos los filtros de rutas no frenan: es mejor correr de
    /// más que dejar un commit sin CI.
    pub fn decide(&self, event: &TriggerEvent<'_>) -> Result<TriggerDecision, WorkflowError> {
        let Some(filter) = self.get(event.name) else {
            return Ok(TriggerDecision::Skip(SkipReason::EventNotListed));
        };
        let path = format!("on.{}", event.name);
        if let Some(action) = event.action
            && !accepts_type(event.name, filter, action)
        {
            return Ok(TriggerDecision::Skip(SkipReason::ActivityType(
                action.to_owned(),
            )));
        }
        match event.name {
            "push" => decide_push(filter, event, &path),
            "pull_request" | "pull_request_target" => decide_pull_request(filter, event, &path),
            _ => Ok(TriggerDecision::Run),
        }
    }
}

fn accepts_type(event: &str, filter: &EventFilter, action: &str) -> bool {
    match &filter.types {
        Some(types) => types.iter().any(|kind| kind == action),
        None if matches!(event, "pull_request" | "pull_request_target") => {
            DEFAULT_PULL_REQUEST_TYPES.contains(&action)
        }
        None => true,
    }
}

fn decide_push(
    filter: &EventFilter,
    event: &TriggerEvent<'_>,
    path: &str,
) -> Result<TriggerDecision, WorkflowError> {
    let git_ref = event.git_ref.unwrap_or_default();
    let pushed = if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
        PushedRef::Branch(branch)
    } else if let Some(tag) = git_ref.strip_prefix("refs/tags/") {
        PushedRef::Tag(tag)
    } else {
        return Ok(TriggerDecision::Skip(SkipReason::OtherRef(
            git_ref.to_owned(),
        )));
    };
    let has_branch_filter = filter.branches.is_some() || filter.branches_ignore.is_some();
    let has_tag_filter = filter.tags.is_some() || filter.tags_ignore.is_some();
    match pushed {
        PushedRef::Branch(branch) => {
            // Con solo filtros de tags, los pushes de ramas no cuentan (y al revés).
            let passes = !(has_tag_filter && !has_branch_filter)
                && passes_include_ignore(
                    filter.branches.as_deref(),
                    filter.branches_ignore.as_deref(),
                    branch,
                    path,
                    ("branches", "branches-ignore"),
                )?;
            if !passes {
                return Ok(TriggerDecision::Skip(SkipReason::Branch(branch.to_owned())));
            }
            decide_paths(filter, event.changed_files, path)
        }
        // GitHub no evalúa los filtros de rutas en los pushes de tags.
        PushedRef::Tag(tag) => {
            let passes = !(has_branch_filter && !has_tag_filter)
                && passes_include_ignore(
                    filter.tags.as_deref(),
                    filter.tags_ignore.as_deref(),
                    tag,
                    path,
                    ("tags", "tags-ignore"),
                )?;
            Ok(if passes {
                TriggerDecision::Run
            } else {
                TriggerDecision::Skip(SkipReason::Tag(tag.to_owned()))
            })
        }
    }
}

fn decide_pull_request(
    filter: &EventFilter,
    event: &TriggerEvent<'_>,
    path: &str,
) -> Result<TriggerDecision, WorkflowError> {
    let base = event.git_ref.unwrap_or_default();
    let base = base.strip_prefix("refs/heads/").unwrap_or(base);
    let passes = passes_include_ignore(
        filter.branches.as_deref(),
        filter.branches_ignore.as_deref(),
        base,
        path,
        ("branches", "branches-ignore"),
    )?;
    if !passes {
        return Ok(TriggerDecision::Skip(SkipReason::Branch(base.to_owned())));
    }
    decide_paths(filter, event.changed_files, path)
}

fn passes_include_ignore(
    include: Option<&[String]>,
    ignore: Option<&[String]>,
    name: &str,
    path: &str,
    keys: (&str, &str),
) -> Result<bool, WorkflowError> {
    if let Some(patterns) = include
        && !compile(patterns, path, keys.0)?.matches(name)
    {
        return Ok(false);
    }
    if let Some(patterns) = ignore
        && compile(patterns, path, keys.1)?.matches(name)
    {
        return Ok(false);
    }
    Ok(true)
}

fn decide_paths(
    filter: &EventFilter,
    changed_files: Option<&[String]>,
    path: &str,
) -> Result<TriggerDecision, WorkflowError> {
    let Some(files) = changed_files else {
        return Ok(TriggerDecision::Run);
    };
    let considered = &files[..files.len().min(MAX_FILTERED_FILES)];
    let passes = if let Some(patterns) = &filter.paths {
        let list = compile(patterns, path, "paths")?;
        considered.iter().any(|file| list.matches(file))
    } else if let Some(patterns) = &filter.paths_ignore {
        let list = compile(patterns, path, "paths-ignore")?;
        considered.iter().any(|file| !list.matches(file))
    } else {
        true
    };
    Ok(if passes {
        TriggerDecision::Run
    } else {
        TriggerDecision::Skip(SkipReason::Paths)
    })
}

pub(crate) fn compile(
    patterns: &[String],
    path: &str,
    key: &str,
) -> Result<PatternList, WorkflowError> {
    PatternList::parse(patterns).map_err(|(index, error)| WorkflowError::Invalid {
        path: format!("{path}.{key}[{index}]"),
        message: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::parse_workflow;

    #[test]
    fn skip_ci_phrases_and_the_skip_checks_trailer_are_found() {
        assert_eq!(
            skip_instruction("docs(readme): typo [skip ci]").as_deref(),
            Some("[skip ci]")
        );
        assert_eq!(
            skip_instruction("chore: bump\n\nreason [Actions Skip] here").as_deref(),
            Some("[actions skip]")
        );
        assert_eq!(
            skip_instruction("feat: x\n\nbody\n\nSigned-off-by: a\nskip-checks: true\n").as_deref(),
            Some("skip-checks: true")
        );
        assert_eq!(skip_instruction("skip-checks: true"), None);
        assert_eq!(
            skip_instruction("feat: x\n\nskip-checks: true\n\nmore text"),
            None
        );
        assert_eq!(skip_instruction("fix: skip ci when asked"), None);
        assert_eq!(skip_instruction("feat: x\n\nskip-checks: false"), None);
    }

    fn triggers(on: &str) -> Triggers {
        let yaml = format!(
            "on:\n{on}\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n"
        );
        parse_workflow(&yaml).unwrap().on
    }

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn runs(triggers: &Triggers, event: TriggerEvent<'_>) -> bool {
        triggers.decide(&event).unwrap() == TriggerDecision::Run
    }

    #[test]
    fn events_not_listed_are_skipped() {
        let on = triggers("  push:");
        let event = TriggerEvent::pull_request("opened", "main", None);
        assert_eq!(
            on.decide(&event).unwrap(),
            TriggerDecision::Skip(SkipReason::EventNotListed)
        );
        assert!(runs(&on, TriggerEvent::push("refs/heads/anything", None)));
        assert!(runs(&on, TriggerEvent::push("refs/tags/v1", None)));
        assert!(!runs(&on, TriggerEvent::push("refs/notes/commits", None)));
    }

    #[test]
    fn branch_and_tag_filters_split_the_pushes() {
        // bplus-tree-native-wheels.yml
        let on = triggers("  push:\n    branches: [main, \"feat/**\"]\n    tags: [\"v*\"]");
        assert!(runs(&on, TriggerEvent::push("refs/heads/main", None)));
        assert!(runs(&on, TriggerEvent::push("refs/heads/feat/a/b", None)));
        assert!(!runs(&on, TriggerEvent::push("refs/heads/fix/x", None)));
        assert!(runs(&on, TriggerEvent::push("refs/tags/v1.2.0", None)));
        assert!(!runs(&on, TriggerEvent::push("refs/tags/nightly", None)));

        let only_tags = triggers("  push:\n    tags: [\"v*\"]");
        assert!(!runs(
            &only_tags,
            TriggerEvent::push("refs/heads/main", None)
        ));
        assert!(runs(&only_tags, TriggerEvent::push("refs/tags/v2", None)));

        let only_branches = triggers("  push:\n    branches-ignore: [\"wip/**\"]");
        assert!(!runs(
            &only_branches,
            TriggerEvent::push("refs/tags/v2", None)
        ));
        assert!(runs(
            &only_branches,
            TriggerEvent::push("refs/heads/main", None)
        ));
        assert!(!runs(
            &only_branches,
            TriggerEvent::push("refs/heads/wip/x", None)
        ));
    }

    #[test]
    fn paths_ignore_needs_one_file_outside() {
        // fleet-ci.yml
        let on = triggers(
            "  push:\n    branches: [main]\n    paths-ignore: [\"**.md\", \"docs/**\", \"LICENSE\"]",
        );
        let docs = files(&["README.md", "docs/a/b.txt", "LICENSE"]);
        let code = files(&["README.md", "src/main.rs"]);
        assert_eq!(
            on.decide(&TriggerEvent::push("refs/heads/main", Some(&docs)))
                .unwrap(),
            TriggerDecision::Skip(SkipReason::Paths)
        );
        assert!(runs(
            &on,
            TriggerEvent::push("refs/heads/main", Some(&code))
        ));
        assert!(runs(&on, TriggerEvent::push("refs/heads/main", None)));
        // Rama y rutas tienen que pasar las dos.
        assert!(!runs(
            &on,
            TriggerEvent::push("refs/heads/dev", Some(&code))
        ));
    }

    #[test]
    fn paths_only_look_at_the_first_300_files() {
        let on = triggers("  push:\n    paths: [\"src/**\"]");
        let mut many: Vec<String> = (0..MAX_FILTERED_FILES)
            .map(|index| format!("assets/{index}.png"))
            .collect();
        many.push("src/lib.rs".to_owned());
        assert!(!runs(
            &on,
            TriggerEvent::push("refs/heads/main", Some(&many))
        ));
        many.insert(0, "src/main.rs".to_owned());
        assert!(runs(
            &on,
            TriggerEvent::push("refs/heads/main", Some(&many))
        ));
    }

    #[test]
    fn tag_pushes_ignore_path_filters() {
        let on = triggers("  push:\n    tags: [\"v*\"]\n    paths: [\"src/**\"]");
        let docs = files(&["README.md"]);
        assert!(runs(&on, TriggerEvent::push("refs/tags/v1", Some(&docs))));
    }

    #[test]
    fn pull_requests_filter_types_base_branch_and_paths() {
        let on = triggers(
            "  pull_request:\n    branches: [main]\n    paths: [\"src/**\", \"!src/generated/**\"]",
        );
        let code = files(&["src/lib.rs"]);
        let generated = files(&["src/generated/api.rs"]);
        assert!(runs(
            &on,
            TriggerEvent::pull_request("opened", "main", Some(&code))
        ));
        assert!(runs(
            &on,
            TriggerEvent::pull_request("synchronize", "refs/heads/main", Some(&code))
        ));
        assert!(!runs(
            &on,
            TriggerEvent::pull_request("opened", "main", Some(&generated))
        ));
        assert!(!runs(
            &on,
            TriggerEvent::pull_request("opened", "dev", Some(&code))
        ));
        assert_eq!(
            on.decide(&TriggerEvent::pull_request("labeled", "main", Some(&code)))
                .unwrap(),
            TriggerDecision::Skip(SkipReason::ActivityType("labeled".to_owned()))
        );

        let labeled = triggers("  pull_request:\n    types: [labeled]");
        assert!(runs(
            &labeled,
            TriggerEvent::pull_request("labeled", "main", None)
        ));
        assert!(!runs(
            &labeled,
            TriggerEvent::pull_request("opened", "main", None)
        ));
    }

    #[test]
    fn broken_patterns_fail_the_parse_with_their_path() {
        let yaml = "on:\n  push:\n    paths: [\"src/**\", \"[oops\"]\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n";
        let error = parse_workflow(yaml).unwrap_err().to_string();
        assert!(error.starts_with("on.push.paths[1]: "), "{error}");
        let negated = "on:\n  pull_request:\n    branches: [\"!main\"]\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n";
        let error = parse_workflow(negated).unwrap_err().to_string();
        assert!(
            error.starts_with("on.pull_request.branches[0]: "),
            "{error}"
        );
    }

    #[test]
    fn empty_lists_match_nothing() {
        let on = triggers("  push:\n    branches: []");
        assert!(!runs(&on, TriggerEvent::push("refs/heads/main", None)));
    }

    #[test]
    fn other_events_only_check_types() {
        let on = triggers("  workflow_dispatch:\n  release:\n    types: [published]");
        let dispatch = TriggerEvent {
            name: "workflow_dispatch",
            action: None,
            git_ref: Some("refs/heads/main"),
            changed_files: None,
        };
        assert!(runs(&on, dispatch));
        let release = |action| TriggerEvent {
            name: "release",
            action: Some(action),
            git_ref: None,
            changed_files: None,
        };
        assert!(runs(&on, release("published")));
        assert!(!runs(&on, release("created")));
    }
}

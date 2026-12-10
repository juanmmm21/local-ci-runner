//! Cuánto se fía el demonio del código de una ejecución (ADR 0026): de eso depende que reciba
//! los secretos del repo y un token con escritura. Lógica pura.

/// De quién es el código que va a correr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Push o pull request desde una rama del propio repo.
    Trusted,
    /// Pull request desde un fork: código de alguien de fuera.
    Fork,
    /// Rama de Dependabot: código que trae una dependencia nueva que nadie ha revisado aún.
    Dependabot,
}

impl Trust {
    /// `git_ref` es la ref de la ejecución (`refs/heads/x` o `refs/pull/N/merge`) y `head_ref`
    /// la rama del pull request. Como el sondeo no sabe quién empujó (sin webhooks no hay
    /// `actor`), Dependabot se reconoce por sus ramas, que siempre empiezan por `dependabot`:
    /// una rama humana con ese nombre solo pierde los secretos, nunca gana nada.
    pub fn of(from_fork: bool, git_ref: &str, head_ref: Option<&str>) -> Self {
        if from_fork {
            return Trust::Fork;
        }
        let branch = head_ref.or_else(|| git_ref.strip_prefix("refs/heads/"));
        if branch.is_some_and(|branch| branch.starts_with("dependabot")) {
            return Trust::Dependabot;
        }
        Trust::Trusted
    }

    /// Si monta la caché de dependencias del repo, que es una para todas las ramas: lo que deje
    /// un job no fiable lo restauraría después `main`, con secretos (ADR 0011).
    pub fn shares_dependency_cache(self) -> bool {
        self == Trust::Trusted
    }

    /// GitHub les da un `GITHUB_TOKEN` de solo lectura.
    pub fn read_only_token(self) -> bool {
        self != Trust::Trusted
    }

    /// Por qué no recibe secretos (GitHub no da los de Actions a forks ni a Dependabot), para
    /// el log y el check; `None` si los recibe.
    pub fn withheld_reason(self) -> Option<&'static str> {
        match self {
            Trust::Trusted => None,
            Trust::Fork => Some("pull request from a fork"),
            Trust::Dependabot => Some("Dependabot branch"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_branches_of_the_repository_are_trusted() {
        assert_eq!(Trust::of(false, "refs/heads/main", None), Trust::Trusted);
        assert_eq!(Trust::of(false, "refs/tags/v1.0", None), Trust::Trusted);
        assert_eq!(
            Trust::of(false, "refs/pull/3/merge", Some("feature")),
            Trust::Trusted
        );
        assert_eq!(
            Trust::of(true, "refs/pull/3/merge", Some("main")),
            Trust::Fork
        );
        assert_eq!(
            Trust::of(
                false,
                "refs/pull/4/merge",
                Some("dependabot/cargo/serde-1.0.200")
            ),
            Trust::Dependabot
        );
        assert_eq!(
            Trust::of(false, "refs/heads/dependabot-npm_and_yarn-x", None),
            Trust::Dependabot
        );
        // Un tag con ese nombre no es una rama de Dependabot.
        assert_eq!(
            Trust::of(false, "refs/tags/dependabot", None),
            Trust::Trusted
        );
    }

    #[test]
    fn untrusted_code_gets_no_secrets_and_a_read_only_token() {
        assert!(!Trust::Trusted.read_only_token());
        assert!(Trust::Trusted.shares_dependency_cache());
        assert_eq!(Trust::Trusted.withheld_reason(), None);
        for trust in [Trust::Fork, Trust::Dependabot] {
            assert!(trust.read_only_token());
            assert!(!trust.shares_dependency_cache());
            assert!(trust.withheld_reason().is_some());
        }
    }
}

//! Permisos del token de cada job. GitHub calcula los de `GITHUB_TOKEN` a partir del bloque
//! `permissions:` del job (o del workflow); aquí se traducen a permisos de la GitHub App y se
//! recortan a lo que la instalación tiene, porque pedir más hace que GitHub rechace el token
//! entero. Todo lo que se cae o se rebaja se devuelve para poder contarlo en el check.

use std::collections::BTreeMap;

use lcr_workflow::Permissions;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    None,
    Read,
    Write,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::None => "none",
            Access::Read => "read",
            Access::Write => "write",
        }
    }

    fn parse_requested(text: &str) -> Option<Self> {
        match text {
            "none" => Some(Access::None),
            "read" => Some(Access::Read),
            "write" => Some(Access::Write),
            _ => None,
        }
    }

    /// Lo que GitHub dice que tiene la instalación. `admin` solo existe en permisos que un
    /// workflow no puede pedir, así que para recortar equivale a `write`.
    fn parse_granted(text: &str) -> Self {
        match text {
            "read" => Access::Read,
            "write" | "admin" => Access::Write,
            _ => Access::None,
        }
    }
}

/// Lo que GitHub da cuando ni el job ni el workflow dicen nada, con la opción restringida que
/// trae por defecto cualquier repositorio nuevo: leer el código y los paquetes.
pub const DEFAULT_JOB_PERMISSIONS: &[(&str, Access)] =
    &[("contents", Access::Read), ("packages", Access::Read)];

/// Ámbitos de `permissions:` de un workflow y su permiso equivalente en una GitHub App.
const SCOPES: &[(&str, &str)] = &[
    ("actions", "actions"),
    ("attestations", "attestations"),
    ("checks", "checks"),
    ("contents", "contents"),
    ("deployments", "deployments"),
    ("discussions", "discussions"),
    ("issues", "issues"),
    ("packages", "packages"),
    ("pages", "pages"),
    ("pull-requests", "pull_requests"),
    ("repository-projects", "repository_projects"),
    ("security-events", "security_events"),
    ("statuses", "statuses"),
];

/// Ámbitos válidos en un workflow que un token de App no puede llevar: `id-token` es OIDC
/// (lo firma el propio GitHub para cada job) y `models` es GitHub Models.
const SCOPES_WITHOUT_APP_EQUIVALENT: &[&str] = &["id-token", "models"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    /// El ámbito no existe en GitHub Actions.
    UnknownScope,
    /// El valor no es `read`, `write` ni `none`.
    InvalidAccess(String),
    /// Existe en Actions pero un token de App no puede llevarlo.
    NoAppEquivalent,
    /// La instalación de la App no tiene tanto; `granted` es lo que se queda.
    NotGrantedToApp { requested: Access, granted: Access },
    /// Pedía escritura, pero el código no es de confianza (pull request de un fork o rama de
    /// Dependabot): se queda en lectura.
    UntrustedReadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedPermission {
    /// Como se escribió en el workflow (`pull-requests`, `id-token`...).
    pub scope: String,
    pub reason: DropReason,
}

impl std::fmt::Display for DroppedPermission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scope = &self.scope;
        match &self.reason {
            DropReason::UnknownScope => write!(formatter, "`{scope}` is not a known permission"),
            DropReason::InvalidAccess(value) => write!(
                formatter,
                "`{scope}: {value}` is not valid (expected read, write or none)"
            ),
            DropReason::NoAppEquivalent => write!(
                formatter,
                "`{scope}` is not supported: a GitHub App token cannot carry it"
            ),
            DropReason::NotGrantedToApp { requested, granted } => write!(
                formatter,
                "`{scope}: {}` lowered to `{}`: the GitHub App installation does not have more",
                requested.as_str(),
                granted.as_str()
            ),
            DropReason::UntrustedReadOnly => write!(
                formatter,
                "`{scope}: write` lowered to `read`: pull requests from forks and Dependabot get a read-only token"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobTokenPermissions {
    /// Permisos de App (`pull_requests`, no `pull-requests`) que llevará el token, sin `none`.
    pub granted: BTreeMap<String, Access>,
    pub dropped: Vec<DroppedPermission>,
}

impl JobTokenPermissions {
    /// El cuerpo `permissions` de la petición del token. `metadata: read` va siempre: GitHub lo
    /// concede igualmente y así un job sin permisos nunca manda un mapa vacío, que GitHub
    /// interpretaría como «todos los de la instalación».
    pub fn request_body(&self) -> BTreeMap<String, String> {
        let mut body: BTreeMap<String, String> = self
            .granted
            .iter()
            .map(|(name, access)| (name.clone(), access.as_str().to_owned()))
            .collect();
        body.insert("metadata".to_owned(), "read".to_owned());
        body
    }

    /// Deja todo en lectura, como el `GITHUB_TOKEN` que GitHub da a los pull requests que
    /// vienen de un fork: el código lo ha escrito alguien de fuera y no debe poder escribir en el
    /// repo. Cada permiso rebajado queda en `dropped` para contarlo en el check.
    pub fn restrict_to_read(&mut self) {
        for (name, access) in &mut self.granted {
            if *access == Access::Write {
                *access = Access::Read;
                self.dropped.push(DroppedPermission {
                    scope: name.replace('_', "-"),
                    reason: DropReason::UntrustedReadOnly,
                });
            }
        }
    }
}

/// Permisos del token de un job: los del job si los declara, si no los del workflow y, si
/// tampoco, [`DEFAULT_JOB_PERMISSIONS`]; recortados a `installation` (los permisos de la
/// instalación de la App tal como los da la API).
pub fn job_token_permissions(
    workflow: Option<&Permissions>,
    job: Option<&Permissions>,
    installation: &BTreeMap<String, String>,
) -> JobTokenPermissions {
    let mut requested: Vec<(String, Access)> = Vec::new();
    let mut result = JobTokenPermissions::default();
    match job.or(workflow) {
        None => requested.extend(
            DEFAULT_JOB_PERMISSIONS
                .iter()
                .map(|(scope, access)| ((*scope).to_owned(), *access)),
        ),
        Some(Permissions::ReadAll) => requested.extend(
            SCOPES
                .iter()
                .map(|(scope, _)| ((*scope).to_owned(), Access::Read)),
        ),
        Some(Permissions::WriteAll) => requested.extend(
            SCOPES
                .iter()
                .map(|(scope, _)| ((*scope).to_owned(), Access::Write)),
        ),
        Some(Permissions::Scoped(scopes)) => {
            for (scope, value) in scopes {
                match Access::parse_requested(value) {
                    Some(access) => requested.push((scope.clone(), access)),
                    None => result.dropped.push(DroppedPermission {
                        scope: scope.clone(),
                        reason: DropReason::InvalidAccess(value.clone()),
                    }),
                }
            }
        }
    }

    for (scope, access) in requested {
        if access == Access::None {
            continue;
        }
        let Some(app_name) = app_permission_name(&scope) else {
            let reason = if SCOPES_WITHOUT_APP_EQUIVALENT.contains(&scope.as_str()) {
                DropReason::NoAppEquivalent
            } else {
                DropReason::UnknownScope
            };
            result.dropped.push(DroppedPermission { scope, reason });
            continue;
        };
        let available = installation
            .get(app_name)
            .map_or(Access::None, |value| Access::parse_granted(value));
        let granted = access.min(available);
        if granted < access {
            result.dropped.push(DroppedPermission {
                scope: scope.clone(),
                reason: DropReason::NotGrantedToApp {
                    requested: access,
                    granted,
                },
            });
        }
        if granted > Access::None {
            result.granted.insert(app_name.to_owned(), granted);
        }
    }
    result
}

fn app_permission_name(scope: &str) -> Option<&'static str> {
    SCOPES
        .iter()
        .find(|(workflow_scope, _)| *workflow_scope == scope)
        .map(|(_, app_name)| *app_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn installation(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, access)| ((*name).to_owned(), (*access).to_owned()))
            .collect()
    }

    fn scoped(pairs: &[(&str, &str)]) -> Permissions {
        Permissions::Scoped(
            pairs
                .iter()
                .map(|(scope, access)| ((*scope).to_owned(), (*access).to_owned()))
                .collect::<IndexMap<_, _>>(),
        )
    }

    fn granted(pairs: &[(&str, Access)]) -> BTreeMap<String, Access> {
        pairs
            .iter()
            .map(|(name, access)| ((*name).to_owned(), *access))
            .collect()
    }

    /// La App tal como la pide la guía del README.
    fn usual_app() -> BTreeMap<String, String> {
        installation(&[
            ("checks", "write"),
            ("contents", "read"),
            ("metadata", "read"),
            ("actions", "read"),
        ])
    }

    #[test]
    fn without_permissions_the_job_gets_the_restricted_default_trimmed_to_the_app() {
        let result = job_token_permissions(None, None, &usual_app());
        assert_eq!(result.granted, granted(&[("contents", Access::Read)]));
        assert_eq!(
            result.dropped,
            vec![DroppedPermission {
                scope: "packages".to_owned(),
                reason: DropReason::NotGrantedToApp {
                    requested: Access::Read,
                    granted: Access::None
                },
            }]
        );
    }

    #[test]
    fn the_job_block_replaces_the_workflow_block() {
        let workflow = scoped(&[("contents", "read"), ("checks", "write")]);
        let job = scoped(&[("actions", "read")]);
        let result = job_token_permissions(Some(&workflow), Some(&job), &usual_app());
        assert_eq!(result.granted, granted(&[("actions", Access::Read)]));
        assert!(result.dropped.is_empty());

        let result = job_token_permissions(Some(&workflow), None, &usual_app());
        assert_eq!(
            result.granted,
            granted(&[("contents", Access::Read), ("checks", Access::Write)])
        );
    }

    #[test]
    fn write_is_lowered_to_what_the_installation_has_and_reported() {
        let job = scoped(&[("contents", "write"), ("pull-requests", "write")]);
        let app = installation(&[("contents", "read"), ("pull_requests", "write")]);
        let result = job_token_permissions(None, Some(&job), &app);
        assert_eq!(
            result.granted,
            granted(&[("contents", Access::Read), ("pull_requests", Access::Write)])
        );
        assert_eq!(result.dropped.len(), 1);
        assert_eq!(
            result.dropped[0].to_string(),
            "`contents: write` lowered to `read`: the GitHub App installation does not have more"
        );
    }

    #[test]
    fn id_token_unknown_scopes_and_bad_values_are_reported_not_granted() {
        let job = scoped(&[
            ("id-token", "write"),
            ("telepathy", "read"),
            ("contents", "maybe"),
            ("checks", "none"),
        ]);
        let result = job_token_permissions(None, Some(&job), &usual_app());
        assert!(result.granted.is_empty());
        let reasons: Vec<_> = result.dropped.iter().map(|d| d.reason.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                DropReason::InvalidAccess("maybe".to_owned()),
                DropReason::NoAppEquivalent,
                DropReason::UnknownScope,
            ]
        );
    }

    #[test]
    fn empty_block_means_no_permissions_but_metadata_still_goes_in_the_request() {
        let result = job_token_permissions(Some(&scoped(&[])), None, &usual_app());
        assert!(result.granted.is_empty());
        assert!(result.dropped.is_empty());
        assert_eq!(result.request_body(), installation(&[("metadata", "read")]));
    }

    #[test]
    fn read_all_and_write_all_cover_every_scope_the_app_has() {
        let read = job_token_permissions(Some(&Permissions::ReadAll), None, &usual_app());
        assert_eq!(
            read.granted,
            granted(&[
                ("actions", Access::Read),
                ("checks", Access::Read),
                ("contents", Access::Read)
            ])
        );
        let write = job_token_permissions(Some(&Permissions::WriteAll), None, &usual_app());
        assert_eq!(write.granted.get("checks"), Some(&Access::Write));
        assert_eq!(write.granted.get("contents"), Some(&Access::Read));
        assert!(!write.dropped.is_empty());
    }

    #[test]
    fn admin_in_the_installation_counts_as_write() {
        let job = scoped(&[("pages", "write")]);
        let result = job_token_permissions(None, Some(&job), &installation(&[("pages", "admin")]));
        assert_eq!(result.granted, granted(&[("pages", Access::Write)]));
        assert_eq!(
            result.request_body(),
            installation(&[("metadata", "read"), ("pages", "write")])
        );
    }

    #[test]
    fn a_fork_keeps_only_read_access() {
        let job = scoped(&[("checks", "write"), ("actions", "read")]);
        let mut result = job_token_permissions(None, Some(&job), &usual_app());
        result.restrict_to_read();
        assert_eq!(
            result.granted,
            granted(&[("actions", Access::Read), ("checks", Access::Read)])
        );
        assert_eq!(result.dropped.len(), 1);
        assert_eq!(
            result.dropped[0].to_string(),
            "`checks: write` lowered to `read`: pull requests from forks and Dependabot get a read-only token"
        );
    }
}

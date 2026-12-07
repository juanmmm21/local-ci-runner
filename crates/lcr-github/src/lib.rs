//! Lado GitHub de `local-ci-runner` (ADR 0012): autenticación de la GitHub App (JWT firmado con
//! su clave privada → token de instalación renovado antes de caducar) y el token de cada job
//! (`GITHUB_TOKEN`), limitado a su repositorio y a los permisos que pide el workflow.

mod error;
mod jwt;
mod token;

pub use error::GithubError;
pub use jwt::{APP_JWT_LIFETIME_SECS, AppCredentials, Clock, system_clock};
pub use token::{AccessToken, InstallationToken};

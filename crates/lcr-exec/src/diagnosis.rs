//! Pistas de por qué ha fallado un paso cuando la causa es una diferencia conocida entre el
//! contenedor de `lcr` y el runner alojado de GitHub.
//!
//! El error que da el propio paso (`cargo: command not found`, un `docker` que no conecta) es
//! cierto pero no dice que el motivo es el runner, no el proyecto. Esto lee la salida del paso y,
//! si falla, añade una anotación con la causa: lo no soportado se dice, no se deja adivinar.

use crate::workflow_commands::{Annotation, AnnotationLevel};

/// Cuántas pistas distintas se guardan por paso: un paso que lanza cien órdenes que no existen
/// no tiene que llenar el check de anotaciones.
const MAX_HINTS: usize = 5;

/// Causa conocida vista en la salida de un paso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureHint {
    /// El paso quiso hablar con un demonio de Docker.
    DockerDaemon,
    /// Una orden que no está en la imagen.
    MissingCommand(String),
    /// Una librería compartida que no está en la imagen.
    MissingLibrary(String),
}

impl FailureHint {
    /// Busca una causa conocida en una línea de la salida.
    pub fn detect(line: &str) -> Option<Self> {
        if line.contains("/var/run/docker.sock")
            || line.contains("Cannot connect to the Docker daemon")
        {
            return Some(Self::DockerDaemon);
        }
        if let Some(library) = missing_library(line) {
            return Some(Self::MissingLibrary(library.to_owned()));
        }
        missing_command(line).map(|command| Self::MissingCommand(command.to_owned()))
    }

    pub fn annotation(&self) -> Annotation {
        const IMAGE_GAP: &str = "GitHub's hosted runners come with many tools and libraries \
             preinstalled that the lighter image lcr runs jobs on does not have (ADR 0002): install \
             it in the workflow, or map the `runs-on` label to a fuller image with `--image`";
        let message = match self {
            Self::DockerDaemon => "this step needs a Docker daemon inside the job, which lcr does \
                 not support: jobs never get the Docker socket, because it would give them control \
                 of the whole machine"
                .to_owned(),
            Self::MissingCommand(command) => {
                format!("`{command}` is not installed in the job image. {IMAGE_GAP}")
            }
            Self::MissingLibrary(library) => {
                format!("the shared library `{library}` is missing from the job image. {IMAGE_GAP}")
            }
        };
        let level = match self {
            Self::DockerDaemon => AnnotationLevel::Error,
            Self::MissingCommand(_) | Self::MissingLibrary(_) => AnnotationLevel::Warning,
        };
        Annotation::runner(level, message)
    }
}

/// Las causas conocidas que han salido en un paso, sin repetir y en el orden en que salieron.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureHints {
    hints: Vec<FailureHint>,
}

impl FailureHints {
    pub fn observe(&mut self, line: &str) {
        if self.hints.len() >= MAX_HINTS {
            return;
        }
        if let Some(hint) = FailureHint::detect(line)
            && !self.hints.contains(&hint)
        {
            self.hints.push(hint);
        }
    }

    pub fn hints(&self) -> &[FailureHint] {
        &self.hints
    }
}

/// `…: error while loading shared libraries: libnspr4.so: cannot open shared object file…`
fn missing_library(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("error while loading shared libraries: ")?;
    let (library, _) = rest.split_once(": cannot open shared object file")?;
    let library = library.trim();
    (!library.is_empty() && !library.contains(char::is_whitespace)).then_some(library)
}

/// `bash: cargo: command not found`, `/tmp/x.sh: line 1: cargo: command not found` y el de
/// `dash`, `sh: 1: cargo: not found`.
fn missing_command(line: &str) -> Option<&str> {
    let line = line.trim_end();
    let head = line
        .strip_suffix(": command not found")
        .or_else(|| line.strip_suffix(": not found"))?;
    let (prefix, command) = head.rsplit_once(": ")?;
    // El prefijo es el shell o el script (con `line N` o el número de línea de `dash`): así no
    // se confunde con un mensaje de la propia herramienta que acabe en «not found».
    let from_shell = prefix.ends_with("sh")
        || prefix.ends_with(".sh")
        || prefix
            .rsplit_once(": ")
            .is_some_and(|(_, last)| is_line_number(last));
    let command = command.trim();
    (from_shell && !command.is_empty() && !command.contains(char::is_whitespace)).then_some(command)
}

fn is_line_number(text: &str) -> bool {
    let digits = text.strip_prefix("line ").unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn missing_commands_from_bash_scripts_and_dash() {
        for line in [
            "/github/runner_temp/step-3.sh: line 1: cargo: command not found",
            "bash: cargo: command not found",
            "sh: 1: cargo: not found",
        ] {
            assert_eq!(
                FailureHint::detect(line),
                Some(FailureHint::MissingCommand("cargo".to_owned())),
                "{line}"
            );
        }
    }

    #[test]
    fn tool_messages_ending_in_not_found_are_not_commands() {
        for line in [
            "error: package `foo` not found",
            "Error: file not found",
            "npm ERR! 404 Not Found: left-pad: not found",
            "test result: ok. 3 passed",
        ] {
            assert_eq!(FailureHint::detect(line), None, "{line}");
        }
    }

    #[test]
    fn missing_shared_libraries() {
        let line = "[pid=1753][err] /root/.cache/ms-playwright/chrome-headless-shell: error while \
                    loading shared libraries: libnspr4.so: cannot open shared object file: No such \
                    file or directory";
        assert_eq!(
            FailureHint::detect(line),
            Some(FailureHint::MissingLibrary("libnspr4.so".to_owned()))
        );
    }

    #[test]
    fn docker_daemon_errors() {
        for line in [
            "failed to connect to the docker API at unix:///var/run/docker.sock; check if the path \
             is correct and if the daemon is running",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker \
             daemon running?",
        ] {
            assert_eq!(
                FailureHint::detect(line),
                Some(FailureHint::DockerDaemon),
                "{line}"
            );
        }
        let annotation = FailureHint::DockerDaemon.annotation();
        assert_eq!(annotation.level, AnnotationLevel::Error);
        assert!(annotation.message.contains("Docker socket"));
    }

    #[test]
    fn hints_are_deduplicated_and_capped() {
        let mut hints = FailureHints::default();
        hints.observe("bash: cargo: command not found");
        hints.observe("bash: cargo: command not found");
        hints.observe("Cannot connect to the Docker daemon at unix:///var/run/docker.sock.");
        assert_eq!(
            hints.hints(),
            [
                FailureHint::MissingCommand("cargo".to_owned()),
                FailureHint::DockerDaemon
            ]
        );
        for tool in ["a", "b", "c", "d", "e"] {
            hints.observe(&format!("bash: {tool}: command not found"));
        }
        assert_eq!(hints.hints().len(), MAX_HINTS);
        let message = &hints.hints()[0].annotation().message;
        assert!(message.starts_with("`cargo` is not installed in the job image."));
    }
}

//! Cómo lanza GitHub el script de un paso `run` según su `shell`.
//!
//! Las plantillas son las de la documentación de Actions para Linux: el script se escribe en un
//! fichero y `{0}` se sustituye por su ruta.

use thiserror::Error;

/// Hueco donde va la ruta del script en una plantilla de `shell`.
const SCRIPT_PLACEHOLDER: &str = "{0}";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShellError {
    #[error("`{0}` only exists on Windows runners")]
    WindowsOnly(String),
    #[error("custom shell `{0}` must contain `{{0}}` where the script path goes")]
    MissingPlaceholder(String),
    #[error("custom shell `{0}` uses quotes, which lcr does not parse yet")]
    QuotedArguments(String),
    #[error("shell is empty")]
    Empty,
}

/// La orden con la que se ejecuta el script de un paso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommand {
    /// Argumentos con [`SCRIPT_PLACEHOLDER`] donde va la ruta del script.
    template: Vec<String>,
    /// Extensión del fichero del script (con punto), o vacía.
    extension: &'static str,
}

impl ShellCommand {
    /// Resuelve el `shell` efectivo del paso (el suyo, el de `defaults.run` o ninguno).
    pub fn resolve(shell: Option<&str>) -> Result<Self, ShellError> {
        let Some(shell) = shell.map(str::trim) else {
            // Sin `shell`, GitHub usa `bash -e` (sin `pipefail`) y cae a `sh -e` si no hay bash.
            // La comprobación se hace dentro del contenedor, que es donde importa.
            return Ok(Self::new(
                &[
                    "sh",
                    "-c",
                    "if command -v bash >/dev/null 2>&1; then exec bash -e \"$1\"; else exec sh -e \"$1\"; fi",
                    "sh",
                    SCRIPT_PLACEHOLDER,
                ],
                ".sh",
            ));
        };
        match shell {
            "" => Err(ShellError::Empty),
            "bash" => Ok(Self::new(
                &["bash", "--noprofile", "--norc", "-eo", "pipefail", "{0}"],
                ".sh",
            )),
            "sh" => Ok(Self::new(&["sh", "-e", "{0}"], ".sh")),
            "python" => Ok(Self::new(&["python", "{0}"], ".py")),
            "pwsh" => Ok(Self::new(&["pwsh", "-command", ". '{0}'"], ".ps1")),
            "cmd" | "powershell" => Err(ShellError::WindowsOnly(shell.to_owned())),
            custom => Self::custom(custom),
        }
    }

    fn new(template: &[&str], extension: &'static str) -> Self {
        Self {
            template: template.iter().map(|part| (*part).to_owned()).collect(),
            extension,
        }
    }

    /// Plantilla propia (`perl {0}`, `bash -x {0}`). GitHub separa por espacios; las comillas
    /// necesitarían reproducir su parser de argumentos, así que se rechazan con un error claro.
    fn custom(shell: &str) -> Result<Self, ShellError> {
        if shell.contains(['"', '\'']) {
            return Err(ShellError::QuotedArguments(shell.to_owned()));
        }
        if !shell.contains(SCRIPT_PLACEHOLDER) {
            return Err(ShellError::MissingPlaceholder(shell.to_owned()));
        }
        let template: Vec<String> = shell.split_whitespace().map(str::to_owned).collect();
        // La extensión depende del programa, igual que con los nombres conocidos.
        let extension = match template.first().map(String::as_str) {
            Some("bash" | "sh") => ".sh",
            Some("python" | "python3") => ".py",
            Some("pwsh") => ".ps1",
            _ => "",
        };
        Ok(Self {
            template,
            extension,
        })
    }

    pub fn extension(&self) -> &'static str {
        self.extension
    }

    /// Argumentos finales con la ruta del script dentro del contenedor.
    pub fn argv(&self, script_path: &str) -> Vec<String> {
        self.template
            .iter()
            .map(|part| part.replace(SCRIPT_PLACEHOLDER, script_path))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(shell: Option<&str>) -> Vec<String> {
        ShellCommand::resolve(shell)
            .expect("valid shell")
            .argv("/tmp/s")
    }

    #[test]
    fn known_shells_use_the_github_templates() {
        assert_eq!(
            argv(Some("bash")),
            ["bash", "--noprofile", "--norc", "-eo", "pipefail", "/tmp/s"]
        );
        assert_eq!(argv(Some("sh")), ["sh", "-e", "/tmp/s"]);
        assert_eq!(argv(Some("python")), ["python", "/tmp/s"]);
        assert_eq!(argv(Some("pwsh")), ["pwsh", "-command", ". '/tmp/s'"]);
    }

    #[test]
    fn default_shell_is_bash_without_pipefail_falling_back_to_sh() {
        let args = argv(None);
        assert_eq!(args[0], "sh");
        assert!(args[2].contains("exec bash -e"));
        assert!(args[2].contains("exec sh -e"));
        assert!(!args[2].contains("pipefail"));
        assert_eq!(args.last().map(String::as_str), Some("/tmp/s"));
    }

    #[test]
    fn extensions_follow_the_program() {
        let ext = |shell| {
            ShellCommand::resolve(Some(shell))
                .expect("valid")
                .extension()
        };
        assert_eq!(ext("bash"), ".sh");
        assert_eq!(ext("python"), ".py");
        assert_eq!(ext("python3 -u {0}"), ".py");
        assert_eq!(ext("perl {0}"), "");
    }

    #[test]
    fn custom_templates_replace_the_placeholder() {
        assert_eq!(argv(Some("bash -x {0}")), ["bash", "-x", "/tmp/s"]);
        assert_eq!(argv(Some("  perl   -w {0} ")), ["perl", "-w", "/tmp/s"]);
    }

    #[test]
    fn unsupported_shells_are_errors() {
        assert_eq!(
            ShellCommand::resolve(Some("cmd")),
            Err(ShellError::WindowsOnly("cmd".to_owned()))
        );
        assert!(matches!(
            ShellCommand::resolve(Some("powershell")),
            Err(ShellError::WindowsOnly(_))
        ));
        assert!(matches!(
            ShellCommand::resolve(Some("perl -w")),
            Err(ShellError::MissingPlaceholder(_))
        ));
        assert!(matches!(
            ShellCommand::resolve(Some("bash -c 'source {0}'")),
            Err(ShellError::QuotedArguments(_))
        ));
        assert_eq!(ShellCommand::resolve(Some(" ")), Err(ShellError::Empty));
    }
}

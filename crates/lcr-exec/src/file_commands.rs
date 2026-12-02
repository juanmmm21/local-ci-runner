//! Comandos de fichero de un paso: `GITHUB_ENV`, `GITHUB_OUTPUT`, `GITHUB_PATH`,
//! `GITHUB_STEP_SUMMARY` y `GITHUB_STATE`.
//!
//! Antes de cada paso se crean vacíos en el contenedor; al acabar se leen y se interpretan aquí
//! con las mismas reglas que el runner oficial. Todo es puro: recibe el contenido y devuelve qué
//! hay que aplicar.

use indexmap::IndexMap;
use thiserror::Error;

/// Carpeta de los ficheros de comandos; cada paso tiene la suya para no mezclar restos.
pub const FILE_COMMANDS_DIR: &str = "/github/runner_temp/_runner_file_commands";
/// Tope de `GITHUB_STEP_SUMMARY`, el mismo que pone GitHub (1 MiB).
pub const STEP_SUMMARY_LIMIT: usize = 1024 * 1024;

/// Variables que GitHub no deja fijar con `GITHUB_ENV`: `NODE_OPTIONS` permitiría inyectar
/// código en todas las acciones de JavaScript de los pasos siguientes.
const BLOCKED_ENV: [&str; 1] = ["NODE_OPTIONS"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileCommand {
    Env,
    Output,
    Path,
    StepSummary,
    State,
}

impl FileCommand {
    pub const ALL: [FileCommand; 5] = [
        FileCommand::Env,
        FileCommand::Output,
        FileCommand::Path,
        FileCommand::StepSummary,
        FileCommand::State,
    ];

    /// Variable de entorno que apunta al fichero.
    pub fn env_var(self) -> &'static str {
        match self {
            FileCommand::Env => "GITHUB_ENV",
            FileCommand::Output => "GITHUB_OUTPUT",
            FileCommand::Path => "GITHUB_PATH",
            FileCommand::StepSummary => "GITHUB_STEP_SUMMARY",
            FileCommand::State => "GITHUB_STATE",
        }
    }

    /// Nombre del fichero dentro de la carpeta del paso.
    pub fn file_name(self) -> &'static str {
        match self {
            FileCommand::Env => "env",
            FileCommand::Output => "output",
            FileCommand::Path => "path",
            FileCommand::StepSummary => "step_summary",
            FileCommand::State => "state",
        }
    }

    /// Carpeta de los ficheros de comandos del paso `step_index`.
    pub fn dir(step_index: usize) -> String {
        format!("{FILE_COMMANDS_DIR}/{step_index}")
    }

    /// Ruta del fichero en el contenedor para el paso `step_index`.
    pub fn path(self, step_index: usize) -> String {
        format!("{}/{}", Self::dir(step_index), self.file_name())
    }

    fn from_file_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.file_name() == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FileCommandError {
    #[error(
        "{file}: line {line}: invalid format `{text}`: expected `NAME=value` or `NAME<<DELIMITER`"
    )]
    InvalidFormat {
        file: &'static str,
        line: usize,
        text: String,
    },
    #[error("{file}: line {line}: the name must not be empty")]
    EmptyName { file: &'static str, line: usize },
    #[error("{file}: line {line}: matching delimiter `{delimiter}` not found")]
    MissingDelimiter {
        file: &'static str,
        line: usize,
        delimiter: String,
    },
    #[error("GITHUB_ENV: `{0}` cannot be set with GITHUB_ENV")]
    BlockedVariable(String),
    #[error("GITHUB_STEP_SUMMARY: {size} bytes exceed the 1 MiB limit; the summary is discarded")]
    SummaryTooLarge { size: usize },
    #[error("{file}: the file is not valid UTF-8")]
    NotUtf8 { file: &'static str },
}

/// Lo que dejó un paso en sus ficheros de comandos, ya interpretado.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileCommands {
    /// Variables para los pasos siguientes, en orden (la última gana).
    pub env: Vec<(String, String)>,
    /// Salidas del paso (`steps.<id>.outputs`).
    pub outputs: IndexMap<String, String>,
    /// Rutas a anteponer al `PATH`, en el orden en que se escribieron.
    pub path: Vec<String>,
    /// Resumen en Markdown, si escribió algo.
    pub summary: Option<String>,
    /// Estado para el `post` de la misma acción (`STATE_*`).
    pub state: IndexMap<String, String>,
}

impl FileCommands {
    /// Interpreta los ficheros leídos del contenedor (nombre → contenido). Un fichero mal
    /// escrito no impide aplicar los demás: sus errores vuelven aparte y el paso debe fallar,
    /// como en GitHub.
    pub fn parse(files: &[(String, Vec<u8>)]) -> (Self, Vec<FileCommandError>) {
        let mut commands = Self::default();
        let mut errors = Vec::new();
        for (name, bytes) in files {
            let Some(kind) = FileCommand::from_file_name(name) else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                errors.push(FileCommandError::NotUtf8 {
                    file: kind.env_var(),
                });
                continue;
            };
            match kind {
                FileCommand::Env => match parse_key_values(kind, text) {
                    Ok(pairs) => {
                        for (key, value) in pairs {
                            if BLOCKED_ENV
                                .iter()
                                .any(|blocked| blocked.eq_ignore_ascii_case(&key))
                            {
                                errors.push(FileCommandError::BlockedVariable(key));
                            } else {
                                commands.env.push((key, value));
                            }
                        }
                    }
                    Err(error) => errors.push(error),
                },
                FileCommand::Output => match parse_key_values(kind, text) {
                    Ok(pairs) => commands.outputs.extend(pairs),
                    Err(error) => errors.push(error),
                },
                FileCommand::State => match parse_key_values(kind, text) {
                    Ok(pairs) => commands.state.extend(pairs),
                    Err(error) => errors.push(error),
                },
                FileCommand::Path => commands.path.extend(parse_paths(text)),
                FileCommand::StepSummary => {
                    if bytes.len() > STEP_SUMMARY_LIMIT {
                        errors.push(FileCommandError::SummaryTooLarge { size: bytes.len() });
                    } else if !text.trim().is_empty() {
                        commands.summary = Some(text.to_owned());
                    }
                }
            }
        }
        (commands, errors)
    }
}

/// `NAME=value` y `NAME<<DELIMITADOR` … `DELIMITADOR`, con las reglas del runner oficial: manda
/// el separador que aparezca antes en la línea, las líneas vacías se saltan y el valor
/// multilínea se une con `\n` (sin el salto final).
pub fn parse_key_values(
    kind: FileCommand,
    text: &str,
) -> Result<Vec<(String, String)>, FileCommandError> {
    let file = kind.env_var();
    let mut pairs = Vec::new();
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .enumerate()
        .map(|(index, line)| (index + 1, line));
    while let Some((number, line)) = lines.next() {
        if line.is_empty() {
            continue;
        }
        let equals = line.find('=');
        let heredoc = line.find("<<");
        match (equals, heredoc) {
            (Some(eq), heredoc) if heredoc.is_none_or(|hd| eq < hd) => {
                let (key, value) = (&line[..eq], &line[eq + 1..]);
                if key.is_empty() {
                    return Err(FileCommandError::EmptyName { file, line: number });
                }
                pairs.push((key.to_owned(), value.to_owned()));
            }
            (_, Some(hd)) => {
                let (key, delimiter) = (&line[..hd], &line[hd + 2..]);
                if key.is_empty() {
                    return Err(FileCommandError::EmptyName { file, line: number });
                }
                if delimiter.is_empty() {
                    return Err(FileCommandError::InvalidFormat {
                        file,
                        line: number,
                        text: line.to_owned(),
                    });
                }
                let mut value: Vec<&str> = Vec::new();
                let mut closed = false;
                for (_, body) in lines.by_ref() {
                    if body == delimiter {
                        closed = true;
                        break;
                    }
                    value.push(body);
                }
                if !closed {
                    return Err(FileCommandError::MissingDelimiter {
                        file,
                        line: number,
                        delimiter: delimiter.to_owned(),
                    });
                }
                pairs.push((key.to_owned(), value.join("\n")));
            }
            _ => {
                return Err(FileCommandError::InvalidFormat {
                    file,
                    line: number,
                    text: line.to_owned(),
                });
            }
        }
    }
    Ok(pairs)
}

/// Una ruta por línea; las vacías se ignoran.
pub fn parse_paths(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Rutas de `GITHUB_PATH` acumuladas en el job. La última añadida va la primera en el `PATH` y
/// una ruta repetida sube a esa posición sin duplicarse, como en el runner oficial.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrependPath {
    entries: Vec<String>,
}

impl PrependPath {
    pub fn add(&mut self, path: &str) {
        self.entries.retain(|existing| existing != path);
        self.entries.push(path.to_owned());
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `PATH` final: las rutas añadidas (la más reciente primero) delante de `base`.
    pub fn apply(&self, base: &str) -> String {
        let mut parts: Vec<&str> = self.entries.iter().rev().map(String::as_str).collect();
        if !base.is_empty() {
            parts.push(base);
        }
        parts.join(":")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RUNNER_TEMP_DIR;

    fn files(entries: &[(&str, &str)]) -> Vec<(String, Vec<u8>)> {
        entries
            .iter()
            .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn paths_are_per_step_inside_runner_temp() {
        assert_eq!(
            FileCommand::Env.path(3),
            "/github/runner_temp/_runner_file_commands/3/env"
        );
        assert_eq!(FileCommand::StepSummary.env_var(), "GITHUB_STEP_SUMMARY");
        // Viven solo en el contenedor, nunca en el workspace montado.
        assert!(FILE_COMMANDS_DIR.starts_with(&format!("{RUNNER_TEMP_DIR}/")));
    }

    #[test]
    fn simple_and_multiline_values() {
        let text = "A=1\nB=x=y\n\nJSON<<EOF\n{\n  \"k\": 1\n}\nEOF\nEMPTY=\nC<<END\nEND\n";
        let pairs = parse_key_values(FileCommand::Env, text).expect("valid");
        assert_eq!(
            pairs,
            [
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned()),
                ("JSON".to_owned(), "{\n  \"k\": 1\n}".to_owned()),
                ("EMPTY".to_owned(), String::new()),
                ("C".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn the_first_separator_wins_and_crlf_is_accepted() {
        let pairs = parse_key_values(FileCommand::Output, "A=b<<c\r\nD<<E=F\r\nline\r\nE=F\r\n")
            .expect("ok");
        assert_eq!(
            pairs,
            [
                ("A".to_owned(), "b<<c".to_owned()),
                ("D".to_owned(), "line".to_owned()),
            ]
        );
    }

    #[test]
    fn malformed_files_are_errors_with_the_line() {
        assert_eq!(
            parse_key_values(FileCommand::Env, "OK=1\njust text\n"),
            Err(FileCommandError::InvalidFormat {
                file: "GITHUB_ENV",
                line: 2,
                text: "just text".to_owned()
            })
        );
        assert_eq!(
            parse_key_values(FileCommand::Output, "=1"),
            Err(FileCommandError::EmptyName {
                file: "GITHUB_OUTPUT",
                line: 1
            })
        );
        assert_eq!(
            parse_key_values(FileCommand::Output, "X<<EOF\nnever closed\n"),
            Err(FileCommandError::MissingDelimiter {
                file: "GITHUB_OUTPUT",
                line: 1,
                delimiter: "EOF".to_owned()
            })
        );
    }

    #[test]
    fn all_files_are_parsed_and_errors_kept_apart() {
        let (commands, errors) = FileCommands::parse(&files(&[
            ("env", "A=1\nNODE_OPTIONS=--require /tmp/x.js\nA=2\n"),
            ("output", "result=ok\n"),
            ("path", "/opt/tool/bin\n\n  /home/x/.local/bin  \n"),
            ("step_summary", "# Done\n"),
            ("state", "pid=42\n"),
            ("unknown", "ignored"),
        ]));
        assert_eq!(
            commands.env,
            [
                ("A".to_owned(), "1".to_owned()),
                ("A".to_owned(), "2".to_owned())
            ]
        );
        assert_eq!(commands.outputs["result"], "ok");
        assert_eq!(commands.path, ["/opt/tool/bin", "/home/x/.local/bin"]);
        assert_eq!(commands.summary.as_deref(), Some("# Done\n"));
        assert_eq!(commands.state["pid"], "42");
        assert_eq!(
            errors,
            [FileCommandError::BlockedVariable("NODE_OPTIONS".to_owned())]
        );
    }

    #[test]
    fn oversized_summary_and_binary_files_are_errors() {
        let big = vec![b'x'; STEP_SUMMARY_LIMIT + 1];
        let (commands, errors) = FileCommands::parse(&[
            ("step_summary".to_owned(), big),
            ("output".to_owned(), vec![0xff, 0xfe]),
        ]);
        assert_eq!(commands, FileCommands::default());
        assert_eq!(
            errors,
            [
                FileCommandError::SummaryTooLarge {
                    size: STEP_SUMMARY_LIMIT + 1
                },
                FileCommandError::NotUtf8 {
                    file: "GITHUB_OUTPUT"
                },
            ]
        );
    }

    #[test]
    fn prepended_paths_go_first_newest_first_without_duplicates() {
        let mut path = PrependPath::default();
        assert!(path.is_empty());
        path.add("/a");
        path.add("/b");
        path.add("/a");
        assert_eq!(path.apply("/usr/bin:/bin"), "/a:/b:/usr/bin:/bin");
        assert_eq!(path.apply(""), "/a:/b");
    }
}

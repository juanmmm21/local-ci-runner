//! Comandos de flujo que un paso escribe en su salida (`::add-mask::`, `::group::`,
//! `::error file=…::`…) y el enmascarado de secretos del log.
//!
//! Se interpretan línea a línea, en stdout y en stderr, con el mismo analizador que el runner
//! oficial: lo que no es un comando conocido se deja tal cual. Todo es puro.

use indexmap::IndexMap;

use crate::container::OutputLine;
#[cfg(test)]
use crate::container::OutputStream;

/// Lo que se ve en el log en lugar de un secreto.
pub const MASK: &str = "***";

const COMMAND_KEY: &str = "::";

/// Valores que nunca pueden salir en el log: los secretos del job y lo añadido con
/// `::add-mask::`. Dura todo el job: una máscara de un paso vale para los siguientes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Masker {
    /// De más largo a más corto, para que un secreto que contiene a otro se tape entero.
    values: Vec<String>,
}

impl Masker {
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut masker = Self::default();
        for secret in secrets {
            masker.add(secret.as_ref());
        }
        masker
    }

    /// Registra un valor. Si tiene varias líneas también se tapa cada una por separado, porque
    /// el log se procesa línea a línea y el valor entero nunca aparecería en una sola.
    pub fn add(&mut self, value: &str) {
        let mut candidates = vec![value];
        if value.contains('\n') {
            candidates.extend(value.lines());
        }
        for candidate in candidates {
            let candidate = candidate.trim_end_matches('\r');
            if candidate.trim().is_empty() || self.values.iter().any(|known| known == candidate) {
                continue;
            }
            self.values.push(candidate.to_owned());
        }
        self.values
            .sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn mask(&self, text: &str) -> String {
        let mut masked = text.to_owned();
        for value in &self.values {
            if masked.contains(value.as_str()) {
                masked = masked.replace(value.as_str(), MASK);
            }
        }
        masked
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationLevel {
    Error,
    Warning,
    Notice,
}

impl AnnotationLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            AnnotationLevel::Error => "error",
            AnnotationLevel::Warning => "warning",
            AnnotationLevel::Notice => "notice",
        }
    }
}

/// Una anotación para el check run (`::error`, `::warning`, `::notice`), ya enmascarada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub level: AnnotationLevel,
    pub message: String,
    pub title: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub end_line: Option<u32>,
    pub column: Option<u32>,
    pub end_column: Option<u32>,
}

impl Annotation {
    /// Anotación sin posición, para lo que avisa el propio runner.
    pub fn runner(level: AnnotationLevel, message: impl Into<String>) -> Self {
        Self {
            level,
            message: message.into(),
            title: None,
            file: None,
            line: None,
            end_line: None,
            column: None,
            end_column: None,
        }
    }
}

/// Una entrada del log de un paso, ya enmascarada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogEntry {
    /// Salida normal del proceso.
    Output(OutputLine),
    GroupStart(String),
    GroupEnd,
    Annotation(Annotation),
    /// `::debug::`: solo se enseña con el modo de depuración activado.
    Debug(String),
    /// Aviso del propio runner (no lo escribió el paso).
    Runner(String),
}

/// Interpreta la salida de un paso. Uno por paso; el [`Masker`] es del job.
#[derive(Debug)]
pub struct CommandProcessor<'a> {
    masker: &'a mut Masker,
    /// Token de `::stop-commands::`: mientras esté puesto no se interpreta nada.
    stopped_until: Option<String>,
    echo: bool,
    failed: bool,
    outputs: IndexMap<String, String>,
    state: IndexMap<String, String>,
}

impl<'a> CommandProcessor<'a> {
    pub fn new(masker: &'a mut Masker) -> Self {
        Self {
            masker,
            stopped_until: None,
            echo: false,
            failed: false,
            outputs: IndexMap::new(),
            state: IndexMap::new(),
        }
    }

    /// `true` si algún comando falló: en GitHub eso hace fallar el paso aunque el proceso
    /// termine bien.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Marca el paso como fallido por un problema detectado fuera del log (p. ej. un fichero de
    /// comandos mal escrito).
    pub fn fail(&mut self) {
        self.failed = true;
    }

    /// Salidas del `::set-output` antiguo (las de `GITHUB_OUTPUT` van aparte).
    pub fn outputs(&self) -> &IndexMap<String, String> {
        &self.outputs
    }

    /// Estado del `::save-state` antiguo.
    pub fn state(&self) -> &IndexMap<String, String> {
        &self.state
    }

    /// Procesa una línea de salida y devuelve lo que hay que poner en el log (puede ser nada:
    /// `::add-mask::` no deja rastro).
    pub fn process(&mut self, line: OutputLine) -> Vec<LogEntry> {
        if let Some(token) = &self.stopped_until {
            if line.text.trim() == format!("{COMMAND_KEY}{token}{COMMAND_KEY}") {
                self.stopped_until = None;
                return Vec::new();
            }
            return vec![self.output(line)];
        }
        let Some(command) = Command::parse(&line.text) else {
            return vec![self.output(line)];
        };
        let mut entries = Vec::new();
        let echoed = self.echo;
        let raw = line.clone();
        self.apply(command, &mut entries);
        // `::echo::on` repite cada comando en el log, ya enmascarado (incluido su propio valor
        // si era un `add-mask`).
        if echoed || self.echo {
            entries.insert(0, self.output(raw));
        }
        entries
    }

    fn output(&self, line: OutputLine) -> LogEntry {
        LogEntry::Output(OutputLine {
            stream: line.stream,
            text: self.masker.mask(&line.text),
        })
    }

    fn apply(&mut self, command: Command, entries: &mut Vec<LogEntry>) {
        let data = command.data;
        match command.name.as_str() {
            "add-mask" => {
                if data.trim().is_empty() {
                    entries.push(self.warning(
                        "can't add a secret mask for an empty string in an `add-mask` command",
                    ));
                } else {
                    self.masker.add(&data);
                }
            }
            "group" => entries.push(LogEntry::GroupStart(self.masker.mask(&data))),
            "endgroup" => entries.push(LogEntry::GroupEnd),
            "debug" => entries.push(LogEntry::Debug(self.masker.mask(&data))),
            "error" | "warning" | "notice" => {
                let level = match command.name.as_str() {
                    "error" => AnnotationLevel::Error,
                    "warning" => AnnotationLevel::Warning,
                    _ => AnnotationLevel::Notice,
                };
                let property = |name: &str| command.properties.get(name);
                let number = |name: &str| property(name).and_then(|value| value.parse().ok());
                let masked = |name: &str| property(name).map(|value| self.masker.mask(value));
                entries.push(LogEntry::Annotation(Annotation {
                    level,
                    message: self.masker.mask(&data),
                    title: masked("title"),
                    file: masked("file"),
                    line: number("line"),
                    end_line: number("endLine"),
                    column: number("col"),
                    end_column: number("endColumn"),
                }));
            }
            "set-output" => {
                entries.push(self.warning(
                    "the `set-output` command is deprecated and will be disabled soon; please \
                     upgrade to using Environment Files",
                ));
                match command.properties.get("name") {
                    Some(name) if !name.is_empty() => {
                        self.outputs.insert(name.clone(), data);
                    }
                    _ => {
                        self.command_error(entries, "set-output", "the `name` property is missing")
                    }
                }
            }
            "save-state" => {
                entries.push(self.warning(
                    "the `save-state` command is deprecated and will be disabled soon; please \
                     upgrade to using Environment Files",
                ));
                match command.properties.get("name") {
                    Some(name) if !name.is_empty() => {
                        self.state.insert(name.clone(), data);
                    }
                    _ => {
                        self.command_error(entries, "save-state", "the `name` property is missing")
                    }
                }
            }
            "set-env" | "add-path" => {
                let reason = format!(
                    "the `{}` command is disabled; use Environment Files (`GITHUB_ENV`, \
                     `GITHUB_PATH`) instead",
                    command.name
                );
                self.command_error(entries, &command.name, &reason);
            }
            "stop-commands" => {
                if data.is_empty() || data == "pause-logging" {
                    self.command_error(
                        entries,
                        "stop-commands",
                        "a token other than `pause-logging` is required",
                    );
                } else {
                    self.stopped_until = Some(data);
                }
            }
            "echo" => match data.trim().to_ascii_lowercase().as_str() {
                "on" => self.echo = true,
                "off" => self.echo = false,
                _ => self.command_error(entries, "echo", "the value must be `on` or `off`"),
            },
            // Los problem matchers (los usan setup-node, setup-python…) solo convierten errores
            // del compilador en anotaciones; sin ellos el paso funciona igual, pero se avisa.
            "add-matcher" | "remove-matcher" => entries.push(LogEntry::Runner(format!(
                "problem matchers are not supported yet; `{}` ignored",
                command.name
            ))),
            _ => {}
        }
    }

    fn warning(&self, message: &str) -> LogEntry {
        LogEntry::Annotation(Annotation::runner(AnnotationLevel::Warning, message))
    }

    fn command_error(&mut self, entries: &mut Vec<LogEntry>, command: &str, reason: &str) {
        self.failed = true;
        entries.push(LogEntry::Annotation(Annotation::runner(
            AnnotationLevel::Error,
            format!("unable to process command `{command}` successfully: {reason}"),
        )));
    }
}

/// Un comando ya separado: `::nombre clave=valor,clave=valor::datos`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Command {
    name: String,
    properties: IndexMap<String, String>,
    data: String,
}

const KNOWN_COMMANDS: [&str; 15] = [
    "add-mask",
    "group",
    "endgroup",
    "debug",
    "error",
    "warning",
    "notice",
    "set-output",
    "save-state",
    "set-env",
    "add-path",
    "stop-commands",
    "echo",
    "add-matcher",
    "remove-matcher",
];

impl Command {
    /// Mismo algoritmo que `ActionCommand.TryParseV2` del runner oficial: los espacios del
    /// principio no cuentan, las propiedades sin `=` se descartan y un nombre desconocido deja
    /// la línea como texto normal.
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim_start();
        let rest = line.strip_prefix(COMMAND_KEY)?;
        let end = rest.find(COMMAND_KEY)?;
        let info = &rest[..end];
        let (name, properties) = match info.split_once(' ') {
            Some((name, properties)) => (name, Some(properties)),
            None => (info, None),
        };
        if !KNOWN_COMMANDS.contains(&name) {
            return None;
        }
        let mut parsed = IndexMap::new();
        for property in properties
            .map(str::trim)
            .unwrap_or_default()
            .split(',')
            .filter(|property| !property.is_empty())
        {
            if let Some((key, value)) = property.split_once('=')
                && !key.is_empty()
                && !value.is_empty()
            {
                parsed.insert(key.to_owned(), unescape_property(value));
            }
        }
        Some(Self {
            name: name.to_owned(),
            properties: parsed,
            data: unescape_data(&rest[end + COMMAND_KEY.len()..]),
        })
    }
}

fn unescape_data(text: &str) -> String {
    text.replace("%0D", "\r")
        .replace("%0A", "\n")
        .replace("%25", "%")
}

fn unescape_property(text: &str) -> String {
    text.replace("%0D", "\r")
        .replace("%0A", "\n")
        .replace("%3A", ":")
        .replace("%2C", ",")
        .replace("%25", "%")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdout_line(text: impl Into<String>) -> OutputLine {
        OutputLine {
            stream: OutputStream::Stdout,
            text: text.into(),
        }
    }

    fn run(masker: &mut Masker, lines: &[&str]) -> (Vec<LogEntry>, bool) {
        let mut processor = CommandProcessor::new(masker);
        let entries = lines
            .iter()
            .flat_map(|line| processor.process(stdout_line(*line)))
            .collect();
        (entries, processor.failed())
    }

    fn out(text: &str) -> LogEntry {
        LogEntry::Output(stdout_line(text))
    }

    #[test]
    fn plain_lines_and_unknown_commands_pass_through() {
        let mut masker = Masker::default();
        let (entries, failed) = run(
            &mut masker,
            &["hello", "::unknown::x", ":: not a command", "a ::error::b"],
        );
        assert_eq!(
            entries,
            [
                out("hello"),
                out("::unknown::x"),
                out(":: not a command"),
                out("a ::error::b")
            ]
        );
        assert!(!failed);
    }

    #[test]
    fn masks_apply_from_the_next_line_and_across_steps() {
        let mut masker = Masker::new(["s3cr3t"]);
        let (entries, _) = run(
            &mut masker,
            &[
                "token is s3cr3t",
                "::add-mask::hunter2",
                "pass hunter2 and hunter22",
            ],
        );
        assert_eq!(entries, [out("token is ***"), out("pass *** and ***2")]);
        // El siguiente paso usa el mismo `Masker`.
        let (entries, _) = run(&mut masker, &["again hunter2"]);
        assert_eq!(entries, [out("again ***")]);
    }

    #[test]
    fn longer_secrets_are_masked_first_and_multiline_values_per_line() {
        let mut masker = Masker::new(["abc", "abcdef"]);
        masker.add("line one\nline two\r\n");
        assert_eq!(masker.mask("xabcdefx abc"), "x***x ***");
        assert_eq!(masker.mask("> line two"), "> ***");
        assert!(!Masker::new(["", "  "]).mask("  ").contains(MASK));
    }

    #[test]
    fn groups_debug_and_escaped_data() {
        let mut masker = Masker::new(["pw"]);
        let (entries, _) = run(
            &mut masker,
            &[
                "  ::group::Build pw",
                "::debug::50%25 done%0Anext",
                "::endgroup::",
            ],
        );
        assert_eq!(
            entries,
            [
                LogEntry::GroupStart("Build ***".to_owned()),
                LogEntry::Debug("50% done\nnext".to_owned()),
                LogEntry::GroupEnd
            ]
        );
    }

    #[test]
    fn annotations_carry_their_position() {
        let mut masker = Masker::new(["key"]);
        let (entries, failed) = run(
            &mut masker,
            &[
                "::error file=src/a%2Cb.rs,line=10,endLine=12,col=3,endColumn=x,title=Bad key::boom %3A key",
                "::notice::fyi",
            ],
        );
        assert_eq!(
            entries,
            [
                LogEntry::Annotation(Annotation {
                    level: AnnotationLevel::Error,
                    message: "boom %3A ***".to_owned(),
                    title: Some("Bad ***".to_owned()),
                    file: Some("src/a,b.rs".to_owned()),
                    line: Some(10),
                    end_line: Some(12),
                    column: Some(3),
                    end_column: None,
                }),
                LogEntry::Annotation(Annotation::runner(AnnotationLevel::Notice, "fyi")),
            ]
        );
        // Una anotación de error no falla el paso por sí misma.
        assert!(!failed);
    }

    #[test]
    fn legacy_output_and_state_still_work_with_a_warning() {
        let mut masker = Masker::default();
        let mut processor = CommandProcessor::new(&mut masker);
        let entries = processor.process(stdout_line("::set-output name=version::1.2.3"));
        processor.process(stdout_line("::save-state name=pid::42"));
        assert!(matches!(
            &entries[..],
            [LogEntry::Annotation(Annotation {
                level: AnnotationLevel::Warning,
                ..
            })]
        ));
        assert_eq!(processor.outputs()["version"], "1.2.3");
        assert_eq!(processor.state()["pid"], "42");
        assert!(!processor.failed());
    }

    #[test]
    fn disabled_and_broken_commands_fail_the_step() {
        let mut masker = Masker::default();
        let (entries, failed) = run(&mut masker, &["::set-env name=A::1"]);
        assert!(failed);
        assert!(matches!(
            &entries[..],
            [LogEntry::Annotation(Annotation {
                level: AnnotationLevel::Error,
                ..
            })]
        ));
        let (_, failed) = run(&mut masker, &["::set-output::no name"]);
        assert!(failed);
    }

    #[test]
    fn stop_commands_until_the_token() {
        let mut masker = Masker::default();
        let (entries, _) = run(
            &mut masker,
            &[
                "::stop-commands::tok123",
                "::error::not an annotation",
                "::add-mask::visible",
                "::tok123::",
                "::group::back",
                "visible",
            ],
        );
        assert_eq!(
            entries,
            [
                out("::error::not an annotation"),
                out("::add-mask::visible"),
                LogEntry::GroupStart("back".to_owned()),
                out("visible"),
            ]
        );
    }

    #[test]
    fn echo_repeats_commands_masked() {
        let mut masker = Masker::default();
        let (entries, _) = run(
            &mut masker,
            &["::echo::on", "::add-mask::pw", "::echo::off", "::debug::x"],
        );
        assert_eq!(
            entries,
            [
                out("::echo::on"),
                out("::add-mask::***"),
                out("::echo::off"),
                LogEntry::Debug("x".to_owned()),
            ]
        );
    }

    #[test]
    fn matchers_are_reported_as_unsupported() {
        let mut masker = Masker::default();
        let (entries, failed) = run(&mut masker, &["::add-matcher::/tmp/m.json"]);
        assert!(matches!(&entries[..], [LogEntry::Runner(text)] if text.contains("not supported")));
        assert!(!failed);
    }
}

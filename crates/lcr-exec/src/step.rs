//! Ejecución de un paso `run` ya preparado dentro del contenedor del job: ficheros de comandos,
//! comandos de flujo en el log y enmascarado.

use crate::container::{
    ActionContainerRequest, Engine, ExecError, ExecRequest, FileToWrite, ImageStatus, JobContainer,
    OutputLine,
};
use crate::context::{EVENT_PATH, PreparedStep, RUNNER_TEMP_DIR, RunInfo};
use crate::diagnosis::FailureHints;
use crate::docker_action::DockerStepImage;
use crate::file_commands::{FileCommand, FileCommands};
use crate::workflow_commands::{Annotation, AnnotationLevel, CommandProcessor, LogEntry, Masker};

/// Tope de lo que se lee de los ficheros de comandos de un paso. GitHub no pone uno general
/// (solo el del resumen), pero aquí se leen en memoria y un paso no puede tumbar el runner.
pub const FILE_COMMANDS_READ_LIMIT: usize = 64 * 1024 * 1024;

/// Envoltorio del proceso del paso: apunta su PID y se convierte en él con `exec`, para que
/// [`kill_step`] sepa qué árbol matar. Docker no tiene forma de matar un `exec` desde fuera. Si
/// no puede escribir el PID el paso corre igual: solo se pierde poder matarlo antes de que acabe
/// el job.
const PID_WRAPPER: &str = r#"echo $$ > "$0" 2>/dev/null; exec "$@""#;

/// Mata el proceso de un paso y todos sus descendientes. Primero los para (`STOP`) para que no
/// sigan creando hijos mientras se recorre el árbol; `children` de `/proc` lo trae el kernel de
/// cualquier distribución corriente.
const KILL_TREE: &str = r#"pid=$(cat "$0" 2>/dev/null) || exit 0
kill_tree() {
  kill -STOP "$1" 2>/dev/null
  for child in $(cat /proc/"$1"/task/*/children 2>/dev/null); do kill_tree "$child"; done
  kill -KILL "$1" 2>/dev/null
}
[ -n "$pid" ] && kill_tree "$pid"
exit 0"#;

fn pid_path(slot: usize) -> String {
    format!("{RUNNER_TEMP_DIR}/step-{slot}.pid")
}

/// Orden y entorno del `exec` de un paso, con [`PID_WRAPPER`] delante. `sh` (dash, ash) borra
/// del entorno las variables cuyo nombre no vale en shell, como `INPUT_RESTORE-KEYS` o
/// `INPUT_FETCH-DEPTH`, que las acciones sí leen: ésas pasan por `env NOMBRE=valor` después del
/// envoltorio, que ya no toca el entorno.
fn wrapped_command(
    env: &[(String, String)],
    argv: &[String],
    slot: usize,
) -> (Vec<(String, String)>, Vec<String>) {
    let (kept, unsafe_names): (Vec<_>, Vec<_>) = env
        .iter()
        .cloned()
        .partition(|(name, _)| is_shell_name(name));
    let mut command = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        PID_WRAPPER.to_owned(),
        pid_path(slot),
    ];
    if !unsafe_names.is_empty() {
        command.push("env".to_owned());
        command.extend(
            unsafe_names
                .into_iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
    }
    command.extend(argv.iter().cloned());
    (kept, command)
}

fn is_shell_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Mata lo que quede vivo del paso del hueco `slot` (ver [`crate::StepPhase::slot`]) por tiempo
/// agotado o cancelación: su árbol de procesos o, si es una acción de Docker, su contenedor. Si
/// el paso ya terminó no hace nada.
pub async fn kill_step(container: &JobContainer, slot: usize) -> Result<(), ExecError> {
    container.remove_step_containers(slot).await?;
    let argv = [
        "sh".to_owned(),
        "-c".to_owned(),
        KILL_TREE.to_owned(),
        pid_path(slot),
    ];
    container
        .exec(
            &ExecRequest {
                argv: &argv,
                env: &[],
                working_dir: "/",
            },
            |_| {},
        )
        .await?;
    Ok(())
}

/// Resultado de un paso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    pub exit_code: i64,
    /// Log ya procesado y enmascarado.
    pub log: Vec<LogEntry>,
    /// Lo que dejó en sus ficheros de comandos (con las salidas y el estado del `set-output` y
    /// `save-state` antiguos incluidos; si coinciden, manda el fichero). El resumen va
    /// enmascarado.
    pub commands: FileCommands,
    /// Algún comando falló (fichero mal escrito, comando desactivado): el paso falla aunque el
    /// proceso termine con 0, como en GitHub.
    pub command_failed: bool,
}

impl StepRun {
    pub fn succeeded(&self) -> bool {
        self.exit_code == 0 && !self.command_failed
    }

    /// Anotaciones del paso para el check run.
    pub fn annotations(&self) -> impl Iterator<Item = &Annotation> {
        self.log.iter().filter_map(|entry| match entry {
            LogEntry::Annotation(annotation) => Some(annotation),
            _ => None,
        })
    }
}

/// Deja lista la imagen de una acción de Docker: la baja si es de un registro y no está, o la
/// construye desde su `Dockerfile` (salvo que sea de una acción remota y ya esté construida).
/// La salida de la construcción llega por `on_line`.
pub async fn prepare_step_image(
    engine: &Engine,
    image: &DockerStepImage,
    on_line: impl FnMut(OutputLine),
) -> Result<ImageStatus, ExecError> {
    match image {
        DockerStepImage::Registry(image) => engine.ensure_image(image).await,
        DockerStepImage::Build {
            context,
            dockerfile,
            tag,
            reuse,
        } => {
            if *reuse && engine.has_image(tag).await? {
                return Ok(ImageStatus::Present);
            }
            engine
                .build_image(context, dockerfile, tag, on_line)
                .await?;
            Ok(ImageStatus::Pulled)
        }
    }
}

fn masked(masker: &Masker, line: OutputLine) -> OutputLine {
    OutputLine {
        stream: line.stream,
        text: masker.mask(&line.text),
    }
}

/// Deja en el contenedor lo que un job espera encontrar antes del primer paso (el JSON del
/// evento en `GITHUB_EVENT_PATH`).
pub async fn prepare_job_files(container: &JobContainer, run: &RunInfo) -> Result<(), ExecError> {
    let event = serde_json::to_vec_pretty(&run.event).map_err(|error| ExecError::WriteFile {
        path: EVENT_PATH.to_owned(),
        reason: error.to_string(),
    })?;
    container.write_file(EVENT_PATH, &event, 0o644).await
}

/// Escribe el script del paso (si es un `run`) y sus ficheros de comandos vacíos, lo lanza y lee
/// después lo que dejó. `on_entry` recibe el log procesado en directo; entero vuelve también en
/// el resultado. `masker` es del job: las máscaras de este paso valen para los siguientes.
pub async fn run_step(
    container: &JobContainer,
    step: &PreparedStep,
    masker: &mut Masker,
    mut on_entry: impl FnMut(&LogEntry),
) -> Result<StepRun, ExecError> {
    let env: Vec<(String, String)> = step
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut log = Vec::new();
    let mut push = |entry: LogEntry, log: &mut Vec<LogEntry>| {
        on_entry(&entry);
        log.push(entry);
    };
    for message in &step.messages {
        push(message.clone(), &mut log);
    }

    // Docker daría un error de `chdir` poco claro; GitHub falla el paso diciendo qué directorio
    // falta, y eso es lo que se reproduce. Las acciones de Docker corren siempre en el workspace.
    let check = [
        "test".to_owned(),
        "-d".to_owned(),
        step.working_directory.clone(),
    ];
    let exists = container
        .exec(
            &ExecRequest {
                argv: &check,
                env: &[],
                working_dir: "/",
            },
            |_| {},
        )
        .await?;
    if exists != 0 && step.docker.is_none() {
        let message = format!(
            "working directory `{}` does not exist",
            masker.mask(&step.working_directory)
        );
        push(
            LogEntry::Annotation(Annotation::runner(AnnotationLevel::Error, message)),
            &mut log,
        );
        return Ok(StepRun {
            exit_code: 1,
            log,
            commands: FileCommands::default(),
            command_failed: false,
        });
    }

    let command_paths: Vec<String> = FileCommand::ALL
        .iter()
        .map(|command| command.path(step.slot))
        .collect();
    let mut files: Vec<FileToWrite<'_>> = step
        .script
        .iter()
        .map(|script| FileToWrite {
            path: &script.path,
            contents: script.contents.as_bytes(),
            mode: 0o755,
        })
        .collect();
    // Escribibles por cualquiera: si un paso cambia de usuario con `sudo -u`, tiene que poder
    // seguir usando `GITHUB_ENV` y compañía.
    files.extend(command_paths.iter().map(|path| FileToWrite {
        path,
        contents: b"",
        mode: 0o666,
    }));
    container.write_files(&files).await?;

    if let Some(docker) = &step.docker {
        let engine = container.engine();
        let ready = match &docker.image {
            DockerStepImage::Build { tag, reuse, .. } => {
                container.was_built(tag) || (*reuse && engine.has_image(tag).await?)
            }
            DockerStepImage::Registry(_) => false,
        };
        let prepared = if ready {
            Ok(ImageStatus::Present)
        } else if let DockerStepImage::Build {
            dockerfile, tag, ..
        } = &docker.image
        {
            push(
                LogEntry::GroupStart(format!("Build container for action use: '{dockerfile}'")),
                &mut log,
            );
            let mut build_log = Vec::new();
            let built =
                prepare_step_image(&engine, &docker.image, |line| build_log.push(line)).await;
            for line in build_log {
                push(LogEntry::Output(masked(masker, line)), &mut log);
            }
            push(LogEntry::GroupEnd, &mut log);
            if built.is_ok() {
                container.mark_built(tag);
            }
            built.map(|_| ImageStatus::Present)
        } else {
            prepare_step_image(&engine, &docker.image, |_| {}).await
        };
        match prepared {
            Ok(ImageStatus::Pulled) => push(
                LogEntry::Runner(format!("pulled image `{}`", docker.image.reference())),
                &mut log,
            ),
            Ok(ImageStatus::Built) => push(
                LogEntry::Runner(format!("built image `{}`", docker.image.reference())),
                &mut log,
            ),
            Ok(ImageStatus::Present) => {}
            Err(error) if error.is_image_error() => {
                push(
                    LogEntry::Annotation(Annotation::runner(
                        AnnotationLevel::Error,
                        masker.mask(&error.to_string()),
                    )),
                    &mut log,
                );
                return Ok(StepRun {
                    exit_code: 1,
                    log,
                    commands: FileCommands::default(),
                    command_failed: false,
                });
            }
            Err(error) => return Err(error),
        }
    }

    let mut processor = CommandProcessor::new(masker);
    let mut hints = FailureHints::default();
    let mut on_line = |line: OutputLine| {
        hints.observe(&line.text);
        for entry in processor.process(line) {
            push(entry, &mut log);
        }
    };
    let exit_code = match &step.docker {
        Some(docker) => {
            container
                .run_action(
                    &ActionContainerRequest {
                        image: docker.image.reference(),
                        entrypoint: docker.entrypoint.as_deref(),
                        args: &docker.args,
                        env: &env,
                        slot: step.slot,
                    },
                    &mut on_line,
                )
                .await?
        }
        None => {
            let (env, argv) = wrapped_command(&env, &step.argv, step.slot);
            container
                .exec(
                    &ExecRequest {
                        argv: &argv,
                        env: &env,
                        working_dir: &step.working_directory,
                    },
                    &mut on_line,
                )
                .await?
        }
    };

    // Se leen aunque el paso haya fallado: lo escrito antes del fallo vale, como en GitHub.
    let written = container
        .read_dir_files(&FileCommand::dir(step.slot), FILE_COMMANDS_READ_LIMIT)
        .await?;
    let (file_commands, errors) = FileCommands::parse(&written);
    for error in errors {
        processor.fail();
        push(
            LogEntry::Annotation(Annotation::runner(
                AnnotationLevel::Error,
                format!("unable to process file command: {error}"),
            )),
            &mut log,
        );
    }

    let FileCommands {
        env,
        outputs,
        path,
        summary,
        state,
    } = file_commands;
    let mut all_outputs = processor.outputs().clone();
    all_outputs.extend(outputs);
    let mut all_state = processor.state().clone();
    all_state.extend(state);
    let command_failed = processor.failed();
    if exit_code != 0 || command_failed {
        for hint in hints.hints() {
            let mut annotation = hint.annotation();
            annotation.message = masker.mask(&annotation.message);
            push(LogEntry::Annotation(annotation), &mut log);
        }
    }
    let commands = FileCommands {
        env,
        outputs: all_outputs,
        path,
        summary: summary.map(|summary| masker.mask(&summary)),
        state: all_state,
    };

    Ok(StepRun {
        exit_code,
        log,
        commands,
        command_failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    #[test]
    fn variables_sh_would_drop_go_through_env() {
        let env = [
            pair("INPUT_KEY", "deps-1"),
            pair("INPUT_RESTORE-KEYS", "deps-\nother-"),
            pair("_OK1", "x"),
            pair("1BAD", "y"),
        ];
        let argv = ["/usr/bin/node".to_owned(), "main.js".to_owned()];
        let (kept, command) = wrapped_command(&env, &argv, 3);
        assert_eq!(kept, [pair("INPUT_KEY", "deps-1"), pair("_OK1", "x")]);
        assert_eq!(
            command[3..],
            [
                pid_path(3),
                "env".to_owned(),
                "INPUT_RESTORE-KEYS=deps-\nother-".to_owned(),
                "1BAD=y".to_owned(),
                "/usr/bin/node".to_owned(),
                "main.js".to_owned(),
            ]
        );
        // Sin nombres raros no hace falta `env`.
        let (_, command) = wrapped_command(&env[..1], &argv, 3);
        assert_eq!(command[4..], argv);
    }
}

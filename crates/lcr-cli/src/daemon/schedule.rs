//! El disparador `schedule` del demonio (ADR 0027). Lógica pura: qué `cron` tiene cada workflow
//! vigilado en la punta de la rama por defecto y qué horas han tocado desde la última vez que se
//! miró, incluidas las que pasaron con el PC apagado.
//!
//! Cada `cron` de cada workflow lleva una marca: el último instante ya atendido. En cada vuelta
//! se busca la última hora que toca entre la marca y ahora; si hay alguna, se lanza una sola
//! ejecución (tres días apagado no son tres despliegues seguidos) y la marca pasa a ahora. Las
//! marcas se guardan en SQLite solo cuando cambian de verdad (al lanzar o al cambiar el
//! horario): entre dos guardadas no tocó nada, así que al arrancar la marca guardada basta para
//! saber qué se perdió.

use std::collections::BTreeMap;

use lcr_github::WorkflowFile;
use lcr_queue::ScheduleMark;
use lcr_workflow::{CronSchedule, Workflow, parse_workflow};

use super::config::RepoConfig;

/// Un `cron` de un workflow vigilado.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledCron {
    pub workflow_path: String,
    pub workflow_name: String,
    pub workflow: Box<Workflow>,
    pub cron: CronSchedule,
}

impl ScheduledCron {
    fn key(&self) -> (String, String) {
        (
            self.workflow_path.clone(),
            self.cron.expression().to_owned(),
        )
    }
}

/// Los `cron` de los workflows vigilados en un commit de la rama por defecto.
#[derive(Debug, Clone, PartialEq)]
pub struct Timetable {
    /// El commit en el que se leyeron: los `schedule` corren en él.
    pub head: String,
    pub crons: Vec<ScheduledCron>,
    /// Workflows que no se pudieron leer, para el log: sus `cron` no corren.
    pub problems: Vec<String>,
}

/// Saca los `cron` de los workflows vigilados de `files`, leídos en `head`.
pub fn timetable(head: &str, files: &[WorkflowFile], repo: &RepoConfig) -> Timetable {
    let mut crons = Vec::new();
    let mut problems = Vec::new();
    for file in files
        .iter()
        .filter(|file| repo.watches_workflow(file.file_name()))
    {
        let workflow = match parse_workflow(&file.source) {
            Ok(workflow) => workflow,
            Err(problem) => {
                problems.push(format!("{}: {problem}", file.path));
                continue;
            }
        };
        let Some(filter) = workflow.on.get("schedule") else {
            continue;
        };
        let workflow_name = workflow.name.clone().unwrap_or_else(|| file.path.clone());
        for expression in &filter.cron {
            // El parser ya los comprueba al leer el workflow; esto solo evita un pánico.
            match CronSchedule::parse(expression) {
                Ok(cron) => crons.push(ScheduledCron {
                    workflow_path: file.path.clone(),
                    workflow_name: workflow_name.clone(),
                    workflow: Box::new(workflow.clone()),
                    cron,
                }),
                Err(problem) => problems.push(format!("{}: {problem}", file.path)),
            }
        }
    }
    Timetable {
        head: head.to_owned(),
        crons,
        problems,
    }
}

/// Un `cron` al que le ha llegado la hora.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub scheduled: ScheduledCron,
    /// La última hora que tocó (segundos Unix).
    pub slot: u64,
}

/// El horario de un repo con sus marcas.
#[derive(Debug, Default)]
pub struct Schedules {
    timetable: Option<Timetable>,
    marks: BTreeMap<(String, String), u64>,
    unsaved: bool,
}

impl Schedules {
    /// Empieza con las marcas guardadas; el horario llega al leer los workflows.
    pub fn from_marks(saved: Vec<ScheduleMark>) -> Self {
        Self {
            timetable: None,
            marks: saved
                .into_iter()
                .map(|mark| ((mark.workflow_path, mark.cron), mark.checked_until))
                .collect(),
            unsaved: false,
        }
    }

    /// El commit del horario que se tiene, si se tiene.
    pub fn head(&self) -> Option<&str> {
        self.timetable.as_ref().map(|table| table.head.as_str())
    }

    /// Cambia el horario. Los `cron` que siguen conservan su marca; uno nuevo empieza en `now`
    /// (no se lanza por horas de antes de existir) y los que ya no están se olvidan.
    pub fn set_timetable(&mut self, timetable: Timetable, now: u64) {
        let mut marks = BTreeMap::new();
        for scheduled in &timetable.crons {
            let key = scheduled.key();
            let mark = self.marks.get(&key).copied().unwrap_or(now);
            marks.insert(key, mark);
        }
        if marks.keys().ne(self.marks.keys()) {
            self.unsaved = true;
        }
        self.marks = marks;
        self.timetable = Some(timetable);
    }

    /// Los `cron` a los que les ha tocado desde su marca hasta `now`, una vez cada uno aunque
    /// se hayan perdido varias horas. Sus marcas pasan a `now`.
    pub fn due(&mut self, now: u64) -> Vec<Due> {
        let Some(timetable) = &self.timetable else {
            return Vec::new();
        };
        let mut due = Vec::new();
        for scheduled in &timetable.crons {
            let key = scheduled.key();
            let mark = self.marks.get(&key).copied().unwrap_or(now);
            if let Some(slot) = scheduled.cron.latest_in(mark, now) {
                due.push(Due {
                    scheduled: scheduled.clone(),
                    slot,
                });
                self.unsaved = true;
            }
            // Un reloj que va hacia atrás (NTP) no hace repetir horas ya atendidas.
            self.marks.insert(key, mark.max(now));
        }
        due
    }

    /// Hay marcas que guardar.
    pub fn is_unsaved(&self) -> bool {
        self.unsaved
    }

    /// Las marcas tal como se guardan.
    pub fn marks(&self) -> Vec<ScheduleMark> {
        self.marks
            .iter()
            .map(|((workflow_path, cron), until)| ScheduleMark {
                workflow_path: workflow_path.clone(),
                cron: cron.clone(),
                checked_until: *until,
            })
            .collect()
    }

    pub fn saved(&mut self) {
        self.unsaved = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEPLOY: &str = ".github/workflows/deploy.yml";
    /// 2026-12-10 05:17 UTC, la hora del `cron` de portfolio.
    const SLOT: u64 = 1_796_879_820;

    fn repo(workflows: &[&str]) -> RepoConfig {
        RepoConfig {
            owner: "juanmmm21".into(),
            name: "portfolio".into(),
            workflows: workflows.iter().map(|name| (*name).to_owned()).collect(),
            secrets: None,
        }
    }

    fn file(path: &str, source: &str) -> WorkflowFile {
        WorkflowFile {
            path: path.into(),
            source: source.into(),
        }
    }

    fn deploy(crons: &[&str]) -> WorkflowFile {
        let schedule: String = crons
            .iter()
            .map(|cron| format!("    - cron: '{cron}'\n"))
            .collect();
        file(
            DEPLOY,
            &format!(
                "name: Build & deploy\non:\n  push:\n  schedule:\n{schedule}\
                 jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n"
            ),
        )
    }

    fn ci() -> WorkflowFile {
        file(
            ".github/workflows/ci.yml",
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n",
        )
    }

    fn mark(cron: &str, until: u64) -> ScheduleMark {
        ScheduleMark {
            workflow_path: DEPLOY.into(),
            cron: cron.into(),
            checked_until: until,
        }
    }

    #[test]
    fn only_watched_workflows_with_a_schedule_count() {
        let files = [ci(), deploy(&["17 5 * * *", "0 12 * * 1"])];
        let table = timetable("abc", &files, &repo(&[]));
        assert_eq!(table.head, "abc");
        let crons: Vec<_> = table
            .crons
            .iter()
            .map(|scheduled| {
                (
                    scheduled.workflow_path.as_str(),
                    scheduled.cron.expression(),
                )
            })
            .collect();
        assert_eq!(crons, [(DEPLOY, "17 5 * * *"), (DEPLOY, "0 12 * * 1")]);
        assert_eq!(table.crons[0].workflow_name, "Build & deploy");
        assert!(table.problems.is_empty());

        assert!(
            timetable("abc", &files, &repo(&["ci.yml"]))
                .crons
                .is_empty()
        );
        let broken = [file(".github/workflows/bad.yml", "on: [push\n")];
        let table = timetable("abc", &broken, &repo(&[]));
        assert!(table.crons.is_empty());
        assert_eq!(table.problems.len(), 1);
        assert!(table.problems[0].starts_with(".github/workflows/bad.yml: "));
    }

    #[test]
    fn a_new_cron_waits_for_its_next_slot() {
        let mut schedules = Schedules::default();
        let now = SLOT + 30;
        schedules.set_timetable(
            timetable("abc", &[deploy(&["17 5 * * *"])], &repo(&[])),
            now,
        );
        assert_eq!(schedules.head(), Some("abc"));
        assert!(schedules.is_unsaved(), "the new mark has to be kept");
        assert!(
            schedules.due(now).is_empty(),
            "05:17 was not after it appeared"
        );
        assert!(schedules.due(now + 3600).is_empty());

        let tomorrow = SLOT + 86_400;
        let due = schedules.due(tomorrow + 5);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].slot, tomorrow);
        assert_eq!(due[0].scheduled.cron.expression(), "17 5 * * *");
        assert!(schedules.due(tomorrow + 65).is_empty(), "once per slot");
        assert_eq!(schedules.marks(), [mark("17 5 * * *", tomorrow + 65)]);
    }

    #[test]
    fn a_slot_missed_while_stopped_runs_once_on_start() {
        // Guardada la víspera por la noche; el PC arranca tres días después a las 09:00.
        let mut schedules = Schedules::from_marks(vec![mark("17 5 * * *", SLOT - 8 * 3600)]);
        assert!(schedules.due(SLOT).is_empty(), "no timetable yet");
        let now = SLOT + 3 * 86_400 + 4 * 3600;
        schedules.set_timetable(
            timetable("abc", &[deploy(&["17 5 * * *"])], &repo(&[])),
            now,
        );
        assert!(!schedules.is_unsaved(), "same crons, same marks");
        let due = schedules.due(now);
        assert_eq!(due.len(), 1, "one run, not four");
        assert_eq!(due[0].slot, SLOT + 3 * 86_400);
        assert!(schedules.is_unsaved());
        schedules.saved();
        assert!(!schedules.is_unsaved());
    }

    #[test]
    fn a_changed_workflow_keeps_the_marks_of_the_crons_it_still_has() {
        let mut schedules = Schedules::from_marks(vec![
            mark("17 5 * * *", SLOT - 60),
            mark("0 0 * * *", SLOT - 60),
        ]);
        schedules.set_timetable(
            timetable("def", &[deploy(&["17 5 * * *", "30 6 * * *"])], &repo(&[])),
            SLOT + 3600,
        );
        assert!(schedules.is_unsaved(), "one cron gone, one new");
        assert_eq!(
            schedules.marks(),
            [
                mark("17 5 * * *", SLOT - 60),
                mark("30 6 * * *", SLOT + 3600)
            ]
        );
        let due = schedules.due(SLOT + 3600);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].slot, SLOT);
    }

    #[test]
    fn a_clock_going_back_does_not_repeat_a_slot() {
        let mut schedules = Schedules::from_marks(vec![mark("17 5 * * *", SLOT - 60)]);
        schedules.set_timetable(
            timetable("abc", &[deploy(&["17 5 * * *"])], &repo(&[])),
            SLOT,
        );
        assert_eq!(schedules.due(SLOT + 10).len(), 1);
        assert!(schedules.due(SLOT - 30).is_empty());
        assert!(schedules.due(SLOT + 50).is_empty());
    }
}

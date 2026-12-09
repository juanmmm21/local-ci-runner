# ADR 0017 — El demonio ejecuta: workspace vacío, id de SQLite y fotos guardadas al acabar

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

Con el ADR 0016 `lcr daemon` sabía qué workflows dispara cada cambio, pero solo lo decía. Para
ejecutarlos faltaba decidir de dónde sale el código de cada job (no hay checkout local), qué id
lleva cada ejecución (los re-runs del ADR 0015 tienen que poder encontrarla), cómo conviven
varias ejecuciones a la vez y cuándo se da un cambio por atendido para no perderlo ni repetirlo.

## Decisión

1. **Un solo motor de ejecución** (`lcr-cli/src/execute.rs`) para `lcr run` y `lcr daemon`:
   planificador, jobs, historial, checks y log. Solo cambia el workspace (`JobWorkspace`: copia
   del checkout, `--bind` o carpeta vacía) y si el job lleva token (`JobTokens`).
2. **Workspace vacío y `actions/checkout` de verdad**, como en GitHub. No se clona nada por
   adelantado: cada job recibe su `GITHUB_TOKEN` (ADR 0012, limitado a su repo y a su
   `permissions:`, anulado al acabar) y el propio paso de checkout baja el código. Así un workflow
   que no hace checkout no lo tiene, como en GitHub, y el token nunca pasa por la línea de órdenes
   ni por el log de lcr.
3. **Pull requests sobre el commit de fusión de prueba** (`refs/pull/<n>/merge`, su SHA en
   `github.sha`), con `github.event.pull_request` como lo manda GitHub; los checks se cuelgan de
   la **punta de la rama**, que es donde los enseña la página del pull request.
4. **Forks**: token de solo lectura (`JobTokenPermissions::restrict_to_read`, cada permiso rebajado
   se cuenta en el check) y sin caché de dependencias (ADR 0011). Secretos no hay todavía.
5. **El id de la ejecución es el de SQLite**: `github.run_id`, `run_number` y el `external_id`
   de los checks (`lcr-<id>-<unidad>`). Si el historial falla, la hora, como en `lcr run`.
6. **Dos tareas en el mismo hilo** unidas por canales: una sondea y pide ejecuciones, otra las
   corre (varias a la vez). Un semáforo comparte `max-jobs` entre todas las ejecuciones; cada
   job espera su plaza antes de pasar su check a «en curso».
7. **La foto de un repo se guarda cuando todo lo que trajeron sus sondeos ha terminado** (y no
   queda nada por reintentar). Si el demonio se para a medias, al volver ve otra vez esos cambios
   y los lanza de nuevo: mejor repetir que perder. Las ejecuciones van atadas al proceso
   (`tied_to_process`), así que al arrancar `recover_interrupted` cierra las que quedaron a medias
   en vez de dejarlas en cola para siempre; no se retoman, se repiten.
8. **Lo que aún no se puede atender se reintenta** en la vuelta siguiente, hasta 10 veces: un
   pull request cuyo commit de fusión GitHub todavía calcula (`MergeCommit::NotReady`) o un fallo
   al leer los workflows.
9. **Un workflow que no se puede planificar** (matriz imposible, por ejemplo) deja un check
   fallido con el nombre del workflow y el motivo: sin él, el fallo no se vería en GitHub.

## Consecuencias

- `--dry-run` deja de ser obligatorio; sigue sirviendo para ver qué se lanzaría sin tocar nada,
  y en seco la foto ya no se guarda en cuanto se ve un cambio.
- Un corte a mitad de un job deja su check de GitHub «en curso» hasta que el cambio se vuelve a
  lanzar y crea checks nuevos con el mismo nombre (GitHub enseña el último).
- Cada job hace un `git fetch` del repo en vez de una copia local: unos segundos más, a cambio
  de probar exactamente lo que está en GitHub.
- Falta en el demonio: re-runs desde GitHub y `concurrency` entre ejecuciones (porción siguiente)
  y la unidad de systemd.

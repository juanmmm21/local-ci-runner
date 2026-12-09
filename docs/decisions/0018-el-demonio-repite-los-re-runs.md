# ADR 0018 — El demonio repite los «Re-run» de GitHub desde su historial

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

El ADR 0015 dejó la detección de los «Re-run» (el check suite de la App vuelve a `queued`) y el
ADR 0017 hizo que el id de cada ejecución del demonio sea el de SQLite y vaya en el
`external_id` de sus checks. Faltaba repetir la ejecución. La fila de `runs` guarda workflow,
evento, ref y commit, pero no lo bastante para rehacer el contexto `github`: la carga del evento
(`github.event`, con el número y las ramas del pull request), `head_ref`/`base_ref`, el commit
donde se cuelgan los checks (en un pull request, la punta de su rama, no el de fusión), si venía
de un fork y qué intento era.

## Decisión

1. **Cada ejecución del demonio guarda su semilla** (`run_seeds`, migración 4 de `lcr-queue`):
   un JSON opaco para el almacén, que escribe y lee `lcr-cli/src/daemon/rerun.rs` (`RunSeed`:
   carga del evento, actor, `head_ref`, `base_ref`, commit de los checks, `run_attempt` y si
   viene de un fork). `lcr run` no guarda semilla: sus ejecuciones no se repiten desde GitHub.
2. **Repetir es lo de GitHub**: el mismo commit, ref, evento y carga, con `run_attempt` + 1. No se
   vuelven a mirar los filtros de `on:` ni `[skip ci]`, y el workflow se lee **en el commit que
   corrió**, no en la punta de la rama. Si el workflow ya no se vigila en la configuración, no se
   repite. La repetición es una ejecución nueva en el historial (id nuevo, `run_id` nuevo, checks
   nuevos con el mismo nombre); lo que la une a la original es el número de intento.
3. **Un fork sigue siendo un fork al repetir**: la semilla lo recuerda, así que la repetición va
   con token de solo lectura y sin caché de dependencias, como la primera.
4. **Qué commits se vigilan**: cada vez que el demonio lanza (o repite) una ejecución vigila el
   commit de sus checks durante 7 días (`RERUN_WINDOW_DAYS`). Al arrancar vuelve a vigilar los
   de las ejecuciones de esa ventana a partir de las semillas, así que un «Re-run» pulsado con el
   demonio parado se recoge al volver.
5. **Lo que no se puede repetir se dice en el log y no se reintenta**: un check cuyo id no está
   en el historial (de otro `lcr`, o de `lcr run --checks`), una ejecución sin semilla, un
   workflow que ya no existe en ese commit o que no se puede leer. El suite ya se dio por
   entregado, así que el log pide volver a pulsar el botón.

## Consecuencias

- Probado contra GitHub el 2026-12-09 en `685adf7`: el demonio corrió la CI (`lcr-1-0`), el
  `rerequest` del check la repitió como intento 2 (`lcr-2-0`) y, con el demonio parado, otro
  `rerequest` se recogió al arrancar como intento 3. El suite acaba `completed`/`success`.
- `POST /check-runs/{id}/rerequest` solo lo acepta el token de la App (con el de un usuario
  GitHub contesta 404); el botón de la web sí funciona para el dueño del repo.
- Cada commit vigilado cuesta una petición por vuelta, casi siempre un `304` que no gasta cuota;
  con 50 commits por repo como mucho (ADR 0015).

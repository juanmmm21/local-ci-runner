# ADR 0019 — El demonio aplica el `concurrency` de workflow entre ejecuciones

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

El ADR 0010 dejó en `lcr-queue` las reglas de GitHub para los grupos de `concurrency` entre
ejecuciones (`claim_group`, `release_group`, `cancel_pending_run`), con la idea de que el
demonio solo tuviera que pedir sitio, cancelar lo que le dijeran y arrancar lo que le
devolvieran. Hasta ahora el demonio corría todas las ejecuciones a la vez y compartían un único
aviso de Ctrl+C, así que dos pushes seguidos a `main` corrían en paralelo aunque el workflow
dijera `ci-${{ github.ref }}` con `cancel-in-progress: true`.

## Decisión

1. **Cada ejecución se apunta en el historial antes de pedir el grupo** (hace falta su id en
   SQLite) y después pide sitio con `claim_group(GroupHolder::Run)`. El grupo se evalúa con los
   contextos de la ejecución (`github`, sin `inputs`: el demonio no lanza `workflow_dispatch`);
   un error sale con la ruta del campo (`concurrency.group: …`), no con la de un job.
2. **Lo que dice el almacén se hace tal cual**: `Running` arranca; `Pending` espera en memoria
   sin crear checks; `Rejected` (fila de `queue: max` llena) se cierra cancelada; los
   `displaced` que esperaban se cierran con `cancel_pending_run` y un check cancelado con el
   nombre del workflow que dice qué ejecución más nueva ocupa su sitio; `cancel_running` cancela
   la que corre por su propio aviso.
3. **Un aviso de cancelar por ejecución** (`watch` propio). El Ctrl+C global se reparte entre
   todas las que corren; las que esperan se cierran canceladas («lcr daemon stopped») con su check.
4. **El grupo se libera cuando la ejecución ha terminado del todo** (historial cerrado y
   contenedores borrados) y entonces arranca la que devuelve `release_group`.
5. **Si el grupo no se puede apuntar** (base de datos caída, ejecución sin historial), la
   ejecución no corre y su check dice por qué: correrla sin grupo podría solaparla con otra, y
   eso no se finge.
6. Las que esperan cuentan como «en vuelo» para la foto del repo: si el demonio se para, el
   evento se vuelve a ver al arrancar.
7. Al arrancar, `recover_interrupted` ya cierra las ejecuciones del proceso anterior (van atadas
   a él) y limpia sus sitios en los grupos, así que no bloquean (probado en
   `recovery_hands_the_group_to_the_next_in_line`).

## Consecuencias

- Probado en GitHub con este repo: dos pushes a `main` con el demonio en marcha; el segundo
  canceló al primero, esperó a que soltara el grupo y pasó en verde. El check de `lcr` del
  primero quedó cancelado igual que el de GitHub Actions.
- El `concurrency` de **job** que coincide entre ejecuciones (`GroupHolder::Job`) no se aplica
  todavía entre ejecuciones del demonio: dentro de una ejecución sí lo serializa el
  `Scheduler`. Va en una porción aparte.
- Una ejecución que espera no tiene check hasta que arranca o se cancela; GitHub enseña algo
  parecido («Pending»), pero sin decir por quién espera.

# ADR 0010 — `concurrency` entre ejecuciones

- Estado: aceptada
- Fecha: 2026-12-06

## Contexto

El ADR 0009 resolvió `concurrency` de job dentro de una ejecución: el planificador corre uno de
cada grupo a la vez. Pero lo normal en los workflows reales (`fleet`, `rvscope`) es el
`concurrency` de workflow, `ci-${{ github.ref }}` con `cancel-in-progress: true`, que solo actúa
entre ejecuciones distintas: un push nuevo a la misma rama cancela la ejecución anterior. Eso lo
necesita el demonio (Fase 6), que verá llegar ejecuciones mientras otras corren y puede
reiniciarse a mitad.

La documentación de GitHub fija las reglas: como mucho uno corre en el grupo; el que llega
espera y, por defecto, cancela y sustituye al que esperaba; con `cancel-in-progress` cancela
también al que corre. Hay una opción más nueva, `queue: max`, que deja esperar hasta 100 en fila
por orden de llegada (los que no caben se cancelan) y que no se puede combinar con
`cancel-in-progress: true`. Los grupos son del repo y no distinguen mayúsculas.

## Decisión

1. **El estado de los grupos vive en SQLite** (`concurrency_slots`, migración 2 de `lcr-queue`):
   repo, clave del grupo en minúsculas y nombre tal como se escribió, dueño (una ejecución o un
   job, nunca los dos) y si corre o espera. Un índice único parcial impide que haya dos
   corriendo en el mismo grupo aunque haya un fallo en el código.
2. **El almacén decide y quien lo usa ejecuta**, igual que con el `Scheduler`:
   `Store::claim_group` devuelve si el nuevo corre, espera o queda rechazado, a quiénes sustituye
   (`displaced`, ya fuera del grupo) y a quién hay que cancelar (`cancel_running`, que sigue
   ocupando el grupo hasta que se libera: el nuevo no arranca mientras queden sus
   contenedores). `Store::release_group` saca a uno y devuelve quién pasa a correr.
3. **Las operaciones que escriben van en transacción `IMMEDIATE`**: con dos procesos `lcr` a la
   vez, una transacción diferida falla al pasar de leer a escribir sin esperar al
   `busy_timeout`; así uno espera al otro y nunca corren los dos.
4. **Los restos no bloquean**: cada vez que se toca un grupo se quitan los dueños que ya
   terminaron sin liberarlo y, si queda libre, entra el primero que esperaba. Al arrancar,
   `recover_interrupted` hace lo mismo con todos los grupos y devuelve a quién hay que arrancar.
5. **Sustituir a una ejecución que esperaba la cierra como cancelada**
   (`Store::cancel_pending_run`), con el motivo en el log de sus jobs, aunque aún no tuviera
   jobs (por `conclude_run` sería «saltada»; GitHub la enseña cancelada). Si tenía algún job en
   curso es un error: ese se cancela de verdad con su `CancelHandle`.
6. **`queue` se lee en el parser** (`single` o `max`, otro valor es error en
   `concurrency.queue`); `max` con `cancel-in-progress: true` literal es error al validar, y si
   `cancel-in-progress` es una expresión, al evaluarla (`resolve_concurrency`).
7. **Los grupos se comparan sin mayúsculas** también dentro de una ejecución (el `Scheduler`).

## Consecuencias

- El demonio podrá aplicar el `concurrency` de workflow y el de job entre ejecuciones con las
  reglas de GitHub sin lógica propia: pedir sitio al encolar, cancelar lo que le digan, arrancar
  lo que le devuelvan al liberar.
- `lcr run` no lo usa: una sola ejecución no compite consigo misma por el grupo de workflow.
- El orden de la fila es el de llegada al grupo (el `id` de la fila), como dice GitHub, no el
  del evento que disparó cada ejecución.

# ADR 0020 — El demonio aplica el `concurrency` de job entre ejecuciones

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

El ADR 0019 llevó al demonio el `concurrency` de workflow. El de job (`jobs.<id>.concurrency`)
solo lo aplicaba el `Scheduler` dentro de una ejecución: dos ejecuciones con un job del mismo
grupo (un `deploy` con `concurrency: deploy-prod`) corrían a la vez. En GitHub los grupos son del
repo y valen igual para ejecuciones enteras que para jobs, así que un job puede chocar con otro
job o con una ejecución entera de otro workflow.

## Decisión

1. **El job pide el grupo justo antes de arrancar**, en el motor común (`execute.rs`), no en el
   `Scheduler`: `lcr-queue` sigue sin E/S y el planificador sigue viendo el job «en curso». La
   espera va antes de coger plaza de CPU y antes de marcar el check en curso, así que el check
   queda en cola mientras espera y no ocupa sitio de otros jobs.
2. **Un coordinador por demonio, `JobGroups`**, que posee el almacén de grupos (también lo usa el
   demonio para los de workflow) y lleva qué jobs de este proceso esperan y cómo cancelarlos
   (`CancelHandle`, que ahora se puede clonar). `claim` aplica lo que diga `claim_group`: los
   sustituidos se cierran cancelados con el nombre del job y la ejecución más nuevos; el que
   corre, con `cancel-in-progress`, se cancela por su `CancelHandle`; los que el grupo deja pasar
   arrancan. Al acabar el job, `leave` libera el grupo y da el turno al siguiente.
3. **Lo que toque a ejecuciones enteras va al demonio por un canal** (`RunGroupEvent`: arrancar,
   cerrar sustituida, cancelar), porque las ejecuciones que esperan viven en sus `Lanes`. El
   demonio pasa por `JobGroups` también lo de sus propios grupos de workflow, así que un grupo
   compartido entre job y ejecución funciona en los dos sentidos.
4. **Un job no espera a su propia ejecución**: si su ejecución ya corre con ese mismo grupo de
   workflow, el job entra sin apuntarse (si no, se esperaría a sí mismo para siempre).
5. **Cancelar mientras espera** (Ctrl+C, `fail-fast`, `cancel-in-progress` de la ejecución) lo
   saca del grupo y lo cierra cancelado sin correr, con su motivo en el log y en el check.
6. **Si el grupo no se puede apuntar** (base de datos, job sin historial), el job no corre y su
   check dice por qué, igual que en el ADR 0019.
7. `lcr run` no lo usa (`job_groups: None`): una sola ejecución ya la serializa el `Scheduler`.

## Consecuencias

- Probado con Docker: dos ejecuciones con un job del mismo grupo; la segunda espera a que la
  primera termine o, con `cancel-in-progress`, la cancela al segundo de empezar y arranca después.
  Ninguno de los workflows de Juan usa hoy `concurrency` de job, así que no se ha probado contra
  GitHub.
- Dentro de una misma ejecución sigue mandando el `Scheduler` (serializa, no descarta), como
  dice el ADR 0009.

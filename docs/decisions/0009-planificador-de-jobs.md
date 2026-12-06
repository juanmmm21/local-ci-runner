# ADR 0009 — Planificador de jobs: `needs`, `if:`, `fail-fast` y límites

- Estado: aceptada
- Fecha: 2026-12-04

## Contexto

Hasta la Fase 4, `lcr run` corría un único job sin `needs`, con su matriz una combinación tras
otra. Los workflows reales encadenan jobs (`release` necesita `test`, `publish` necesita `build`),
pasan salidas de unos a otros, sacan la matriz de un job anterior
(`fromJSON(needs.setup.outputs.matrix)`) y deciden con `if:` qué corre tras un fallo. Sin esas
reglas, lo que no sea un job suelto se finge o no se corre.

GitHub documenta el comportamiento por partes (contexto `needs`, funciones de estado,
`jobs.<id>.if`, `strategy`); algunos detalles solo se ven usándolo.

## Decisión

1. **Máquina de estados pura** (`lcr_queue::Scheduler`), sin Docker, red ni base de datos. Quien
   la usa le pide decisiones (`Queued`, `Start`, `Cancel`, `Concluded`), las ejecuta y le devuelve
   cada job terminado. Así las reglas se prueban sin contenedores y el demonio (Fase 6) usará la
   misma pieza que `lcr run`.
2. **Un job se resuelve cuando todos sus `needs` han terminado**: se evalúa su `if:` (solo con
   `github`, `needs`, `vars` e `inputs`, sin `matrix`, una vez por job) y después se expande su
   matriz, ya con `needs` relleno. Las matrices aplazadas del plan dejan de ser un caso aparte.
3. **Estado para `success()`/`failure()` en el `if:` de un job**: se miran todos los jobs
   anteriores, directos e indirectos. Ejecución cancelada → `cancelled()`; algún fallo →
   `failure()`; alguno saltado o cancelado sin fallo → ni `success()` ni `failure()` (estado
   nuevo `JobStatus::Skipped`, solo a este nivel). Por eso un saltado arrastra a los que dependen
   de él, salvo que su `if:` diga otra cosa.
4. **`needs.<job>.result`** de una matriz es el de todas sus combinaciones, con las reglas de la
   conclusión de la ejecución (`conclude_run`). **Un fallo con `continue-on-error` cuenta como
   `success`**: no hace fallar la ejecución ni salta a los que dependen de él.
5. **Salidas de una matriz**: se juntan según acaban las combinaciones y la última que da un valor
   no vacío gana, como en GitHub. **Una salida que contiene un valor enmascarado no sale del job**
   (aviso en el log), igual que en el runner oficial: los secretos no viajan por `needs`.
6. **`fail-fast`** (por defecto, sí): un fallo sin `continue-on-error` en una combinación cancela
   las demás de esa matriz, las que corren y las que esperan; los demás jobs siguen.
   **`max-parallel`** limita las combinaciones a la vez de un job (un valor menor que 1 es error
   del campo). Además hay un **límite global** de jobs a la vez: `--max-jobs N`, por defecto la
   mitad de los núcleos entre 1 y 4 (cada job tiene 2 CPU y 8 GiB por defecto, ADR 0002).
7. **Cancelar** (Ctrl+C, o `cancel-in-progress` de un grupo de `concurrency`): lo que corre se cancela, lo que
   esperaba en cola se cierra como cancelado, y los jobs que aún esperaban a sus `needs` se
   evalúan con `cancelled()` verdadero: los de `always()`/`cancelled()` corren, el resto queda
   cancelado. Cada job tiene su propio `CancelHandle`, así que un `always()` posterior arranca
   con un token limpio.
8. **Lo no soportado se cierra como fallo con el motivo**: un job que llama a un workflow
   reutilizable, un `if:` que no se evalúa o una matriz que no se expande.
9. **`lcr run`** corre el workflow entero; con `--job X`, X y todo lo que necesita (directa o
   indirectamente). Con varios jobs a la vez, cada línea del log lleva el nombre del job. Con
   `--bind` (todos en la misma carpeta) van de uno en uno.
10. **`concurrency` de job dentro de una ejecución**: el grupo se evalúa por combinación de la
    matriz y el planificador corre como mucho un job de cada grupo a la vez; con
    `cancel-in-progress: true`, el que espera para entrar cancela al que corre. Dentro de una
    misma ejecución los jobs se serializan en vez de descartarse (todos hacen falta); el descarte
    del que esperaba es cosa de `concurrency` entre ejecuciones y va con el demonio.
11. **Las salidas de los jobs no se guardan en SQLite**: `lcr run` vive en un solo proceso y, si
    se corta, `recover_interrupted` cancela lo pendiente, así que no hace falta retomarlo. Cuando
    el demonio (Fase 6) necesite retomar ejecuciones tras un reinicio, se guardarán solo las que
    no lleven ningún valor enmascarado (que, por el punto 5, ya no salen del job).

## Consecuencias

- Los workflows con `needs` corren tal cual, incluidas las matrices dinámicas.
- Los jobs se apuntan en el historial al entrar en cola, no todos al principio: hasta que un job
  tiene sus `needs` no se sabe cuántas combinaciones tendrá ni si se salta.
- El estado `Skipped` de `JobStatus` existe solo para el `if:` de un job; los pasos nunca lo ven.

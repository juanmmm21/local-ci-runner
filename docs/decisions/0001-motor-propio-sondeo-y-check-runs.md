# ADR 0001 — Motor propio, sondeo de GitHub y check runs desde una GitHub App

- Estado: aceptada
- Fecha: 2026-12-02

## Contexto

Juan quiere que la CI de sus repos corra en su PC con Ubuntu en vez de en los runners alojados de
GitHub, para no gastar minutos de Actions. Sus 48 workflows actuales tienen que funcionar **sin
tocarlos**: casi todos son `runs-on: ubuntu-latest` con `actions/checkout`, `actions/setup-python`,
`dtolnay/rust-toolchain`, `actions/setup-node`, `Swatinem/rust-cache`, `actions/cache` y
`actions/upload-artifact`. El resultado tiene que volver a GitHub como checks con sus logs, para
verlo en el commit y en las pull requests igual que hoy. El PC está en casa, detrás de NAT.

Hay dos maneras conocidas de ejecutar Actions fuera de GitHub:

- **El runner oficial como self-hosted** (con contenedores efímeros y configuración JIT, como hace
  actions-runner-controller). Es compatible al cien por cien, pero solo recoge jobs con
  `runs-on: self-hosted` (u otra etiqueta propia): obliga a editar todos los workflows, y en repos
  públicos un runner self-hosted ejecuta código de cualquier pull request de un fork. Además, el
  protocolo entre el runner y GitHub no es público.
- **Un motor que interpreta el YAML** (como `act`): lee el workflow, evalúa las expresiones,
  expande la matriz, ordena los jobs y ejecuta los pasos en contenedores. No toca los workflows,
  pero hay que reimplementar la semántica de Actions y nunca será compatible al cien por cien.

## Decisión

1. **Motor propio que interpreta los workflows.** Es la única opción que cumple «sin tocarlos», y
   es justo la parte con miga técnica (lenguaje de expresiones, matriz, grafo de jobs, acciones de
   JavaScript, compuestas y de Docker). Lo que no se soporte se informa en el check como no
   soportado y con el motivo; nunca se da por bueno.
2. **Disparo por sondeo de la API REST**, no por webhooks: el PC no tiene un punto de entrada
   público y abrir uno (túnel, reenvío de puertos) es superficie de ataque para nada. Las
   peticiones son condicionales (`ETag` / `If-None-Match`): una respuesta 304 no gasta cuota.
   Si algún día hace falta inmediatez, los webhooks entran como segundo disparador sin cambiar la
   cola.
3. **Resultado como check runs de una GitHub App.** La API de checks solo admite escritura desde
   una GitHub App (un token personal solo puede poner estados de commit, sin logs). Un check run
   por job, con el mismo nombre que le daría GitHub (`<job>` o `<job> (<valores de la matriz>)`),
   el log al final del texto del check (truncado a su límite de 65 535 caracteres, con el log
   entero guardado en local) y las anotaciones de `::error` / `::warning` en los ficheros.
4. **Aislamiento**: un contenedor Docker desechable por job, gestionado con la API del demonio
   (`bollard`). Sin `--privileged`, sin el socket de Docker montado, con límites de CPU y memoria
   y el contenedor borrado al acabar pase lo que pase. `ubuntu-latest` se traduce a una imagen
   configurable que imite el runner de GitHub.
5. **Secretos solo para código de confianza**: los eventos de pull requests que vienen de forks
   nunca reciben secretos (como hace GitHub).
6. **Caché de dependencias** en volúmenes con nombre por repo (registro de Cargo, pip, npm…), que
   sobreviven al contenedor.
7. **Estado en SQLite**: cola de trabajos, ejecuciones, jobs y logs; sobrevive a un reinicio.
8. **Crates** de responsabilidad única que se crean cuando hacen falta: `lcr-workflow` (puro: modelo
   del YAML, expresiones, matriz, grafo), `lcr-exec` (Docker), `lcr-github` (API y App),
   `lcr-queue` (SQLite) y `lcr-cli` (binario `lcr`, que también lleva el demonio).

## Consecuencias

- Mientras GitHub tenga Actions activado en un repo, sus runners seguirán ejecutando los mismos
  workflows. Apagarlo repo a repo lo decide Juan cuando el runner pase sus workflows; hasta
  entonces los dos conviven y los checks de `lcr` se distinguen por la App que los firma.
- La compatibilidad se mide con los workflows reales de Juan, copiados en `tests/fixtures/`.
- Juan tiene que crear la GitHub App (gratis) e instalarla en sus repos cuando llegue la fase de
  GitHub; el runner no la crea por él.

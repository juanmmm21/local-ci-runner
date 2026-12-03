# ADR 0005 — Cómo corren las acciones compuestas

- Estado: aceptada
- Fecha: 2026-12-03

## Contexto

Una acción compuesta (`runs.using: composite`) es una lista de pasos que se ejecuta dentro del
paso que la usa. Es de las más usadas en los workflows de Juan (`dtolnay/rust-toolchain`) y en
las acciones locales de cualquier repo (`./.github/actions/setup`). Sus pasos pueden ser `run`
o `uses:` de cualquier tipo, incluidas otras compuestas, y GitHub les da un entorno distinto al
de los pasos del job.

## Decisión

1. **Cada nivel tiene su propio entorno de pasos.** `JobEnvironment::enter_composite` saca del
   del job (o de la compuesta de fuera) uno nuevo con los pasos de la acción, el contexto
   `inputs` evaluado de `with:` o del `default`, un contexto `steps` propio, `github.action_path`
   y `GITHUB_ACTION_PATH`, y sin `defaults.run` ni `secrets` (usar `secrets` dentro es un error,
   como en GitHub). El `env` del paso que usa la acción queda por encima de `GITHUB_ENV` y por
   debajo del `env` de cada paso de dentro. El mismo bucle del job (`Driver::unit`) recorre
   esos pasos, así que `if:`, `continue-on-error`, cancelación y comandos de fichero funcionan
   igual dentro que fuera.
2. **`success()` y `failure()` dentro miran el estado de la acción**, no el del job, igual que
   el runner oficial con `github.action_status`; `cancelled()` sigue mirando el job. El paso que
   usa la acción falla si falla alguno de dentro (tras su `continue-on-error`).
3. **`GITHUB_ENV` y `GITHUB_PATH` de dentro llegan al job**: el entorno de dentro empieza con lo
   del de fuera y, al acabar, el de fuera se queda con lo suyo.
4. **`timeout-minutes` del paso que usa la acción** pone un plazo a todos sus pasos (los de
   dentro no pueden tener uno propio): el que esté corriendo se mata y los que quedan no corren.
5. **Huecos sin choques**: los pasos de cada compuesta toman huecos (script, ficheros de
   comandos, PID) a partir del último usado en el job, así que dos usos de la misma acción
   nunca comparten ficheros.
6. **Acciones de dentro**: las remotas de una compuesta remota se bajan en el «Set up job», hasta
   los 10 niveles que permite GitHub (más hondo, el paso falla diciéndolo). Las de una compuesta
   local solo se conocen al llegar a su paso, con el contenedor ya en marcha, que no admite
   montajes nuevos: se bajan entonces y **se copian** al contenedor en la misma ruta en la que se
   montarían (`/github/actions/<owner>/<repo>/<sha>`), sin seguir enlaces simbólicos. La copia
   vive en la capa del contenedor, así que tampoco puede tocar la caché compartida.
7. **`post` de las de JavaScript de dentro** corre al final del job como paso propio, en el
   orden inverso de siempre, con el `GITHUB_ENV` de ese momento. **Su `pre` no se corre** y se
   avisa en el log del paso.
8. **En el log**, cada paso de dentro sale como cabecera dentro del paso que usa la acción, como
   en GitHub; los pasos del check run siguen siendo los del workflow.

## Consecuencias

- `dtolnay/rust-toolchain@stable` corre de verdad: instala rustup y el toolchain, deja `cargo`
  en el `PATH` de los pasos siguientes y da sus salidas (probado con Docker y red).
- Una acción local compuesta que usa remotas tarda lo que tarde bajarlas al llegar a su paso, no
  en el «Set up job»; GitHub hace lo mismo.
- Si se descubre que GitHub sí corre el `pre` de las acciones anidadas, basta con lanzar esa
  fase al entrar en la compuesta: el estado por paso ya lo admite.

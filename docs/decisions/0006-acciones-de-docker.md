# ADR 0006 — Cómo corren las acciones de Docker

- Estado: aceptada
- Fecha: 2026-12-03

## Contexto

Una acción de Docker (`runs.using: docker`, o `uses: docker://imagen` en un paso) no corre
dentro del contenedor del job: GitHub lanza un `docker run` aparte con la imagen de la acción
(de un registro o construida desde su `Dockerfile`) y le monta el workspace, la carpeta de los
ficheros de comandos, la del evento y un `HOME` propio. En el PC de Juan el job ya está en un
contenedor, así que hay que decidir cómo ve el de la acción esas carpetas sin darle más de lo que
tiene el job: nada de socket de Docker, nada de privilegios y ninguna carpeta del host nueva.

Hasta ahora `RUNNER_TEMP` (scripts y ficheros de comandos) y el JSON del evento vivían en la capa
del contenedor del job, que otro contenedor no puede ver.

## Decisión

1. **Contenedor hermano por paso.** Cada paso de una acción de Docker corre en un contenedor
   propio, creado con la API (`bollard`), que hereda los montajes del job con `volumes_from`
   (workspace, código de las acciones de solo lectura) y comparte su red con
   `network_mode: container:<job>`, igual que en GitHub los dos están en la red del job. Lleva los
   mismos límites de CPU, memoria y procesos, `privileged: false`, `no-new-privileges` e `init`.
   Se borra siempre al acabar el paso; si se corta (tiempo agotado, cancelación), `kill_step` lo
   borra por sus etiquetas (`lcr.parent` y `lcr.slot`) y el `Drop` también. Al borrar el job se
   borran antes los hijos que queden, y los huérfanos caen en la limpieza de siempre porque
   llevan el PID dueño.
2. **Carpetas compartidas en volúmenes anónimos del job.** `/github/runner_temp`,
   `/github/workflow` y `/github/home` pasan a ser volúmenes anónimos del contenedor del job (se
   borran con él, `v: true`), así que el de la acción los ve en la misma ruta: `GITHUB_OUTPUT`,
   `GITHUB_ENV` y compañía valen igual y se leen después igual que en un paso `run`.
3. **Imágenes.** Las de registro se bajan si faltan. Las de `Dockerfile` se construyen con la API
   (constructor clásico, contexto = la carpeta del `Dockerfile` como en GitHub, sin seguir enlaces
   simbólicos), con la etiqueta `lcr-action:<remote|local>-<hash>` (FNV-1a de la carpeta de la
   acción y la ruta del `Dockerfile`, estable entre versiones de Rust). Las de acciones remotas
   (y de `docker://`) se preparan en el «Set up job», antes de arrancar el contenedor del job, y
   la de un commit ya construida se reutiliza siempre; si una no se puede bajar o construir, el
   job falla ahí, como en GitHub. Las de acciones locales se construyen al llegar a su paso, una
   vez por job (el `post` usa la del paso), porque su código puede haber cambiado. Un
   `runs.image` que sale de la carpeta de la acción es un error del paso con la ruta del campo.
4. **Entrada del contenedor.** `INPUT_*` como en las de JavaScript; `runs.env` y `runs.args`
   evaluados con el contexto `inputs` (el `env` de `runs` pisa al del paso y las variables por
   defecto de GitHub pisan a los dos); `runs.entrypoint` sustituye al `ENTRYPOINT` de la imagen.
   `pre-entrypoint` y `post-entrypoint` corren como fases `Pre`/`Post` del paso (con `pre-if` y
   `post-if`, `STATE_*` incluido), en un contenedor nuevo con la misma imagen y **sin `args`**.
   En `docker://` no hay manifiesto: todo `with:` llega como entrada, y `with.args` (partido por
   espacios, con comillas dobles que agrupan) y `with.entrypoint` son además los del contenedor.
   `HOME` es `/github/home`, el directorio de trabajo `/github/workspace`, y el `PATH` es el de la
   imagen: el de `GITHUB_PATH` habla de rutas del contenedor del job (si el paso pone un `PATH` a
   mano, va tal cual).
5. **Fallos del paso, no del runner.** Un `entrypoint` que no existe o no es ejecutable sale como
   salida de error y código 127/126 del paso; un fallo del demonio sí corta el job.

## Consecuencias

- `actions/hello-world-docker-action@v2` corre tal cual: se construye en el «Set up job», corre
  con un usuario sin privilegios y deja su salida en `GITHUB_OUTPUT` (los ficheros de comandos
  son escribibles por cualquiera). Probado con Docker y red, igual que una acción local con
  `Dockerfile`, `post-entrypoint` y un `timeout-minutes` que deja el contenedor borrado.
- Mientras corre una acción de Docker hay dos contenedores con los límites del job; el del job
  está parado esperando, así que el consumo real es el de uno.
- Sin verificar contra GitHub: que `pre-entrypoint`/`post-entrypoint` no reciban `args`, y el
  troceado exacto de `with.args` (se sigue lo que dice la documentación).
- Las imágenes construidas se quedan en el PC (etiquetadas `lcr.managed=true`); limpiarlas por
  tamaño encaja con la casilla de cachés de la Fase 4.
- Registros privados no se soportan todavía: la imagen tiene que poder bajarse sin credenciales.

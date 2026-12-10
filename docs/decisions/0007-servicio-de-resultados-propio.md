# ADR 0007 — Caché y artefactos con un servicio de resultados propio

- Estado: aceptada
- Fecha: 2026-12-03

## Contexto

`actions/cache`, `Swatinem/rust-cache` (que usa la misma librería, `@actions/cache`) y
`actions/upload-artifact`/`download-artifact` v4 o más nuevas no guardan nada en el runner: hablan
con el «servicio de resultados» de GitHub. Leído en el código que corre hoy (`actions/cache@v4`,
`upload-artifact@v7`, `download-artifact@v8`, `rust-cache@v2`):

- Las llamadas son **Twirp con JSON** (`POST {ACTIONS_RESULTS_URL}/twirp/github.actions.results.api.v1.<Servicio>/<Método>`,
  nombres de campo de protobuf, `Authorization: Bearer {ACTIONS_RUNTIME_TOKEN}`):
  `CacheService` (`GetCacheEntryDownloadURL`, `CreateCacheEntry`, `FinalizeCacheEntryUpload`) y
  `ArtifactService` (`CreateArtifact`, `FinalizeArtifact`, `ListArtifacts`,
  `GetSignedArtifactURL`, `DeleteArtifact`).
- El contenido no pasa por Twirp: el servicio devuelve **URL firmadas de Azure Blob Storage**.
  Las subidas usan siempre el SDK de Azure (`Put Blob` de una vez hasta 128 MiB; por encima,
  `Put Block` + `Put Block List`); las bajadas, si la URL no es de `*.blob.core.windows.net`, son
  un `GET` normal.
- La caché solo usa ese servicio si `ACTIONS_CACHE_SERVICE_V2` está puesta; si no, cae al protocolo
  v1 (`ACTIONS_CACHE_URL`), que GitHub ya apagó.
- Los artefactos sacan del token (un JWT que solo decodifican, no verifican) los ids de la
  ejecución y del job: `scp` con `Actions.Results:<run>:<job>`.

Sin esas variables las acciones avisan y siguen (la caché) o fallan (los artefactos), pero nunca
guardan nada. Sustituirlas por otras acciones obligaría a tocar los workflows, que es justo lo que
este proyecto no hace.

## Decisión

1. **`lcr` sirve su propio servicio de resultados**, compatible con el de GitHub en lo que esas
   acciones usan, en un crate nuevo `lcr-results` (servidor HTTP con `axum`, dentro del mismo
   proceso que ejecuta los jobs). Un solo servicio para caché y artefactos, como en GitHub.
2. **Dónde escucha.** En la IP de la pasarela de la red `bridge` de Docker (la de `docker0`,
   preguntada al demonio) y en un puerto libre: los contenedores de los jobs llegan a ella y no se
   abre nada a la red de casa. Los contenedores de las acciones de Docker comparten la red del
   job, así que también llegan.
3. **Token por job.** `lcr` emite para cada job un token con forma de JWT (cabecera y carga en
   base64url, firma aleatoria de 256 bits) con `scp = Actions.Results:<run>:<job>`. El servidor
   solo acepta tokens que ha emitido y que siguen vivos (se revocan al acabar el job). Es un
   secreto: se enmascara en el log.
4. **Variables, como el runner oficial.** `ACTIONS_RUNTIME_TOKEN`, `ACTIONS_RESULTS_URL` y
   `ACTIONS_CACHE_SERVICE_V2=True` van solo en el entorno de los pasos de acciones (JavaScript y
   Docker, también dentro de compuestas), no en los `run`. (`ACTIONS_CACHE_URL` se añadió
   después: ver la revisión al final.)
5. **Blobs.** Las URL «firmadas» son `http://<pasarela>:<puerto>/_lcr/blobs/<id>`, con un id
   aleatorio de 128 bits que vale de permiso (como una SAS) y tres tramos de ruta para que el SDK
   de Azure la acepte con host IP. El servidor implementa `Put Blob`, `Put Block` y
   `Put Block List` (lista XML con `Latest`/`Uncommitted`/`Committed`) y el `GET` de bajada, todo
   en streaming a disco, nunca en memoria.
6. **Caché en disco, en `~/.cache/lcr/results/cache/`**, por repositorio y por ref: cada entrada
   es una carpeta con `entry.json` (clave, versión, tamaño, fecha) y el archivo. Reglas de GitHub:
   - Se busca primero en la ref del job y después en la de la base (pull requests) y en la rama
     por defecto (`event.repository.default_branch`); en cada una, cada clave (la principal y
     luego las `restore-keys`, en orden) primero exacta y después como prefijo, la más nueva. La
     `version` (rutas + compresión) tiene que coincidir siempre.
   - Las entradas son inmutables: reservar una clave que ya existe, o que otro job está subiendo,
     devuelve `ok: false` y la acción lo cuenta como en GitHub.
   - La subida se escribe en una carpeta temporal del proceso y se publica con un `rename`
     atómico al finalizar; si otro proceso de `lcr` publicó la misma entrada antes, gana el
     primero. Las temporales de procesos muertos se borran al arrancar.
   - Tope de 10 GiB por entrada, como GitHub. La limpieza por tamaño y antigüedad va con la casilla
     de cachés de la Fase 4; al acertar se toca la fecha del archivo para poder hacerla por uso.
7. **Artefactos, en la misma pieza** (segundo incremento, hecho el 2026-12-03): el
   `ArtifactService` sobre los mismos blobs, leído en `upload-artifact@v7` y
   `download-artifact@v8`:
   - **Por ejecución**, en `~/.cache/lcr/results/runs/<run>/<id>/{artifact.json,archive}`: todos
     los jobs de la ejecución los ven, y una ejecución no puede nombrar los de otra (el
     `workflow_run_backend_id` de la petición tiene que ser el del token; si no, `permission_denied`).
     Crear y finalizar exige además el job del token.
   - **Nombre único** en la ejecución: repetirlo (subido o subiéndose) es `already_exists` (409),
     que la acción no reintenta y enseña con el mensaje. `overwrite: true` funciona porque la
     acción lista, borra y vuelve a crear.
   - **Ids crecientes que no se reutilizan** (un `last-id` por ejecución): `download-artifact` se
     queda con el de id mayor cuando hay varios con el mismo nombre.
   - **`FinalizeArtifact` comprueba tamaño y SHA-256** contra lo que dice la acción; si no casan,
     `invalid_argument` y la subida se tira. El digest guardado (`sha256:<hex>`) es el que
     `ListArtifacts` devuelve y `download-artifact` vuelve a comprobar al bajar.
   - **La bajada lleva el tipo guardado** (`mime_type` de `CreateArtifact`, `application/zip` por
     defecto) y `Content-Disposition` con `filename*` (RFC 5987): así la acción descomprime los zip
     y guarda tal cual, con su nombre, los subidos con `archive: false`.
   - **Caducidad**: la de `expires_at` (`retention-days`) o 90 días, como GitHub; los caducados no
     se listan y se borran al arrancar el servicio. `lcr run` dice al acabar dónde han quedado.
   - Los errores son de Twirp con `msg`, no `ok: false`: la acción enseña `msg` y, al ser 4xx, no
     reintenta; solo los 5xx se reintentan.

## Consecuencias

- Los workflows con `actions/cache` y `Swatinem/rust-cache` guardan y restauran de verdad entre
  ejecuciones de `lcr`, sin tocarlos.
- El servicio vive mientras vive el proceso que corre los jobs (`lcr run` hoy, el demonio en la
  Fase 6); no hace falta otro contenedor ni otro proceso.
- Si un cortafuegos bloquea `docker0 → host`, la caché falla con un aviso (como en GitHub cuando
  el servicio no responde) y el job sigue; el aviso se ve en el log del paso.
- Sin verificar contra GitHub: el orden exacto de la búsqueda entre la rama base y la rama por
  defecto, y los mensajes de `ok: false`, que aquí son propios.
- `download-artifact` con `github-token`/`run-id` lee de la API REST pública de GitHub, que no
  conoce las ejecuciones de `lcr`: falla con la respuesta de la API, no se finge.
- `actions/cache@v3` y anteriores (protocolo v1) y `upload-artifact@v3` siguen sin funcionar,
  igual que en GitHub, que los retiró.

## Revisión (2026-12-10): también `ACTIONS_CACHE_URL`

Al pasar la CI de Palo por lcr, `actions/setup-python@v5` (a26af69) avisó «The runner was not able
to contact the cache service» y no guardó la caché de pip. La `@actions/cache` 4.0 que lleva
dentro decide si hay caché mirando solo `ACTIONS_CACHE_URL`, aunque luego, con
`ACTIONS_CACHE_SERVICE_V2`, hable v2 con `ACTIONS_RESULTS_URL`. El runner oficial pone las dos.
Ahora lcr también pone `ACTIONS_CACHE_URL`, con la misma URL del servicio de resultados: los
clientes con v2 siguen yendo por v2, y uno que solo sepa v1 recibe 404 y avisa, igual que antes.
Probado: segunda pasada del job `ear` de Palo con «Cache hit» de pip.

# ADR 0008 — `actions/checkout` sobre el checkout local en `lcr run`

- Estado: aceptada
- Fecha: 2026-12-04

## Contexto

Casi todos los jobs empiezan con `actions/checkout`. La acción exige un token (`token` es
obligatorio y por defecto vale `${{ github.token }}`) y GitHub rechaza un token inventado incluso
en repos públicos. En GitHub cada job recibe uno; `lcr` no lo tendrá hasta la Fase 5, cuando la
GitHub App dé tokens de instalación.

Mientras, `lcr run` corre los jobs sobre una copia del checkout local (el commit actual más los
cambios sin commitear) montada en `/github/workspace`. Lo que bajaría `actions/checkout` del propio
repo ya está ahí. La prueba de compatibilidad de la Fase 3 lo dejó claro: sin token, todos los jobs
reales fallan en el primer paso y no se ve nada más.

Opciones que se le plantearon a Juan:

- **A.** Como `act`: si el checkout pide el mismo repo y commit que ya tiene el workspace, `lcr` se
  salta el paso y lo dice en el log.
- **B.** Pasar el token de `gh` del usuario como `github.token`. Funciona, pero las acciones de
  terceros reciben un token con muchos más permisos que el de un job de GitHub.
- **C.** Esperar a la Fase 5.

## Decisión

Juan eligió **A ahora y C con la App** (2026-12-04).

1. `lcr run` marca el job con `JobEnvironment::set_local_checkout(true)`. Un paso
   `uses: actions/checkout@<cualquier versión>` (sin subcarpeta, sin distinguir mayúsculas) **no se
   corre** si sus entradas, ya evaluadas, piden lo que ya tiene el workspace:
   - `repository` vacío o igual al repo de la ejecución;
   - `ref` vacío, el SHA (o un prefijo de 7 o más caracteres), la ref completa o su nombre corto;
   - `path` vacío, `.` o `/github/workspace`;
   - el resto (`lfs`, `submodules`, `sparse-checkout`, `filter`…) vacío o `false`. Las entradas de
     credenciales y de forma de bajar (`token`, `ssh-*`, `persist-credentials`, `clean`,
     `fetch-depth`, `fetch-tags`, `show-progress`, `set-safe-directory`, `github-server-url`) dan
     igual: la copia es local y trae la historia entera.
2. **Un paso saltado se dice siempre**: el log lleva «skipped: the workspace already holds the local
   checkout of owner/repo at abc1234 (with any uncommitted changes)…». Cuenta como `success` y da
   las salidas de la acción, `ref` y `commit`. No hay `post` (no se ha guardado ninguna credencial
   que limpiar).
3. **Si no se puede saltar, se corre la acción de verdad** (que sin token falla) y una anotación
   dice qué entradas lo impiden. Nunca se da por bueno un checkout de otro repo, otra ref o con
   submódulos o LFS.
4. **Con token propio no se salta nada**: si el job tiene `github.token`
   (`JobEnvironment::set_github_token`, Fase 5), `actions/checkout` corre como en GitHub. El
   demonio no marca `local_checkout`: sus jobs vienen de GitHub, no de una carpeta local.

## Consecuencias

- Los workflows de Juan corren en local sin tocarlos y sin darles ningún token.
- Lo que se prueba es el código local, cambios sin commitear incluidos. Es lo que se quiere al
  probar en local, pero no es exactamente el commit que vería GitHub.
- Un workflow que dependa de que el checkout sea superficial (`fetch-depth: 1`) verá la historia
  entera. No hay ninguno así entre los de Juan.
- `actions/checkout` se sigue descargando en el «Set up job» aunque luego se salte: es una descarga
  por versión, cacheada, y así el job no cambia según la decisión que se tome al llegar al paso.

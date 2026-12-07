# ADR 0012 — Autenticación de la GitHub App y token de cada job

- Estado: aceptada
- Fecha: 2026-12-07

## Contexto

Para escribir check runs y sondear los repos (ADR 0001), `lcr` habla con GitHub como una GitHub
App. Una App no tiene contraseña: firma un JWT con su clave privada, lo cambia por un token de
instalación que dura una hora y con ese token llama a la API. Además cada job espera un
`GITHUB_TOKEN` (el `default` del `token` de `actions/checkout`, `gh` en un `run:`...) con los
permisos que declara su bloque `permissions:`, y que muere al acabar el job.

La App todavía no existe (la crea Juan, Fase 5), así que esto tiene que poder probarse entero sin
ella.

## Decisión

1. **Crate `lcr-github` con `reqwest` y `jsonwebtoken`, sin `octocrab`.** Solo hacen falta unos
   pocos endpoints y `reqwest` ya está en el workspace; `octocrab` traería un cliente entero (y
   su propio `hyper`) para usar tres llamadas. `jsonwebtoken` 12 obliga a elegir motor
   criptográfico: `rust_crypto`, Rust puro, para no compilar `aws-lc` (C y CMake) en el PC ni en
   la CI.
2. **JWT de la App**: RS256, `iat` antedatado 60 s y `exp` a 9 minutos, que es lo que GitHub
   recomienda (máximo 10) y deja margen si el reloj del PC va por delante.
3. **Tokens de instalación cacheados por instalación** y renovados cuando les quedan menos de
   5 minutos, para que una llamada larga no se quede a medias. La caché va tras un `Mutex` de
   `tokio` que se mantiene durante la petición: si muchas tareas lo piden a la vez al caducar,
   solo una va a GitHub.
4. **Token de job = token de instalación limitado**: solo el repositorio del job y solo los
   permisos de su bloque `permissions:` (el del job manda sobre el del workflow; sin ninguno, el
   valor restringido que GitHub da por defecto a los repos nuevos: `contents` y `packages` de
   lectura). Se **recortan** a lo que tiene la instalación, porque si se pide un permiso que la
   App no tiene GitHub rechaza el token entero; cada recorte, ámbito desconocido o valor inválido
   se devuelve para contarlo en el check. `id-token` (OIDC) y `models` no tienen equivalente en
   un token de App: se informan como no soportados. Siempre se pide `metadata: read`, para que un
   job con `permissions: {}` no mande un mapa vacío, que GitHub entiende como «todos».
5. **El token de job se anula al acabar** (`DELETE /installation/token`), como hace GitHub con el
   suyo: uno filtrado en un log no sirve para nada después.
6. **Los tokens nunca se ven en `Debug`**: `AccessToken` y `AppCredentials` lo tapan, para que un
   `{:?}` en un error o un log no los escriba.
7. **Pruebas contra un GitHub falso en `127.0.0.1`** (`axum`), que verifica la firma del JWT con
   la clave pública igual que el de verdad. La clave de los tests es una RSA generada solo para
   eso (`test-only-app-key.pem`) y no vale para nada fuera de ellos.

## Consecuencias

- Juan tiene que dar a la App al menos lo que pidan los workflows (la guía del README propone
  checks write, contents read, metadata read y actions read); lo que falte no rompe el job, pero
  queda dicho en el check.
- Los jobs que usan OIDC (`id-token: write`, despliegues a la nube sin secretos) no tendrán su
  token: falla el paso que lo pida, con el motivo en el check.
- El demonio (Fase 6) tendrá que guardar el id de la App y la ruta de la clave en su
  configuración, nunca en la base de datos, y no dar token de job a pull requests de forks.

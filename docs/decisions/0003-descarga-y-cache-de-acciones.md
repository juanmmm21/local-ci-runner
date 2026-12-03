# ADR 0003 — Descarga y caché de las acciones

- Estado: aceptada
- Fecha: 2026-12-03

## Contexto

Los pasos `uses: owner/repo[/ruta]@ref` necesitan el código de la acción en el PC. GitHub resuelve
la versión (`v4`, `main`, un SHA) a un commit y baja el repo entero en el «Set up job». `lcr` corre
sin token mientras no exista la GitHub App (Fase 5), y la API REST anónima solo da 60 peticiones
por hora. El plan inicial era resolver con `GET /repos/{o}/{r}/commits/{ref}` y peticiones
condicionales, dando por hecho que una respuesta 304 no gasta cuota. Medido el 2026-12-03: **sin
autenticar, cada 304 gasta una petición** (40 → 39 → 38). Con las tres acciones de un job típico
saldrían unos veinte jobs por hora, y el demonio de la Fase 6 se quedaría sin cuota.

## Decisión

1. **Las versiones se resuelven con el protocolo HTTP de git**: `GET
   https://github.com/{o}/{r}.git/info/refs?service=git-upload-pack`, lo mismo que hace
   `git ls-remote`, sin lanzar el binario de git. No cuenta contra la cuota de la API y pesa entre
   17 y 75 KiB en las acciones más usadas. La ref se elige como `git rev-parse`: `refs/<n>`,
   luego `refs/tags/<n>`, luego `refs/heads/<n>`; de una etiqueta anotada vale su commit (`^{}`).
2. **El tarball se baja de `codeload.github.com/{o}/{r}/tar.gz/{sha}`**, adonde redirige la API de
   tarballs, sin pasar por la API.
3. **Solo un SHA corto** (`@11bd719`), que ningún anuncio de refs incluye, va a la API REST.
4. **Caché por commit** en `~/.cache/lcr/actions/repos/<owner>/<repo>/<sha>/` (owner y repo en
   minúsculas, porque GitHub no las distingue). Un commit no cambia: lo bajado no se vuelve a
   pedir. Se desempaqueta en una carpeta temporal y se renombra, así que dos `lcr` a la vez nunca
   ven una acción a medias.
5. **Sin red**, se usa el último commit que dio esa versión (`refs/…/<ref>.json`) con un aviso en
   el job, en vez de fallar.
6. **Remotas al preparar el job; locales al llegar a su paso.** Una remota que no existe hace
   fallar el job antes de arrancar el contenedor, como en GitHub. Las locales (`./ruta`) se leen
   del workspace cuando toca su paso, porque un paso anterior puede crearlas.
7. **Nada sale de su carpeta**: subrutas con `..` o absolutas se rechazan, el tarball se
   desempaqueta con las protecciones de `tar` contra rutas que escapan, y el `action.yml` se lee
   solo si, resueltos los enlaces simbólicos, sigue dentro de la acción.

## Consecuencias

- Resolver una versión cuesta una petición a `github.com` por acción y job, sin límite práctico.
- El anuncio de refs incluye las de pull requests de repos grandes; con un tope de 16 MiB sobra.
- Cuando exista el token de la App (Fase 5) podrá usarse también para la API, pero no hace falta
  para las acciones públicas.

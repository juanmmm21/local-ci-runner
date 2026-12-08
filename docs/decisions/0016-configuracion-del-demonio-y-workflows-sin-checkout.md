# ADR 0016 — Configuración del demonio y workflows leídos sin checkout

- Estado: aceptada
- Fecha: 2026-12-08

## Contexto

`lcr daemon` (Fase 6) junta las piezas de la Fase 5: sondeo con `ETag` (ADR 0013), filtros de
`on:`, checks (ADR 0014) y re-runs (ADR 0015). Antes de ejecutar nada hacía falta decidir tres
cosas: cómo se le dice qué vigilar, de dónde saca los workflows que dispara un evento (no hay
checkout local, ADR 0008) y qué hace con las fotos del sondeo para no perder ni repetir eventos
entre reinicios. Se parte en porciones: esta es la primera, en seco.

## Decisión

1. **Configuración en TOML** (`$XDG_CONFIG_HOME/lcr/daemon.toml`, al lado de la clave), claves
   en `kebab-case` como Cargo: `app-id`, `app-key`, `api-url`, `poll-interval` (60 s de serie,
   15 como mínimo para no comerse la cuota con muchos repos), `max-jobs`, `dep-cache-max` (tamaño
   u `off`), `actions-cache-max`, `state-db`, `[images]` (lo mismo que `--image`) y una tabla
   `[[repo]]` por repo con `name = "dueño/nombre"` y `workflows` opcional (ficheros de
   `.github/workflows`). Claves desconocidas son error (`deny_unknown_fields`): una errata como
   `poll_interval` no se ignora en silencio. Cada error lleva el campo (`repo[1].workflows[0]`).
   `~/` y las rutas relativas (desde la carpeta del fichero) se resuelven al leerla. La lista de
   repos es explícita; no se vigila todo lo instalado de serie porque la App está en 89 repos y
   la mayoría no tiene CI que interese correr aquí.
2. **Los workflows se leen de GitHub en el commit del evento** (`GithubApp::workflow_files`, API
   de contenidos: la carpeta en JSON y cada `.yml`/`.yaml` en crudo con
   `application/vnd.github.raw+json`; sin carpeta, ninguno; subcarpetas no cuentan, como en
   GitHub). En un push, el commit empujado. En un pull request, **el commit de fusión de prueba**,
   como GitHub: `GithubApp::merge_commit` → `MergeCommit::{Ready, Conflicts, NotReady}`. Con
   conflictos GitHub no corre los workflows de `pull_request` y lcr tampoco; con `mergeable`
   aún a `null` no se usa `merge_commit_sha`, que puede ser el de antes del último push.
3. **`[skip ci]` se respeta** (`lcr_workflow::skip_instruction`): `[skip ci]`, `[ci skip]`,
   `[no ci]`, `[skip actions]`, `[actions skip]` en cualquier parte del mensaje, sin distinguir
   mayúsculas, o el trailer `skip-checks: true` en el último párrafo. Se mira el commit empujado o
   la punta del pull request. Sin esto lcr correría lo que GitHub no corre (los commits de docs de
   Juan llevan `[skip ci]`).
4. **Las fotos del sondeo van a SQLite** (migración 3 de `lcr-queue`, `poll_snapshots`, texto
   opaco que serializa `lcr-github`; nombre del repo en minúsculas). Al arrancar, cada
   `RepoPoller` sale de su foto guardada, así que lo empujado con el demonio parado se ve. Una
   foto ilegible se descarta con aviso y el repo empieza con foto nueva.
5. **En seco (`--dry-run`) solo se guarda la foto cuando el sondeo no trae eventos.** Así lo que
   se ve en seco no se da por atendido y el demonio de verdad lo lanzará. En bucle, el sondeo en
   memoria sí avanza, para no repetir el mismo evento cada minuto. De momento `--dry-run` es
   obligatorio: ejecutar llega en la porción siguiente.

## Consecuencias

- Leer los workflows cuesta 1 + N peticiones por evento (carpeta y ficheros), más una para el
  mensaje del commit y otra para el commit de fusión en los pull requests. Solo se pagan cuando
  hay eventos; un repo sin cambios sigue costando 304 gratuitos.
- Un pull request recién abierto puede llegar con el commit de fusión aún sin calcular. En seco
  se dice; el demonio de verdad tendrá que reintentarlo en la vuelta siguiente en vez de darlo
  por atendido.
- El ejemplo de `examples/daemon.toml` lo lee un test: si la configuración cambia, el ejemplo no
  se queda viejo.

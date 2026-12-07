# ADR 0013 — Sondeo de los repos con ETag y filtros de `on:`

- Estado: aceptada
- Fecha: 2026-12-08

## Contexto

El PC está tras NAT, así que `lcr` no recibe webhooks (ADR 0001): tiene que preguntar a GitHub
qué ha cambiado en cada repo y decidir, con el `on:` de cada workflow, qué ejecutar. Preguntar
cada pocos segundos por varios repos gasta cuota de la API si cada respuesta cuenta, y los
filtros de `on:` (ramas, tags, rutas con `*`, `**`, `?`, `+`, `[]` y `!`) tienen reglas propias
que hay que copiar tal cual para que un workflow sin tocar corra cuando correría en GitHub.

## Decisión

1. **Foto del repo, no la API de eventos.** Cada sondeo lee el repo (rama por defecto),
   `git/matching-refs/heads`, `git/matching-refs/tags` y los pull requests abiertos, y los
   compara con la foto anterior: rama o tag nuevo o movido → `push`; pull request nuevo →
   `opened`, con otra cabeza → `synchronize`, que vuelve tras cerrarse → `reopened`. La API de
   eventos (`/repos/{o}/{r}/events`) se descartó: GitHub avisa de que puede tardar de 30 s a
   6 h y no está pensada para tiempo real.
2. **Peticiones condicionales.** Cada página guarda su `ETag` y se repite con `If-None-Match`;
   un 304 no cuenta en la cuota, así que un repo sin cambios cuesta cero. Las páginas siguientes
   (cabecera `Link`) llevan su propio `ETag`.
3. **El primer sondeo solo toma la foto**: si diera eventos, al arrancar se lanzarían los
   workflows de todas las ramas. La foto es serializable para que el demonio la guarde y, al
   volver, vea lo que se empujó con él parado.
4. **Un sondeo fallido no guarda nada** (ni foto ni `ETag`): el siguiente vuelve a ver los
   mismos cambios en vez de perderlos tras un 304.
5. **Ficheros cambiados como GitHub**: push a rama existente, `compare/antes...después`; rama
   nueva, frente a la rama por defecto; pull request, `pulls/{n}/files`; solo los 300 primeros,
   que es lo que mira GitHub. Los tags no los necesitan (GitHub no filtra sus rutas). Si la
   comparación no existe (un SHA que un force push dejó huérfano), los ficheros quedan como
   desconocidos y **los filtros de rutas no frenan**: mejor correr de más que dejar un commit
   sin CI.
6. **Los filtros son lógica pura en `lcr-workflow`** (`filter.rs` y `trigger.rs`), con un
   comparador propio con vuelta atrás y memoria de fallos en vez de traducir a `regex`: las
   reglas (`**/` como cero o más carpetas, `?` y `+` sobre el carácter anterior, el último
   patrón que coincide manda) se ven enteras en un sitio y no hay dependencia nueva. Un patrón
   roto o una lista solo de `!` es error al leer el workflow, con la ruta del campo
   (`on.push.paths[1]`).
7. **Las ramas y tags borrados no disparan nada**, igual que en Actions.

## Consecuencias

- Un repo sin cambios cuesta 4 peticiones por sondeo y ninguna cuenta para la cuota; un cambio
  cuesta además una o pocas peticiones de ficheros.
- Varios pushes seguidos a la misma rama entre dos sondeos se ven como uno (del primer SHA al
  último), y un pull request abierto y cerrado entre dos sondeos no se ve. Para CI es lo que se
  quiere: se prueba la última versión.
- El `after` de un tag anotado es el SHA del objeto tag, no el del commit.
- El demonio (Fase 6) decide cada cuánto sondear y guarda la foto; a los pull requests de forks
  (`PullRequest::is_from_fork`) no les da secretos, token con permisos ni caché de dependencias.

# ADR 0011 — Caché de dependencias en volúmenes y limpieza por tamaño

- Estado: aceptada
- Fecha: 2026-12-07

## Contexto

Un runner de GitHub empieza siempre vacío, y lo único que sobrevive entre ejecuciones es lo que
los workflows guardan a propósito con `actions/cache`, `Swatinem/rust-cache` o el `cache:` de los
`setup-*`. `lcr` ya sirve eso (ADR 0007), pero hay dos huecos:

- Muchos jobs no guardan nada (`infraping/test` baja los módulos de Go y recompila la caché de
  `go build` en cada push) y otros solo una parte. En el PC de Juan bajar lo mismo una y otra vez
  es tiempo perdido, y no hay razón para que un runner propio olvide lo que bajó ayer.
- Ni las entradas de `actions/cache` (`~/.cache/lcr/results/cache/`) ni nada de lo nuevo tenía
  tope: el disco del PC se iría llenando para siempre.

Lo que se guarde por fuera de los workflows no puede cambiar lo que construyen: si un job pasa en
`lcr`, tiene que pasar en GitHub.

## Decisión

1. **Volúmenes con nombre de Docker, uno por repositorio y por gestor de paquetes**, montados en
   el `HOME` de la imagen del job: `~/.cargo/registry`, `~/.cargo/git`, `~/.npm`, `~/.cache/pip`,
   `~/go/pkg/mod` y `~/.cache/go-build`. Son las cachés de las herramientas que usan los
   workflows de Juan (Rust, Node, Python y Go, ver PROGRESS).
2. **Solo cachés, nunca instalaciones.** Todas guardan contenido que el gestor valida por hash o
   versión y aguantan varios procesos a la vez (cargo con su cerrojo, `cacache` en npm, la caché
   de módulos de Go, pensada para eso). Así compartirlas no cambia qué se instala, solo de dónde
   sale, y dos jobs del mismo repo pueden usarlas a la vez. Quedan fuera a propósito:
   `~/.cargo/bin` (un `cargo install` haría pasar en `lcr` un job que en GitHub falla),
   `~/.rustup` y `/opt/hostedtoolcache` (toolchains: los instaladores borran y vuelven a extraer
   la carpeta de la versión, y dos jobs de una matriz instalando la misma se pisarían), y
   `target/` o `node_modules/`, que dependen del código y ya resuelven `rust-cache` y compañía.
3. **Por repositorio**, con nombre `lcr-deps.<owner>.<repo>.<hash>.<tipo>` (legible en
   `docker volume ls`; el hash FNV-1a del repo en minúsculas lo hace único) y etiquetas
   `lcr.managed`, `lcr.dep-cache` y `lcr.repo`. Un repo no ve las cachés de otro. Cuando el
   demonio corra pull requests de forks (Fase 6), esos jobs **no** montan los volúmenes: un fork
   podría envenenar la caché que luego usa `main`.
4. **El `HOME` sale de la imagen**: su `HOME` si lo declara, `/root` si corre como root (las de
   `act` y `alpine`). Con otro usuario sin `HOME` declarado no se adivina: el job corre sin caché
   y lo dice. Los destinos se comprueban como el resto de montajes: rutas absolutas que no pisan
   el workspace, `/github/actions` ni las carpetas compartidas con las acciones de Docker.
5. **Una caché es una ayuda.** Si Docker no puede crear los volúmenes, el job corre sin ellos con
   un aviso en el log, igual que `actions/cache` cuando el servicio no responde. El «Set up job»
   dice qué cachés lleva el job.
6. **Limpieza por tamaño y por último uso (LRU)**, al acabar cada `lcr run` (y en el demonio,
   periódicamente), con un tope global de cada cosa:
   - Volúmenes: `--dep-cache-max` (20 GiB por defecto). Docker no guarda cuándo se montó un
     volumen, así que `lcr` apunta el uso en la fecha de un fichero vacío por volumen en
     `~/.cache/lcr/dep-volumes/`; sin marca, el volumen cuenta como el más viejo. El tamaño lo
     da `GET /system/df`. Un volumen montado no se borra (Docker lo rechaza y se informa). Se
     borran los más viejos (a igual fecha, los más grandes) hasta caber.
   - Entradas de `actions/cache`: `--actions-cache-max` (20 GiB por defecto), por la fecha del
     archivo, que ya se tocaba al acertar (ADR 0007). Cada entrada sale primero con un `rename` a
     la carpeta de subidas del proceso, así nadie la encuentra a medio borrar, y luego se borra.
   - El tope es global y no de 10 GB por repo como en GitHub: lo que se protege es el disco del
     PC, no un reparto entre repos.
7. `--no-dep-cache` corre sin volúmenes (ni limpieza de volúmenes), para comprobar que un job
   pasa desde cero como en GitHub.

## Consecuencias

- Medido con la prueba de compatibilidad: `infraping/test` (Go) pasa de 40 s a 9 s con la caché
  llena. Los jobs de Rust apenas cambian: lo caro es compilar `target/`, que ya guarda
  `rust-cache` o `actions/cache`.
- Cada repo tiene sus seis volúmenes aunque no use todos; los vacíos no ocupan y son los primeros
  en irse.
- Un job podría pasar en `lcr` y fallar en GitHub si dependiera de algo que solo está en la caché
  y no puede volver a bajarse (un paquete retirado del registro). Para eso está `--no-dep-cache`.
- La limpieza mide todos los volúmenes y `df` también mide imágenes y contenedores (`bollard`
  0.22 no sabe filtrar por tipo): tarda algo más con muchas imágenes, una vez por ejecución.
- Los contenedores de las acciones de Docker heredan los volúmenes con `volumes_from`, pero su
  `HOME` es `/github/home`, así que no los usan.

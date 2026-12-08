# ADR 0002 — Imagen base de los jobs y mapa de etiquetas `runs-on`

- Estado: aceptada, revisada el 2026-12-08 (ver «Revisión»)
- Fecha: 2026-12-02

## Contexto

Cada job corre en un contenedor desechable (ADR 0001), así que `runs-on` tiene que traducirse a una
imagen de Docker. Lo que piden hoy los workflows de Juan (conteo del 2026-12-02): 69 jobs con
`ubuntu-latest`, 6 con `${{ matrix.os }}` (que se reparte entre `ubuntu-latest`, `macos-latest` y
`macos-14`), 2 con `windows-latest`, 1 con `macos-latest` y 1 con `macos-26`. El PC es `x86_64`.

La imagen tiene que imitar lo bastante al runner de GitHub para que los pasos y las acciones más
usadas (checkout, setup-python, setup-node, setup-go, rust-toolchain, rust-cache, cache,
upload-artifact) funcionen sin tocar los workflows: `bash`, `git`, `curl`, `sudo`, Node para las
acciones de JavaScript, herramientas de compilación y una caché de herramientas en
`/opt/hostedtoolcache` para las acciones `setup-*`.

Candidatas (tamaños comprimidos en Docker Hub, 2026-12-02):

- `catthehacker/ubuntu:full-24.04` (≈19 GB): réplica casi completa del runner de GitHub. Demasiado
  grande para un PC de casa y para descargarla de nuevo cada vez que cambia.
- `catthehacker/ubuntu:act-24.04` (≈570 MB): la imagen de `act`, mantenida y reconstruida a diario,
  con lo necesario para las acciones habituales; lo que falte lo instalan las acciones `setup-*`,
  igual que en GitHub.
- `ubuntu:24.04` (≈30 MB) más una imagen propia: mínima, pero obliga a mantener un Dockerfile que
  persiga lo que hay en el runner de GitHub, y es trabajo que no aporta nada al runner.

## Decisión

1. **`ubuntu-latest` y `ubuntu-24.04` → `catthehacker/ubuntu:act-24.04`; `ubuntu-22.04` →
   `catthehacker/ubuntu:act-22.04`.** Es el equilibrio entre compatibilidad y tamaño, y su
   comportamiento ya está probado por la comunidad de `act`.
2. **El mapa es configurable**: cualquier etiqueta se puede apuntar a otra imagen (una propia, una
   `full-*` o una fijada por digest) sin recompilar. De momento con `--image ETIQUETA=IMAGEN` en la
   terminal; en la Fase 6, en el TOML del demonio.
3. **Las etiquetas se comparan sin distinguir mayúsculas**, como hace GitHub.
4. **Un job con varias etiquetas** solo se acepta si todas tienen imagen y es la misma; GitHub
   exige un runner que las tenga todas, y los alojados solo tienen una.
5. **Lo que no tiene imagen se marca como no soportado con su motivo**, nunca se ejecuta en otra
   cosa: macOS (necesita hardware de Apple), Windows (no hay contenedores de Windows en un Linux),
   ARM (el PC es `x86_64`; emularlo con QEMU sería lento y daría resultados que no son los de
   GitHub), `self-hosted` (nombra máquinas que `lcr` no conoce) y cualquier etiqueta desconocida.
   Que un `runs-on` no tenga etiquetas también es no soportado.

## Consecuencias

- La imagen `act-*` se descarga una vez (≈570 MB) y se reutiliza; las imágenes se reconstruyen a
  diario, así que dos ejecuciones pueden ver versiones distintas de las herramientas. Quien
  necesite reproducibilidad estricta fija un digest con `--image`.
- La imagen de `act` corre como `root` y no es idéntica al runner de GitHub: las diferencias que
  aparezcan con los workflows reales se apuntan en la prueba de compatibilidad de la Fase 3.
- Las combinaciones de matriz de macOS de un mismo job se informan como no soportadas mientras las
  de Ubuntu corren con normalidad.

## Revisión del 2026-12-08: imagen propia sobre `act-24.04`

La prueba de compatibilidad de la Fase 3 (2026-12-04) dio la medida de lo que le falta a
`act-24.04`: no trae `cargo` ni las librerías compartidas de Chromium que sí tiene el runner de
GitHub, y por eso fallaban `bplus/lint` y `rvscope/web` sin que fuera culpa de los proyectos. Se
plantearon tres salidas: A, seguir con `act-24.04` (esos jobs fallan con el motivo); B, una imagen
propia sobre `act-24.04` con Rust y las librerías de Chromium; C, la réplica completa
`catthehacker/ubuntu:full-24.04`.

Juan prefería la C, pero pesa 19,1 GB comprimida y unos 60 GB en disco (pide ~80 GB libres) y en
el PC quedan 17 GB; con eso, **eligió la B** («si no cabe, vamos con la B»).

1. **`ubuntu-latest` y `ubuntu-24.04` → `lcr-local/ubuntu:24.04-<hash>`**, construida por `lcr`
   la primera vez que hace falta con la receta `crates/lcr-exec/images/ubuntu-24.04.Dockerfile`,
   que va dentro del binario: `act-24.04` + `rustup` (estable, `rustfmt`, `clippy`, en
   `/root/.cargo` y `/root/.rustup` como en el `HOME` del runner) + las librerías de
   `playwright install-deps chromium` de Ubuntu 24.04, `xvfb` y fuentes. Ocupa unos 3,5 GB con su
   base (2,3 GB de esta).
2. **La etiqueta lleva el hash de la receta**: si cambia, se construye sola la nueva. No se
   publica en ningún registro (no hay que mantener un repo de imágenes ni gastar CI en ella); para
   refrescar la base basta con borrarla.
3. `ubuntu-22.04` sigue en `act-22.04`: ningún workflow de Juan la usa.
4. **Cada job tiene 4 CPU, como el runner de GitHub, fijadas a núcleos propios** (`cpuset`):
   con 2 CPU y viendo los 16 núcleos del PC, Playwright abría 8 procesos y el análisis de
   accesibilidad de rvscope agotaba sus 30 s; con 4 pasa en 87 s. Node cuenta núcleos con
   `os.cpus()`, que no mira el `cpuset`, así que lo que arregla eso es el límite, no el reparto;
   el reparto sí arregla `nproc` y `make -j`. Para que el PC siga siendo de uso diario, de serie
   corren a la vez los jobs que caben en la mitad de los núcleos (2 en este PC).

Si un día hay sitio, la C sigue a un `--image ubuntu-latest=catthehacker/ubuntu:full-24.04`, o se
cambia aquí el valor por defecto.

Resultado: la prueba de compatibilidad pasa 9/9, con `bplus/lint` y `rvscope/web` ya en verde
sin tocar sus workflows.

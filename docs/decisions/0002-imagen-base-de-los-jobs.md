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

## Revisión del 2026-12-08: la imagen completa

La prueba de compatibilidad de la Fase 3 (2026-12-04) dio la medida de lo que le falta a
`act-24.04`: no trae `cargo` ni las librerías compartidas de Chromium que sí tiene el runner de
GitHub, y por eso fallan `bplus/lint`, `bplus/build` y `rvscope/web` sin que sea culpa de los
proyectos. Se plantearon tres salidas: seguir con `act-24.04` (esos jobs fallan con el motivo),
una imagen propia sobre `act-24.04` con Rust y las librerías de Chromium (1–2 GB más, a mantener)
o la réplica completa.

**Juan eligió la réplica completa: `ubuntu-latest` y `ubuntu-24.04` →
`catthehacker/ubuntu:full-24.04`** (19,1 GB comprimida en Docker Hub el 2026-12-08, unos 60 GB
descomprimida; Docker guarda las dos, así que pide unos 80 GB libres). Es lo que más se parece al
runner de GitHub y quita la necesidad de mantener una imagen propia.

Hasta que haya sitio en el PC (el 2026-12-08 quedan 17 GB libres en `/`), **el valor por defecto
sigue siendo `act-24.04`**: cambiarlo ahora haría que la primera ejecución intentara bajar 19 GB y
llenara el disco. El cambio de imagen por defecto se hace en `lcr-exec/src/image.rs` cuando Juan
libere espacio; mientras, `--image ubuntu-latest=catthehacker/ubuntu:full-24.04` ya sirve para
probarla a mano. `ubuntu-22.04` pasará a `full-22.04` en el mismo cambio. Lo demás de este ADR
(mapa configurable, etiquetas sin mayúsculas, lo no soportado con su motivo) no cambia.

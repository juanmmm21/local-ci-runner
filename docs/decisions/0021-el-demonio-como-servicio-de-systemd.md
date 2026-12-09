# ADR 0021 — El demonio como servicio de systemd de usuario

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

`lcr daemon` ya ejecuta, repite los re-runs y respeta `concurrency` (ADR 0017 a 0020), pero solo
corre mientras hay una terminal abierta y solo sabe pararse con Ctrl+C. Para dejarlo vigilando
los repos en el PC hace falta un servicio, y systemd para los servicios con SIGTERM. Antes de este
cambio, SIGTERM mataba el proceso en seco: los checks se quedaban «en curso» en GitHub, los
grupos de `concurrency` apuntados y los contenedores vivos hasta el siguiente arranque.

## Decisión

1. **SIGTERM hace lo mismo que Ctrl+C**, en `lcr daemon` y en `lcr run` (`stop.rs`): la primera
   señal cancela lo que corre (los pasos con `always()` siguen), cierra los checks como cancelados
   y cierra las ejecuciones que esperaban grupo; la segunda sale en el acto con 128 + número de
   la señal (130 o 143). La escucha se abre al principio de la ejecución, para que un SIGTERM
   durante el arranque también se atienda en vez de matar el proceso.
2. **Unidad de usuario, no del sistema**: corre como Juan, que ya está en el grupo `docker`, con
   su `~/.config/lcr` y sus cachés. No necesita root.
3. **`lcr daemon install` escribe la unidad y nada más.** Activarla
   (`systemctl --user enable --now`) es decisión de quien la instala, porque desde ese momento
   publica checks en sus repos. Comprueba antes que la configuración carga, no pisa una unidad
   distinta sin `--force`, y avisa si el binario es de `target/` (cambia con cada compilación y
   desaparece con `cargo clean`); lo bueno es el de `cargo install`.
4. **Opciones de la unidad**: `Type=exec`; `KillMode=mixed` (SIGTERM solo a lcr, que es quien
   sabe cerrar; lo que quede tras el plazo se mata); `TimeoutStopSec=120` para los pasos de
   limpieza; `Restart=on-failure` con `RestartSec=30`. Sin `After=docker.service` ni
   `network-online.target`: son unidades del sistema y el gestor de usuario no las ve; si Docker
   aún no responde, el demonio falla y systemd lo reintenta.
5. **Las rutas van entre comillas en `ExecStart`**, con `%` y `$` doblados (systemd los sustituye
   incluso dentro de comillas) y sin saltos de línea; han de ser absolutas.

## Consecuencias

- Probado en el PC con systemd 259: unidad validada con `systemd-analyze --user verify`, el
  demonio arrancado como servicio vio el push de `f4fb113`, y `systemctl --user stop` a mitad del
  job lo paró en unos 2 s con estado 0, el check `rust` de `lcr-juanmmm21` quedó cancelado en
  GitHub y no quedó ningún contenedor. Al arrancarlo otra vez relanzó ese push (la foto no se
  había guardado) y el check pasó a verde, igual que el de Actions.
- Un corte en seco (SIGKILL tras el plazo, apagón) sigue dejando el check «en curso»; cerrar
  esos checks al arrancar queda pendiente.
- Juan ya tiene `linger` activado, así que el servicio corre sin sesión abierta.

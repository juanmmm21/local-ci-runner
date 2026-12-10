# ADR 0024 — Endurecimiento (1): red propia de los jobs y menos capacidades

- Estado: aceptada
- Fecha: 2026-12-10

## Contexto

El demonio corre los workflows de 34 repos públicos, también los pull requests de forks: código
de desconocidos ejecutándose en el PC de Juan. Hasta ahora el aislamiento era el del contenedor
(sin `--privileged`, sin socket de Docker, `no-new-privileges`, límites de CPU, memoria y
procesos, ADR 0002) y los forks iban sin secretos, sin token con permisos y sin caché de
dependencias (ADR 0012 y 0017). Se midió qué ve de verdad un job el 2026-12-10, con un contenedor
como los de lcr en la red `bridge` por defecto:

- **Usuario**: root, y root del PC. El demonio de Docker no usa user namespaces
  (`docker info`: apparmor, seccomp, cgroupns; sin `userns`), así que `uid_map` es `0 0
  4294967295`. Las capacidades son las de Docker por defecto, incluida `NET_RAW`.
- **Red**: llega a internet, a **la red de casa** (el router en `192.168.1.1`, puertos 80 y 443
  abiertos), a **los servicios del PC** por la pasarela y por sus IP (escritorio remoto en el
  3389, el servicio de resultados) y a **los que escuchan en la IP de Tailscale** del PC (el
  8090). Y comparte la red `bridge` con cualquier otro contenedor del PC.

Lo que el sondeo no cambia: un job necesita internet (apt, npm, cargo, pip, acciones) y el
servicio de resultados (ADR 0007), y los workflows no se tocan.

## Decisión

1. **Red propia para los jobs**: `lcr-jobs`, una red `bridge` que crea lcr si falta, con la
   interfaz del PC con nombre fijo (`lcr0`), sin IPv6 y **sin tráfico entre contenedores**
   (`enable_icc=false`). Dos jobs a la vez no se ven; los demás contenedores del PC tampoco. Las
   acciones de Docker siguen en la pila de red de su job (`container:<id>`), como en GitHub. Docker
   elige la subred, para no pisar la de casa. Si ya existe una red con ese nombre y otras opciones
   (alguien la creó a mano), el job no corre: mejor un error claro que correr menos aislado.
   `Engine::job_network` la asegura al arrancar cada job y devuelve su pasarela, donde escucha
   ahora el servicio de resultados (antes, la de `docker0`).
2. **Menos capacidades**: se quitan `NET_RAW` (fabricar paquetes: suplantar ARP o DNS en la red
   del PC) y `MKNOD` (ficheros de dispositivo) al contenedor del job y a los de sus acciones de
   Docker. `ping` sigue funcionando (Docker abre `net.ipv4.ping_group_range`) y `apt-get`
   también; se comprobó con la imagen de los jobs.
3. **Lo que queda abierto, y por qué no lo cierra lcr**:
   - Cerrar la red de casa, Tailscale y los puertos del PC a los jobs necesita reglas de
     cortafuegos del sistema, y lcr corre sin root (servicio de usuario). La interfaz `lcr0` de
     nombre fijo es justo para eso: una tabla de nftables que corte lo que entra por `lcr0` hacia
     redes privadas y hacia el PC, salvo el puerto del servicio de resultados. Es la siguiente
     porción (el puerto de resultados tiene que dejar de ser aleatorio para poder abrirlo) y la
     aplica Juan con `sudo`.
   - **User namespaces o Docker rootless** cambian el demonio de Docker entero (no solo lcr):
     `userns-remap` guarda imágenes y volúmenes aparte, así que habría que volver a bajar la
     imagen de los jobs (unos 6 GB con las de las acciones) con el disco del PC al 96 %. Lo decide
     Juan; mientras, root del contenedor es root del PC, contenido por seccomp, AppArmor,
     `no-new-privileges` y sin socket.
   - **Secretos solo a eventos de confianza**: lcr no maneja secretos de repo; el único es el
     `GITHUB_TOKEN` del job, que ya va de solo lectura a los pull requests de forks, y el token
     del servicio de resultados es por job. No hay `pull_request_target` en el sondeo. No hace
     falta más hasta que lcr tenga secretos.

## Alternativas descartadas

- **Una red por job**: aísla lo mismo entre jobs, pero cada una tiene interfaz y pasarela
  propias: el servicio de resultados tendría que escuchar en cada una y el cortafuegos no
  tendría un nombre fijo al que agarrarse.
- **Red `internal` con un proxy de salida que filtre destinos**: corta la red de casa sin root,
  pero solo para lo que respete `HTTP_PROXY`; git por SSH, sockets directos o la resolución DNS
  de herramientas propias fallarían, y eso es tocar cómo se comportan los workflows.
- **Pasos como usuario sin privilegios**: las imágenes de `act` corren como root y los
  workflows usan `sudo apt-get` o `apt-get` a secas; con un usuario normal y `sudo`, es root otra
  vez.
- **Quitar más capacidades** (`SETUID`, `CHOWN`, `DAC_OVERRIDE`…): rompen `apt-get` y
  `npm install` como root, justo lo que más hacen los workflows.

## Consecuencias

- Los jobs ya no comparten red con otros contenedores ni entre sí; prueba con Docker
  `jobs_run_in_their_own_network_without_seeing_each_other` (dos jobs: el segundo escucha, el
  primero no le llega, sí llega a internet, `mknod` falla y `ping` funciona).
- La red `lcr-jobs` queda creada en el PC (no se borra al acabar: es de todos los jobs).
- Hasta el cortafuegos, un job sigue llegando a la red de casa y a los puertos del PC.

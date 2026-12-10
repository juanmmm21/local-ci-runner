# ADR 0025 — Endurecimiento (2): cortafuegos de la red de los jobs

- Estado: aceptada
- Fecha: 2026-12-10

## Contexto

Con la red propia (ADR 0024), los jobs ya no se ven entre ellos ni ven otros contenedores, pero
un job (también el de un pull request de un fork) sigue llegando a la red de casa (el router), a
los puertos del PC por la pasarela o por sus IP (escritorio remoto en el 3389) y a lo que escucha
en la IP de Tailscale del PC (el 8090). Cerrarlo necesita reglas del sistema, y lcr corre como
servicio de usuario, sin root. El servicio de resultados (ADR 0007), al que los jobs sí tienen
que llegar, escuchaba en un puerto aleatorio, así que ninguna regla podía abrir solo ese.

## Decisión

1. **Puertos fijos para el servicio de resultados**: `RESULTS_PORTS` = 47100–47109 en
   `lcr-results`; `ResultsServer::start` coge el primero libre (solo se salta los ocupados; otro
   error, como una IP que no es del PC, sale tal cual). Diez para que `lcr run` conviva con el
   demonio y con otra ejecución a mano. No es configurable: el cortafuegos y `lcr run` lo leerían
   de sitios distintos y podrían no coincidir, y nadie lo ha necesitado.
2. **`lcr daemon firewall`** imprime una tabla de nftables propia, `inet lcr`, para lo que entra
   por `lcr0`:
   - `forward` (lo que el PC encamina): `reject` a redes privadas (10/8, 172.16/12, 192.168/16),
     CGNAT (100.64/10, donde están las IP de Tailscale), link-local, loopback, rangos reservados y
     multicast; IPv6 fuera. Antes, lo establecido y el DNS (puerto 53), que Docker puede mandar a
     los servidores del PC (el router) desde la red del contenedor.
   - `input` (lo que va al PC por cualquiera de sus IP): solo los puertos de resultados.
   - Prioridad `filter - 1` y política `accept`: va antes que las reglas de Docker y no les quita
     nada; solo rechaza tráfico de los jobs. `reject` y no `drop`, para que el paso falle al
     momento y no por tiempo. Empieza con `add table` + `delete table`: cargarla dos veces no
     duplica nada, y `nft -f` lo aplica entero o nada.
3. **`--unit`** imprime una unidad del sistema (`lcr-firewall.service`, `Type=oneshot`) con las
   reglas dentro (`StandardInputText`, sin otro fichero en `/etc`), `Before=docker.service` para
   que ningún job arranque sin ellas tras reiniciar, y `ExecStop` que borra la tabla. lcr no la
   instala: la carga Juan con `sudo`, igual que `lcr daemon install` solo escribe su unidad.

## Alternativas descartadas

- **`/etc/nftables.conf` y `nftables.service`**: en Ubuntu ese fichero empieza con
  `flush ruleset`; recargarlo con Docker en marcha borraría sus reglas.
- **Reglas de iptables en `DOCKER-USER`**: dependen de cómo Docker monta sus cadenas y no cubren
  `input` (lo que va al propio PC, como el escritorio remoto).
- **Que lcr aplique las reglas** (con capacidades o un contenedor con `NET_ADMIN` en la red del
  PC): sería saltarse que el servicio corre sin root.
- **Bloquear también el DNS al router**: los jobs no resolverían nombres si Docker reenvía desde
  la red del contenedor; el puerto 53 del router ya lo usa cualquier equipo de casa.

## Consecuencias

- Probado sin tocar la red del PC: `crates/lcr-cli/tests/firewall.rs` (`#[ignore]`, Docker)
  carga lo que imprime `lcr daemon firewall` en un contenedor desechable con una maqueta del PC
  hecha con espacios de red (`tests/firewall/probe.sh`): sin reglas el job llega a todo; con
  ellas, a internet, al DNS y al servicio de resultados, y no al 3389 por la pasarela ni por la IP
  de casa, ni al 8090 de Tailscale, ni al router. La unidad pasa `systemd-analyze verify`.
- Hasta que Juan la cargue en el PC, los jobs siguen llegando a la red de casa (ADR 0024).
- Un `lcr run` antiguo o un proceso ajeno en 47100–47109 empuja al demonio a otro puerto del
  rango; si los diez están ocupados, los jobs corren sin caché y lo dicen.
- **User namespaces o Docker rootless (ADR 0024, punto 3): Juan decide el 2026-12-10 dejarlo
  como está por ahora.** Root del contenedor sigue siendo root del PC, contenido por seccomp,
  AppArmor, `no-new-privileges`, sin `NET_RAW`/`MKNOD`, sin socket de Docker, red propia y este
  cortafuegos. Se reconsidera cuando el PC tenga más disco: `userns-remap` obliga a volver a bajar
  las imágenes y a que lcr pueda borrar ficheros de uid remapeado en el workspace; rootless mueve
  la red de los contenedores a `pasta`/`slirp4netns` y este cortafuegos dejaría de aplicar tal cual.

# ADR 0023 — Aviso de las ejecuciones fallidas: una orden con un JSON

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

Juan quiere enterarse de cualquier fallo de lcr sin mirar `lcr status` (lo decidió el
2026-12-09: «sí, de cualquier fallo»). Su asistente, Palo, ya avisa por Telegram del CI rojo,
pero mirando las ejecuciones de GitHub Actions: los checks de una GitHub App no son ejecuciones
de Actions, así que los fallos de lcr no le llegan, y cuando se apague Actions (Fase 7) dejaría
de ver nada. Este repo es público y lcr no debe saber nada de Palo ni de Telegram.

## Decisión

1. **Un gancho genérico en el demonio**: `[notify] command = ["programa", "args"…]` en
   `daemon.toml`. Cuando una ejecución acaba en `failure` o `timed_out`, también si no se pudo
   ni planificar, el demonio lanza la orden y le pasa por la entrada estándar un JSON. Sin shell:
   la orden es una lista y el primer elemento es el programa. Una ruta con `/` o `~/` se resuelve
   al leer la configuración, porque el PATH de un servicio de systemd no es el de la terminal.
2. **Cancelaciones y saltos no avisan**: una cancelación la pide alguien (un push nuevo con
   `cancel-in-progress`, parar el servicio) y no es un CI roto. Tampoco hay aviso de «otra vez
   en verde»: no se pidió, y quien recibe los avisos puede deducirlo si lo quiere.
3. **El aviso sale del historial**, igual que `lcr status N`: los jobs que tiraron la ejecución
   (los fallos permitidos por `continue-on-error` no cuentan), su primer paso roto y como mucho
   cinco errores por job, de 300 caracteres como mucho (lo no soportado, las anotaciones de
   error, el error del runner). El log viene ya enmascarado, así que ningún secreto sale.
   Campos: `version` (1), `event` (`run_failed`), `run`, `repository`, `workflow`,
   `workflow_path`, `event_name`, `git_ref`, `branch` (`main`, `v1.0` o `#7`), `sha`,
   `conclusion`, `attempt`, `from_fork`, `checks_url`, `reason` (si no hubo plan), `jobs[]`
   (`name`, `conclusion`, `step`, `errors[]`) y `status_command`. Un cambio que rompa a quien
   lo lee sube `version`.
4. **El demonio espera a la orden en otro hilo**, como mucho `timeout` segundos (30 por defecto;
   luego la mata). Así el resultado queda en el journal y `--once` no sale antes de avisar. Un
   aviso que falla solo deja una línea de aviso en el log: nunca cambia la ejecución ni sus
   checks.
5. **`lcr daemon notify RUN`** manda el aviso de una ejecución guardada (o lo enseña con
   `--print`). Sirve para probar la orden sin romper nada a propósito, y se niega a mandar un
   `run_failed` de una ejecución que no falló.

## Consecuencias

- Del lado de Palo hace falta una orden que lea el JSON y lo mande por Telegram, respetando sus
  modos de silencio. Es de ese proyecto y se le ha encargado aparte; cuando exista, se pone en
  `~/.config/lcr/daemon.toml` del PC.
- `lcr run` no avisa: lo lanza alguien que está mirando la terminal.
- Probado con una ejecución fallida real en Docker: la orden recibió el job, el paso `Tests` y
  la anotación `src/app.py:12`. Tests de que la orden lee el JSON, falla con su salida de error,
  se para por tiempo y no existe.

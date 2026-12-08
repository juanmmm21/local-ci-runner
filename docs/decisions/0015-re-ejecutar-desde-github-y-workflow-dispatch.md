# ADR 0015 — Re-ejecutar desde GitHub y `workflow_dispatch` sin webhooks

- Estado: aceptada
- Fecha: 2026-12-08

## Contexto

En GitHub se vuelve a lanzar CI de dos formas: el botón «Re-run» de un check (o «Re-run all
checks») y el botón «Run workflow» de un workflow con `workflow_dispatch`. Los dos están pensados
para webhooks: el primero manda a la App un `check_run`/`check_suite` con `action: rerequested`, y
el segundo crea una ejecución **de Actions**. El PC está tras NAT y lcr no recibe webhooks
(ADR 0001); cambiar eso exige un servidor público, y esa decisión es de Juan. Así que la pregunta
era qué rastro deja cada botón en la API que se pueda sondear.

Medido contra GitHub el 2026-12-08, en el check `rust` de `lcr-juanmmm21` sobre `eb43c13`:
`POST /check-runs/{id}/rerequest` (lo mismo que hace el botón) contesta 201, **el check run no
cambia** (sigue `completed`/`success`) y **el check suite de la App en ese commit vuelve a
`queued` con la conclusión vacía** y `updated_at` nuevo. La documentación dice lo mismo para los
dos botones («the status of the check suite is reset to queued and the conclusion is cleared»).

## Decisión

1. **Re-run por sondeo del check suite** (`lcr-github/src/reruns.rs`, `RerunWatcher`). lcr
   vigila los commits en los que ha dejado checks (hasta 50 por repo; el demonio decide cuánto
   tiempo) y pide `GET /commits/{sha}/check-suites?app_id=<App>` con `ETag`, así que un commit
   sin novedad cuesta un 304, que no gasta cuota. Un suite en `queued`, sin conclusión, con checks
   creados y **todos ellos terminados** es una re-ejecución pedida: si alguno sigue en cola o en
   curso, el suite está en cola porque lcr tiene trabajo en marcha. Cada suite se entrega una vez
   por `updated_at` (sigue en cola hasta que lcr crea checks nuevos; si alguien vuelve a pulsar,
   cambia la fecha y se entrega otra vez). Un commit que GitHub ya no conoce (422/404, un force
   push) se deja de vigilar.
2. **Se re-ejecuta todo lo de lcr en ese commit.** La API no dice qué botón se pulsó ni qué check:
   eso solo va en el webhook. La petición trae los últimos checks del suite con su
   `external_id` (`lcr-<ejecución>-<unidad>`, ADR 0014, ahora `LcrJobRef`), y con eso el demonio
   encuentra en su historial qué workflows y con qué evento volver a lanzar. Los checks se crean
   nuevos, con el mismo nombre: GitHub enseña el último.
3. **El botón «Run workflow» de GitHub no se soporta**, y se dice. Crea una ejecución de Actions,
   que con Actions encendido corre en los runners de GitHub (gasta los minutos que lcr quiere
   ahorrar) y con Actions apagado no existe; además la ejecución que se puede sondear
   (`/actions/runs?event=workflow_dispatch`) no trae las entradas. Recogerla sería correr dos
   veces o adivinar las entradas.
4. **`workflow_dispatch` se lanza con lcr**: `lcr run --event workflow_dispatch --input k=v`
   (con `--checks`, el resultado sale en GitHub igual). Para que lo que corre en local sea lo que
   GitHub habría aceptado, `lcr-workflow/src/dispatch.rs` aplica sus reglas: el workflow tiene
   que declarar el evento, entradas no declaradas → «unexpected inputs», obligatorias sin
   `default` → error con la ruta (`on.workflow_dispatch.inputs.target`), `choice` dentro de
   `options` (sin valor, la primera, como el formulario), `boolean` solo `true`/`false`,
   `number` numérico, como mucho 25 entradas; los nombres no distinguen mayúsculas. El contexto
   `inputs` conserva booleanos y números; `github.event.inputs` lo lleva todo como texto.
5. **`lcr github reruns`** enseña las re-ejecuciones pedidas en unos commits con el mismo
   sondeo, para probarlo sin demonio.

## Consecuencias

- Un «Re-run» de un solo check re-ejecuta todos los de lcr en el commit. Es más de lo pedido, pero
  nunca menos, y no exige webhooks.
- El tiempo hasta que lcr ve el botón es el intervalo de sondeo del demonio (Fase 6).
- Si un día hay webhooks (decisión de Juan, cambiaría el ADR 0001), el `check_run` `rerequested`
  diría el check exacto y los botones propios (`actions` en el check, evento `requested_action`)
  serían posibles; hoy no dejan rastro en la API y no se usan.

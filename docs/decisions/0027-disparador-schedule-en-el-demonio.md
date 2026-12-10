# ADR 0027 — El disparador `schedule` en el demonio, con recuperación de las horas perdidas

- Estado: aceptada
- Fecha: 2026-12-10

## Contexto

El demonio solo lanzaba lo que ve el sondeo (pushes y pull requests, ADR 0013) y los re-runs
(ADR 0018). `on.schedule` se leía pero no se disparaba nunca. Para que Juan pueda apagar GitHub
Actions en `portfolio` hace falta: su `deploy.yml` corre cada día con `cron: '17 5 * * *'` para
releer los repos públicos y volver a publicar mrtz.app. Sin eso, las cifras de la web se quedarían
congeladas hasta el siguiente push.

GitHub corre los `schedule` en la punta de la rama por defecto, en UTC, con la sintaxis POSIX de
cron, y si a la hora no hay sitio (o el runner no existe) simplemente no corre: no recupera nada.
En el PC de Juan el caso normal es otro: el PC puede estar apagado o reiniciándose a las 05:17.

## Decisión

1. **Cron propio y puro** (`lcr-workflow/src/cron.rs`, `CronSchedule`): cinco campos con `*`,
   `,`, `-`, `/`, nombres `JAN`–`DEC` y `SUN`–`SAT`, el 7 como domingo y la regla de Vixie para
   día del mes y de la semana (si los dos están acotados basta uno; si uno empieza por `*`, los
   dos). Sin `@daily` ni similares: GitHub tampoco los acepta. `latest_in(after, until)` busca
   hacia atrás día a día la última hora que toca en `(after, until]`, así que meses de hueco
   cuestan poco. Un cron mal escrito invalida el workflow al leerlo, con el campo
   (`on.schedule[1].cron`), como hace GitHub. Sin dependencia nueva: el calendario sale del
   algoritmo `civil_from_days` de Howard Hinnant.
2. **Marcas por `cron`** (`schedule_marks` en SQLite, migración 5): por repo, workflow y
   expresión, el último instante ya atendido. En cada vuelta del sondeo, tras los eventos, el
   demonio mira la punta de la rama por defecto de la foto; si se ha movido, relee sus workflows
   (una petición más por push a esa rama, no por vuelta) y rehace el horario
   (`daemon/schedule.rs`, puro). Cada `cron` con una hora en `(marca, ahora]` lanza **una**
   ejecución, la de la última hora: tres días apagado no son tres despliegues seguidos.
3. **Recuperar lo perdido al arrancar**: las marcas solo se guardan cuando cambian de verdad (al
   lanzar o al cambiar el horario), y como la foto, cuando todo lo que lanzó el repo ha acabado.
   Entre dos guardadas no tocó nada, así que la marca guardada basta para ver, al volver, que la
   hora pasó con el PC apagado; y un corte a mitad del despliegue lo repite al arrancar. El log
   lo dice (`missed while lcr was not running`).
4. **Un `cron` nuevo empieza ahora**: no se lanza por horas de antes de existir (ni la primera vez
   que el demonio ve el repo). Uno que desaparece del workflow pierde su marca; uno que sigue
   igual la conserva aunque el workflow cambie.
5. **La ejecución** es la de GitHub: `github.event_name = schedule`, `github.ref` la rama por
   defecto, `github.sha` su punta (donde van los checks), `github.event.schedule` la expresión.
   Es de confianza (ADR 0026): recibe los secretos del repo y un token con escritura. `[skip ci]`
   no la para (en GitHub solo vale para push y pull request). Se puede repetir con «Re-run» como
   las demás.
6. **En seco** (`--dry-run`) dice qué lanzaría y no guarda marcas.

## Consecuencias

- Si un `cron` cambia de expresión con el demonio parado, la hora perdida de la nueva no se
  recupera (es una marca nueva).
- GitHub nunca corre un `schedule` más de una vez cada 5 minutos; lcr no pone ese límite. Un
  `* * * * *` correría en cada vuelta del sondeo (60 s).
- GitHub pone de `actor` a quien tocó el `cron` por última vez; el sondeo no lo sabe y usa al
  dueño del repo.
- GitHub desactiva los `schedule` de los repos públicos sin actividad en 60 días; lcr no.
- Un `schedule` y un push que llegan en la misma vuelta corren los dos; el `concurrency` del
  workflow los ordena como en GitHub.

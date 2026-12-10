# ADR 0026 — Endurecimiento (4): secretos solo a eventos de confianza

- Estado: aceptada
- Fecha: 2026-12-10

## Contexto

Hasta ahora el contexto `secrets` de un job solo tenía `GITHUB_TOKEN`: cualquier otro
`secrets.X` valía cadena vacía, como un secreto que no existe en GitHub. Era seguro, pero los
workflows que despliegan no pueden ir así: `portfolio/deploy.yml` lee `CLOUDFLARE_API_TOKEN`,
`CLOUDFLARE_ACCOUNT_ID` y `PRIVATE_REPOS_TOKEN`. Los secretos de Actions no se pueden leer por la
API (solo escribirlos), así que lcr no puede traerlos de GitHub: tiene que tenerlos el PC.

GitHub no da los secretos de Actions a todo el mundo: ni a pull requests de forks (código de
fuera) ni a las ejecuciones de Dependabot (traen una versión de una dependencia que nadie ha
revisado; GitHub les da sus secretos de Dependabot y un token de solo lectura). Lo que el sondeo
de lcr no sabe es quién empujó: sin webhooks no hay `actor` (ADR 0013).

## Decisión

1. **Fichero por repo**: `secrets = "RUTA"` en su `[[repo]]` de `daemon.toml`. TOML de nivel
   superior, `NOMBRE = "valor"` (comillas triples para claves de varias líneas), con las reglas de
   nombres de GitHub (letras, números y `_`; ni empezar por número ni por `GITHUB_`; sin
   distinguir mayúsculas). Se niega si el grupo u otros pueden leerlo (como `ssh` con las claves),
   si un valor está vacío (no se podría enmascarar) o pasa de 48 KB. Los errores dicen el nombre y
   la línea, nunca el valor. `lcr run --secrets-file RUTA` usa el mismo formato.
2. **Confianza del evento** (`daemon/trust.rs`, puro): `Trusted` para pushes y pull requests desde
   ramas del propio repo; `Fork` para pull requests de forks; `Dependabot` para ramas que empiezan
   por `dependabot` (como pull request o como push). Es la forma de reconocerlo sin `actor`: una
   rama humana con ese nombre solo pierde los secretos, nunca gana nada. Los re-runs recalculan la
   confianza con lo guardado en su semilla (fork, ref y rama), así que tampoco ganan nada.
3. **Solo `Trusted` recibe secretos**; `Fork` y `Dependabot` reciben un token de solo lectura
   (antes solo los forks). A estos ni se les abre el fichero: uno roto no les para la ejecución.
   Tampoco montan la caché de dependencias (ADR 0011): sus volúmenes son del repo entero, y una
   dependencia comprometida que se quedara ahí la restauraría después `main`, con secretos.
4. **Se leen en cada ejecución**, no al arrancar: cambiar un secreto no pide reiniciar y no viven
   en memoria más que lo que dura la ejecución. Si el fichero no se puede leer, la ejecución no
   arranca: check fallido con el motivo (y aviso, ADR 0023), en vez de correr sin ellos y fallar
   de forma confusa a mitad de un despliegue.
5. **Nunca en logs ni en la base de datos**: los valores entran en la máscara del job antes del
   primer paso (`JobEnvironment::secret_values`, con el token), así que salen como `***` en el
   log, el check y el historial. Como en GitHub, no llegan a ningún paso como variable si el
   workflow no los pide con una expresión, y dentro de una compuesta no existe `secrets`. `Debug`
   de `Secrets` solo enseña los nombres. El log y el check de cada job dicen qué secretos recibió,
   por nombre, o por qué ninguno (`repository secrets withheld: pull request from a fork`).

## Consecuencias

- Los workflows que despliegan pueden correr en lcr sin tocarlos, con los secretos copiados a mano
  al PC. Mantenerlos al día con los de GitHub es cosa de Juan: lcr no puede leerlos de allí.
- Un secreto muy corto (`1`) tapa cada `1` del log, igual que en GitHub.
- No hay secretos de entorno (`environment:`) ni de organización: los repos de Juan son de su
  usuario y no usan entornos con secretos propios.
- `pull_request_target` (que sí recibe secretos en forks) no lo sondea lcr; si llegara, habría que
  revisar esta regla.

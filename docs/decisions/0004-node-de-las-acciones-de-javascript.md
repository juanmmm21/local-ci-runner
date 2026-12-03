# ADR 0004 — Con qué Node corren las acciones de JavaScript

- Estado: aceptada
- Fecha: 2026-12-03

## Contexto

Las acciones de JavaScript (`runs.using: node20`, `node24`…) necesitan Node dentro del contenedor
del job. El runner oficial trae su propio Node en `externals/` y lo usa siempre, sin mirar el de
la máquina; además ya corre las acciones `node12`, `node16` y `node20` con un Node más nuevo.
`catthehacker/ubuntu:act-24.04`, la imagen por defecto (ADR 0002), trae Node 24 en el `PATH`.

## Decisión

1. **Se usa el `node` de la imagen**, buscado una vez al arrancar el contenedor (`command -v
   node`), y se guarda su ruta absoluta: un `setup-node` posterior no cambia con qué Node corren
   las acciones, igual que en GitHub.
2. **Vale si no es más viejo que el que pide la acción.** Una imagen sin `node`, o con uno más
   viejo, hace que el paso se informe como no soportado con el motivo; nunca se corre la acción
   con un Node que no le corresponde sin decirlo.
3. **El código de las acciones remotas se monta de solo lectura** en
   `/github/actions/<owner>/<repo>/<sha>`, una carpeta por commit; las locales ya están en el
   workspace. Una acción no puede tocar la caché que comparten todos los jobs.
4. **`pre` y `post` como en GitHub**: los `pre` de las remotas antes del primer paso (las locales
   no lo tienen: aún no existen), los `post` al final en orden inverso de los pasos cuya parte
   principal llegó a lanzarse, con `pre-if`/`post-if` (`always()` por defecto). Cada fase tiene su
   hueco propio para script, ficheros de comandos y PID, y el estado de `GITHUB_STATE` pasa a las
   fases siguientes del mismo paso como `STATE_<nombre>`.

## Consecuencias

- No hay que bajar ni mantener binarios de Node: con la imagen por defecto funciona tal cual.
- Una imagen propia (`--image`) sin Node no corre acciones de JavaScript; se dice en el paso.
- Si algún día una acción depende de una versión exacta de Node (rarísimo), se puede montar un
  Node propio de solo lectura con el mismo mecanismo de montajes sin cambiar el resto.

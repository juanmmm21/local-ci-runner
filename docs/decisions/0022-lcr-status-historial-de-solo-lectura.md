# ADR 0022 — `lcr status`: el historial en la terminal, de solo lectura

- Estado: aceptada
- Fecha: 2026-12-09

## Contexto

Con el demonio como servicio (ADR 0021), lo que hace lcr solo se veía en el journal de systemd o
en los checks de GitHub, repo a repo. El historial de SQLite (`~/.local/state/lcr/lcr.db`) ya
guarda ejecuciones, jobs, pasos y logs; faltaba enseñarlo. La base de datos la está escribiendo el
demonio mientras se consulta.

## Decisión

1. **Solo lectura de verdad**: `Store::open_read_only` abre con `SQLITE_OPEN_READ_ONLY`, sin
   migraciones ni `PRAGMA` que escriban. Consultar no puede estropear ni bloquear al demonio (WAL
   deja leer mientras escribe). Un esquema más nuevo se rechaza como siempre; uno más viejo se lee
   (las migraciones solo añaden tablas) y lo que falte, como las semillas de los re-runs, se calla
   en vez de fallar. Un fichero sin esquema de lcr es `NotADatabase`. Si no existe el fichero,
   `lcr status` lo dice y sale bien, sin crearlo.
2. **Tres vistas**: la lista (`lcr status`, con `--repo` con o sin dueño y sin distinguir
   mayúsculas, `--failed` y `-n`) con una cabecera de lo que corre ahora y cómo acabaron las
   ejecuciones de las últimas 24 h; una ejecución (`lcr status N`) con sus jobs, pasos, tiempos,
   las anotaciones de error bajo el paso que las dio y quién la lanzó (demonio con su intento, o
   `lcr run`); y su log guardado (`--log`, de los jobs que fallaron, o de todos si ninguno falló;
   `--job` por nombre del check o por clave de `jobs:`).
3. **Pintado puro y probado**: las funciones de `status.rs` reciben la hora y el estilo y devuelven
   texto. Colores solo en terminal y nunca con `NO_COLOR`; el relleno de columnas cuenta lo que se
   ve, no los códigos de color.
4. **Horas en UTC**: el workspace no trae crate de fechas ni base de zonas horarias, y no compensa
   para esto. La lista usa tiempo relativo («5 min ago») durante una semana; la vista de una
   ejecución da la hora con «UTC» escrito.

## Consecuencias

- Probado contra el historial real del servicio mientras corría y con un workflow de demo en
  Docker con un job de matriz que falla: el fallo sale con su paso y su anotación con fichero y
  línea.
- El aviso a Palo cuando falla un job (segunda mitad de la casilla del roadmap) no entra aquí:
  es opcional y lo decide Juan.

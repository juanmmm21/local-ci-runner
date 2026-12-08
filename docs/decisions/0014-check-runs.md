# ADR 0014 — Check runs de cada job

- Estado: aceptada
- Fecha: 2026-12-08

## Contexto

El resultado de cada job tiene que verse en GitHub, en el commit o el pull request, como se ve el
de Actions (ADR 0001). Solo una GitHub App puede escribir check runs, y la App ya existe
(`lcr-juanmmm21`, ADR 0012). La API pone límites: 65 535 caracteres en `output.summary` y
`output.text`, 255 en `output.title`, 50 anotaciones por petición, y cada anotación necesita
fichero y líneas.

## Decisión

1. **Un check run por job** (por combinación de matriz), con el nombre del check del plan, en el
   SHA probado y con `external_id` = `lcr-<run>-<unidad>` para encontrarlo al re-ejecutar. Se
   crea **en cola** cuando el planificador lo encola, pasa a **en curso** al arrancar y se cierra
   con su conclusión, que es la misma que da `lcr` (éxito, fallo, cancelado, tiempo agotado,
   saltado).
2. **Lo no soportado es un fallo con el motivo**, como en `lcr run`: un `runs-on: macos-14` sale
   en rojo con «Not supported by lcr» y la razón, nunca en verde ni en gris. Un paso no soportado
   se marca en el resumen con su motivo.
3. **Salida**: el título dice el resultado en una línea («All 8 steps passed», «Failed at
   `cargo test`»); el resumen lista los pasos con su estado, los avisos del runner y los
   `GITHUB_STEP_SUMMARY` de los pasos; el texto lleva **el final del log** en un bloque de código,
   lo que quepa en 65 535 caracteres, diciendo cuántas líneas se quedaron fuera (lo último es lo
   que explica un fallo; el log entero está en el historial de `lcr`).
4. **Anotaciones en lotes de 50**: la primera tanda va con la conclusión y el resto en
   actualizaciones que GitHub suma. Las que no tienen fichero (las del runner, un `::warning::`
   suelto) van a la línea 1 del workflow, como hace el runner oficial; las columnas solo se mandan
   si la anotación es de una sola línea, que es lo que admite la API.
5. **Hablar con GitHub nunca para un job**: si una llamada falla, se avisa y el job sigue; un check
   que no se pudo crear al encolar se crea al arrancar o al acabar.
6. **`lcr run --checks`** lo prueba sin demonio: exige un checkout sin cambios (el check se cuelga
   de un commit; con cambios sin guardar lo probado no sería ese commit) y que el commit esté en
   GitHub. El demonio (Fase 6) usa lo mismo.

## Consecuencias

- En un repo con Actions encendido, cada job sale dos veces en el commit: el de `github-actions` y
  el de `lcr-juanmmm21`. Así se pueden comparar hasta que Juan decida apagar Actions (Fase 7).
- Un job que solo puede correr en macOS sale en rojo en los checks de `lcr` mientras Actions lo
  siga corriendo en verde: es lo honesto, y la Fase 7 decide qué hacer con esos repos.

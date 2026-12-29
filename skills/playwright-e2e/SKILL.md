---
name: playwright-e2e
description: Pruebas de punta a punta en un navegador real con las tools MCP de Playwright, y cómo dejarlas escritas como tests repetibles.
triggers:
  - e2e
  - end-to-end
  - punta a punta
  - extremo a extremo
  - playwright
  - navegador
  - formulario
agents:
  - e2e_tester
  - semi_sr_dev
---

# Pruebas de punta a punta

## Con las tools `mcp__playwright__*`
1. **Servidor**: para una página estática usa `serve_folder` con su carpeta y abre la URL que devuelve (`file://` está bloqueado; no montes tu propio servidor). Si la app tiene backend, levántala con `bg_start` y confirma en `bg_logs` la URL y el puerto reales.
2. **Bucle**: `browser_navigate` → `browser_snapshot` → actúa con el `ref` del último snapshot (`browser_click` con `target: "e12"`) → nuevo `browser_snapshot`. Los `ref` caducan cuando la página cambia.
3. **Comprueba el resultado, no el clic**: una acción sin error no prueba nada. Busca en el snapshot el texto o estado esperado; si tarda, `browser_wait_for` con ese texto.
4. **Cada flujo**: camino feliz, un dato inválido, un campo vacío y recargar la página.
5. **Al final de cada flujo**: `browser_console_messages` (nivel `error`) y `browser_network_requests` (respuestas 4xx/5xx).
6. **Cierra**: `bg_kill` del servidor.

## Reporte
Tabla `flujo | pasos | esperado | observado | OK/FALLA`. Cita el texto real del snapshot o de la consola. Lo que no llegaste a abrir va como `NO PROBADO`.

## Dejarlo como test del proyecto
Solo si el proyecto ya usa `@playwright/test` o el encargo lo pide:
- Localiza por rol y texto visible (`getByRole('button', { name: 'Guardar' })`), no por clases CSS.
- Aserciones que esperan solas (`await expect(locator).toHaveText(...)`); nada de `waitForTimeout`.
- `webServer` en `playwright.config` para que el test levante la app.
- Ejecuta `npx playwright test --reporter=line`: un test que no se ha ejecutado no está terminado.

---
name: dogfood-qa
description: Pruebas exploratorias y adversarias E2E (UI, formularios, consola JS, layout responsive y casos límite) para e2e_tester y frontend_inspector.
triggers:
  - dogfood
  - e2e
  - usabilidad
  - edge case
  - casos límite
  - consola js
  - overflow
agents:
  - e2e_tester
  - frontend_inspector
---

# 🧪 Skill: Dogfooding & Adversarial UX/QA Testing

No des por buena una aplicación solo porque compila o su pantalla inicial carga sin texto cortado.

## 1. Flujo de Prueba Exploratoria Web/UI
1. Levanta el servidor con `bg_start` y verifica con `bg_logs` que escucha en el puerto esperado sin errores de arranque.
2. Con `vision_inspect` (si lo tienes) revisa el layout en **desktop (1440x900)**, **tablet (768x1024)** y **mobile (375x812)**.
3. Con las tools `mcp__playwright__*` (si las tienes) recorre los flujos. Verifica explícitamente, y marca `NO PROBADO` lo que tus tools no permitan medir:
   - Cero errores en consola JS / `pageerror` ni respuestas HTTP `4xx`/`5xx` inesperadas.
   - Sin desbordamiento horizontal (`scrollWidth <= clientWidth`), botones inaccesibles ni texto truncado ilegible.
   - Estados vacíos (*empty states*), estados de carga y mensajes de error visibles.

## 2. Casos Adversarios (CLI / API / UI)
- Inputs vacíos, cadenas muy largas o caracteres Unicode/UTF-8.
- Peticiones sin token / token expirado / archivo inexistente.
- Cierra siempre los procesos temporales con `bg_kill` al terminar y reporta `PASS` o `FAIL` con evidencia exacta (archivo, línea, log).


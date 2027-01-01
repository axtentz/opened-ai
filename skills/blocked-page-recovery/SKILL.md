---
name: blocked-page-recovery
description: Qué hacer cuando web_rag no puede leer una página (403, 404, 429, CAPTCHA o sin texto) sin caer en bucles.
triggers:
  - blocked
  - bloqueada
  - cloudflare
  - captcha
  - anti-bot
  - "error 403"
  - "error 429"
  - "http 403"
  - "http 429"
agents:
  - web_researcher
---

# Página que no se deja leer

No repitas la misma URL ni intentes saltarte un CAPTCHA. `web_rag` ya abrió en el navegador las que necesitan JavaScript: si avisa de que falta el texto, otro intento dará lo mismo.

1. **404**: la dirección cambió o no existe. Busca con `query` el título o el nombre del archivo; no pruebes variantes de memoria.
2. **403, 429 o CAPTCHA**: busca el mismo contenido en otro sitio: el repositorio oficial, su `README.md`, `docs.rs/<crate>`, el registro del paquete o `llms.txt` del propio sitio.
3. **Archivo de GitHub**: ábrelo con su dirección normal (`/blob/`); se lee el original.
4. **Dos alternativas sin éxito**: para. Di qué fuente no se pudo leer y entrega solo lo que confirmaste en las demás.

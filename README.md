# ⚡ Opened-AI (`oai`): harness agéntico para LLMs locales

[![CI](https://github.com/axtentz/opened-ai/actions/workflows/ci.yml/badge.svg)](https://github.com/axtentz/opened-ai/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

> **In English:** a lightweight agentic harness in Rust for local LLMs: a single ~10 MB binary that works with any OpenAI-compatible server (`llama.cpp`, `llama-swap`, Ollama, LM Studio), from CPU-only laptops to dedicated GPUs. The documentation below is in Spanish.

**Opened-AI** (`oai`) es un harness agéntico escrito en **Rust** (un binario de ~10 MB) para trabajar con **LLMs locales**: modelos MoE y densos cuantizados servidos con `ik_llama.cpp` / `llama.cpp` + `llama-swap`, o cualquier endpoint compatible con OpenAI. Está pensado para ventanas de contexto acotadas, de **16K a 64K tokens**.

Los harnesses pensados para APIs en la nube asumen ventanas de 128K–200K tokens. Opened-AI sigue otra arquitectura: **subagentes secuenciales con contexto desechable**.
- Un agente principal, el **TI Manager**, planifica y coordina. Su prompt conserva las reglas completas y ve el roster de cada subagente (rol, modelo y herramientas) para decidir a quién delega y por qué; su contexto se mantiene limpio porque el trabajo pesado ocurre en los subagentes.
- Los **subagentes especializados** exploran, editan, prueban, investigan en la web e inspeccionan interfaces visualmente. Cada uno trabaja en una ventana **efímera** y devuelve un reporte compacto con estado verificable, cambios Git y un checkpoint para deshacer.

Se integra en tu entorno de cinco formas: **TUI**, **MCP**, **ACP**, **proxy OpenAI** y **CLI one-shot**.

---

## Caso real: una landing hecha por un modelo de 4B, solo con CPU

El [`index.html`](index.html) de este repo lo construyeron los agentes de `oai` sin ayuda, con **Qwen3.5-4B** en un portátil **sin GPU** y **16K de contexto**. Se publica tal como lo dejó el modelo, sin retoques.

<p align="center">
  <img src="docs/images/showcase-landing-desktop.png" alt="Landing generada por Qwen3.5-4B (escritorio)" width="66%">
  &nbsp;
  <img src="docs/images/showcase-landing-mobile.png" alt="Landing generada por Qwen3.5-4B (móvil)" width="25%">
</p>

> *"Hey TI manager por favor requiero que leas el README.md de este proyecto y con ayuda de tus subagentes generes una pagina web de una sola pestaña, pero divisiones en boxes, cartas y responsive sobre las bondades de este proyecto"*: el prompt completo, sin más intervención humana.

| | |
| :--- | :--- |
| **Equipo** | Intel i7-13700H, 16 GB DDR5 en un solo canal (~25 GB/s), sin GPU |
| **Backend** | llama.cpp en CPU, Qwen3.5-4B Q4_K_M para todos los agentes, contexto de 16K |
| **Flujo** | TI Manager → `explorer` (lee el README) → `software_architect` (diseña) → `semi_sr_dev` (escribe `index.html`) → `frontend_inspector` (revisa escritorio, tablet y móvil) |
| **Coste** | 36 llamadas al modelo, prompt máximo de 12.968 tokens, ~21.500 tokens generados, ~80 min a 7–10 t/s |
| **Guardas que actuaron** | 3 compactaciones de contexto, 1 bloqueo del loop guard, 3 reintentos de `write_file` truncado. El arquitecto agotó sus pasos y su síntesis bastó para que el dev continuara |

Lo que no quedó perfecto: el pie dice "© 2024" y el enlace "Docs" no lleva a ninguna sección. Las capturas de arriba se tomaron con Edge y emulación de dispositivo. Las del propio `frontend_inspector` salen recortadas en móvil porque Chrome/Edge headless no baja de unos 500 px de ancho con `--window-size`.

---

## Instalación rápida

### Linux / macOS
```bash
git clone https://github.com/axtentz/opened-ai.git
cd opened-ai
./install.sh --server <SERVER_HOST_OR_IP>
```

### Windows (PowerShell)
```powershell
git clone https://github.com/axtentz/opened-ai.git
cd opened-ai
.\install.ps1 -ServerHost <SERVER_HOST_OR_IP>
```

Los instaladores descargan el binario precompilado de la [release](https://github.com/axtentz/opened-ai/releases) que corresponde a la versión del repo y verifican su SHA-256, así que **no hace falta tener Rust**. Hay binarios para Linux x86_64/arm64 (estáticos, musl), Windows x64 y macOS Intel/Apple Silicon. Si no hay binario para tu plataforma, compilan con `cargo`. Para forzar la compilación usa `--from-source` (o `-FromSource` en PowerShell). Después instalan las skills y los perfiles de `config/`.

### Desde fuente
```bash
cargo build --release   # target/release/oai(.exe)
oai status              # config cargada, permisos, coste del prompt del TI Manager y modelos del servidor
```

---

## 1. ¿Por qué Opened-AI para LLMs locales?

| Enfoque tradicional | Limitación en LLMs locales | Solución en **Opened-AI** |
| :--- | :--- | :--- |
| System prompts de 6K–11K tokens | Consumen la ventana antes del primer turno | Prompt base del TI Manager de ~2.2K tokens (system + tools) con reglas y roster completos (`oai status` muestra cuánto ocupa) y esquemas de tools planos |
| Hilos monolíticos acumulativos | Salidas de consola, archivos y `<think>` saturan el contexto | Contexto desechable por subtarea; el manager solo recibe el reporte |
| Ejecución paralela en un solo nodo | Multiplica KV Cache y VRAM | Ejecución secuencial con `save/restore` de slots (`/slots`) |
| Contexto que desborda `n_ctx` | El servidor responde 400 y la misión muere | Presupuesto **antes** de cada llamada (recorte de salidas antiguas + compactación) y reintento tras desborde |

### Equipos probados

| Equipo | Backend | Modelos | Contexto | Generación |
| :--- | :--- | :--- | :--- | :--- |
| **Homelab**: RTX 3060 Ti 8 GB + 32 GB DDR4 | ik_llama.cpp + llama-swap, expertos MoE en CPU (`-ot`), KV `q8_0`/`q4_0` | MoE 35B-A3B (Qwen3.6, Qwen3.8) en IQ3_M, Gemma 4 26B-A4B | **65K** | **20–30 t/s** |
| **Portátil sin GPU**: i7-13700H, 16 GB DDR5 (un canal) | llama.cpp CPU | Qwen3.5-4B Q4_K_M | 16K | 7–10 t/s (~50 t/s de prompt) |

**Pendiente:** probar Qwen4-35B-A3B en el homelab (llama.cpp ≥ b12969 o la arquitectura `qwen4exp` de ik_llama.cpp). Según los primeros reportes responde más rápido que Qwen3.6.

---

## 2. Arquitectura: TI Manager + subagentes efímeros

```mermaid
flowchart TD
    User(["Usuario (TUI / IDE vía ACP o MCP / CLI)"]) -->|"Requerimiento o bug"| TIManager

    subgraph PersistentContext["Contexto persistente (compacto)"]
        TIManager["TI Manager<br/>- Plan en .harness/PLAN.md<br/>- Delega subtareas atómicas<br/>- Evalúa estados verificables"]
    end

    TIManager -->|"delegate_subagent"| Dispatcher["Runtime: presupuesto de contexto · loop guard · sandbox · permisos"]

    subgraph DisposableContexts["Contextos efímeros (se destruyen al terminar)"]
        direction LR
        Explorer["explorer"]
        Dev["semi_sr_dev"]
        QA["qa_tester"]
        WebRAG["web_researcher"]
        VisionUI["frontend_inspector"]
    end

    Dispatcher --> Explorer & Dev & QA & WebRAG & VisionUI
    Explorer & Dev & QA & WebRAG & VisionUI -->|"Reporte: estado · cambios Git · checkpoint · entregable"| TIManager

    subgraph LocalEngine["Backend OpenAI-compatible (ej. llama-swap :8080)"]
        LlamaSwap["llama-swap"] --> LlamaServer["llama.cpp / ik_llama.cpp<br/>KV cuantizada · offload VRAM/RAM · /slots"]
    end

    TIManager <--> LlamaSwap
    DisposableContexts <--> LlamaSwap
```

### 2.1. Slot-swap y contexto efímero

```mermaid
sequenceDiagram
    participant Mgr as TI Manager
    participant Harness as oai
    participant Swap as llama-swap
    participant Sub as Subagente

    Mgr->>Harness: delegate_subagent
    Harness->>Swap: POST /upstream/{modelo_mgr}/slots/0?action=save
    Harness->>Harness: git checkpoint (refs/oai/checkpoints/*)
    Harness->>Swap: hot-swap al modelo del subagente (si difiere)
    Sub->>Swap: herramientas en ventana limpia
    Harness->>Harness: verify_command (si editó)
    Sub-->>Harness: reporte compacto + estado
    Harness->>Swap: POST .../slots/0?action=restore
    Harness-->>Mgr: reporte (~200 tk)
```

---

## 3. Agentes

### 3.1. `ti_manager`
Divide el objetivo en hitos dentro de `.harness/PLAN.md`, delega una subtarea atómica a la vez y valida cada reporte. El historial persiste en `.harness/manager_session.json` (`/resume`). Las escrituras son atómicas, y si el archivo se corrompe se respalda en vez de perderse.

**Control de avance real.** Solo cuenta como avance un subagente con estado `COMPLETED`/`COMPLETED_VERIFIED`, o un hito nuevo marcado en el plan. Reescribir el plan sin marcar nada no cuenta. Tras 5 turnos sin avance, el harness le pide al manager que se reenfoque. Tras 10 se pausa con un checkpoint. Si un subagente falla dos veces seguidas, escala al usuario.

### 3.2. Subagentes

| Subagente | Rol | Herramientas principales |
| :--- | :--- | :--- |
| `explorer` | Mapa de código (solo lectura) | `list_files`, `find_files`, `search_code`, `read_file` |
| `software_architect` | Diseño y auditoría de arquitectura | lectura + `write_file` para ADRs, `vision_inspect` |
| `semi_sr_dev` | Implementación / refactor | `read_file`, `apply_diff`, `write_file`, `shell_exec`, `bg_*` |
| `qa_tester` | Builds, tests, diagnóstico | `shell_exec`, `bg_*`, lectura |
| `e2e_tester` | Pruebas de punta a punta en un navegador real | Playwright (MCP), `bg_*` |
| `web_researcher` | Documentación web | `web_rag` |
| `frontend_inspector` | Auditoría visual | `vision_inspect`, `bg_*` |
| `security_auditor` | Auditoría OWASP/CWE | lectura + `shell_exec` |

**Estados del reporte**

| Estado | Significado |
| :--- | :--- |
| `COMPLETED_VERIFIED` | Editó y `verify_command` pasó |
| `COMPLETED` | Terminó (agente de lectura o sin verificación configurada) |
| `COMPLETED_NO_EDITS` | Se esperaban cambios y no editó nada (no cuenta como avance) |
| `INCOMPLETE` | Respondió vacío, cortado o con una llamada ilegible (no cuenta como avance) |
| `VERIFY_FAILED` | La verificación siguió fallando tras devolverle el error |
| `MAX_ITERATIONS_REACHED` | Agotó pasos; incluye una síntesis de lo hecho y lo pendiente |

---

## 4. Capacidades y guardas

1. **Edición segura (`apply_diff` / `write_file`)**
   * SEARCH/REPLACE **exacto y único**. Si el bloque aparece varias veces, devuelve las líneas para que el modelo añada contexto, o se puede usar `replace_all`.
   * Si no hay coincidencia exacta, intenta una **coincidencia flexible por espacios**, siempre que sea única, y re-indenta el reemplazo.
   * Quita los números de línea (`  12 | `) que el modelo copia de `read_file`.
   * Cuando falla, muestra el fragmento más cercano. `write_file` no reemplaza un archivo existente que el agente no haya leído. Rechaza `search` vacío y `write_file` sin `content`, que antes vaciaba el archivo.
   * Si el encargo pide basarse en un archivo («lee README.md y…»), nadie escribe hasta que algún agente lo haya leído.
   * Escritura atómica que preserva el estilo CRLF/LF y el BOM del archivo, seguida de un diagnóstico post-edición (JSON/YAML, `ast.parse` de Python, `node --check`, delimitadores con soporte de lifetimes de Rust).
2. **Guarda antialucinación multi-lenguaje.** Detecta símbolos inexistentes (Rust, TS/JS, Python, Go, C#, Java) y bloquea nuevas ediciones hasta que el subagente consulte la dependencia instalada.
3. **Anti-bucles**
   * `LoopGuard` con ventana deslizante y firma canónica: bloquea repeticiones idénticas y alternancias A-B-A-B, y se reinicia cuando el workspace cambia.
   * Si un agente de edición pasa 8 pasos sin editar, recibe un correctivo.
   * Si agota sus pasos, produce una síntesis post-límite.
4. **Cliente LLM robusto**
   * Reintentos con backoff ante caídas de conexión, 429 y 5xx (por ejemplo, durante el hot-swap).
   * Timeout hasta el primer token y timeout de inactividad entre chunks: una generación larga pero sana no se corta.
   * Si el modelo corta su respuesta por `max_tokens` (`finish_reason=length`), se le pide que continúe.
   * IDs de tool call únicos.
   * Reparación automática de historiales con tool calls sin resultado (Ctrl+C, abortos).
5. **Parser tolerante.** Acepta `<tool_call>{…}</tool_call>` (Hermes/Qwen), `<function=…><parameter=…>` (Qwen3-Coder) y bloques ```` ```json ```` solo si nombran una herramienta permitida.
6. **Shell y procesos**
   * `shell_exec` con timeout (300 s por defecto); al vencer, mata todo el árbol de procesos.
   * La salida se captura acotada: se conservan el inicio y el final, que es donde está el error.
   * `bg_start` / `bg_logs` / `bg_kill` solo actúan sobre procesos registrados por el propio harness.
   * `serve_folder` sirve una carpeta del workspace en `127.0.0.1` para abrir una página estática en el navegador; es de solo lectura y no publica archivos ocultos (`.env`, `.git`).
7. **Búsqueda.** `search_code` respeta `.gitignore` (usa el motor de ripgrep), acepta regex y usa smart-case.
   También busca dentro de Word, Excel, PowerPoint, OpenDocument y PDF. `read_file` los abre como texto, por partes: dice en qué línea empieza cada página, hoja, diapositiva o apartado, y conserva coordenadas, fórmulas, notas y comentarios. No necesita Office ni Python. Nunca los sobrescribe: un documento no es texto plano, y quedaría dañado. Los PDF de internet se leen igual con `web_rag`.
8. **Web RAG.** Busca con tu propio SearXNG (sección `web:`; ejemplo en [`examples/searxng`](examples/searxng)) o, sin instalar nada, con Parallel, TinyFish y Exa: servicios gratuitos que no piden clave ni cuenta. Reciben el texto de cada búsqueda, así que `oai` pide permiso la primera vez (`free_services: allow` o `deny` lo deja fijo). El que llega a su límite descansa unos minutos y responde el siguiente; después quedan DuckDuckGo y, como último recurso, GitHub, Hacker News y Wikipedia, en el idioma de la pregunta, de los que se descarta lo que no trate de lo buscado. Lee páginas por partes (`page`) y lista sus enlaces para seguir navegando; en una larga va directo a los tramos que hablan de lo buscado (`url` y `query` juntos). Lo ya leído se guarda en memoria durante la sesión. Si un informe cita un enlace que nadie abrió, `oai` lo dice al modelo y a ti, sin impedir que se escriba. Si una fuente falla, dice cuál y por qué. Bloquea destinos de red privada (anti-SSRF), limita cada descarga a 3 MB y marca el contenido web como **no confiable**. Las páginas que solo tienen texto al ejecutar su JavaScript se abren en tu Chrome, Edge o Chromium (`render_js: false` lo desactiva): el navegador no tiene red propia, y cada petición la hace `oai` sin llegar nunca a tu red privada.
9. **Visión.** Chrome/Edge/Chromium headless con el sandbox activo y el viewport emulado por CDP (exacto también por debajo de 500 px). Primero **mide** la página sin depender de ningún modelo (scroll horizontal, elementos desbordados, contraste WCAG, anclas rotas, errores de consola) y después pide el dictamen a un modelo multimodal (`mmproj`). Antes de enviar la imagen consulta `/props`; si el modelo no acepta imágenes o la llamada falla, la herramienta devuelve `[ERROR vision_inspect: SIN ANÁLISIS VISUAL]` en vez de un dictamen vacío. Todo se ajusta en la sección `vision:` de la config.
10. **Reparto del trabajo (`autonomy`).** Con `auto`, el agente principal hace él mismo lo corto y encarga siempre lo largo: el programa mide lo que lee y escribe, y pasado un límite (`delegate_above_tokens`) lo que falta va a subagentes. Los modelos de hasta 16B conservan los controles contra invenciones. Un subagente recibe la petición y los archivos ya leídos que le tocan, puede hacer una pregunta y se retoma con `resume` sin perder lo aprendido; su conversación queda en `.harness/subagents`, fuera del contexto principal. Nadie se detiene por contar turnos: solo por un bucle demostrado o por tiempo.
11. **Comprobación automática.** Al terminar, el programa abre en un navegador las páginas HTML escritas y pulsa sus botones sin enviar datos. Si hay página en blanco, errores de JavaScript, enlaces internos rotos o botones sin efecto, el modelo recibe el fallo concreto (dos rondas como máximo) y lo que quede aparece en el informe. Si un archivo se corta por longitud, se guarda lo recibido y se continúa con `append_file`.
12. **Skills bajo demanda.** Archivos `skills/<nombre>/SKILL.md` que se activan por triggers; `agents:` limita qué agentes la reciben sola. Entran como mucho dos por encargo, primero las que más triggers aciertan.
13. **Optimización para llama-swap.** `/slots` save/restore del TI Manager, poda de `<think>` histórico y lectura del `n_ctx` real del servidor para fijar el presupuesto.
14. **Trazas.** Cada llamada LLM y cada herramienta queda registrada en `.harness/traces/run-*.jsonl`, con tokens, latencia, `finish_reason` y resultado.

---

## 5. Seguridad, permisos y deshacer

El harness ejecuta comandos reales, así que la seguridad no depende del modelo:

| Capa | Qué hace |
| :--- | :--- |
| **Herramientas permitidas** | Cada agente solo puede ejecutar sus `allowed_tools`, también cuando el modelo inventa una llamada en texto |
| **Confinamiento de rutas** | Todas las rutas se resuelven dentro del workspace: `../`, rutas absolutas externas y symlinks hacia afuera se rechazan. Escribir en `.git/` está bloqueado. La lectura extra solo se permite en cachés de dependencias (`~/.cargo/registry`, `~/go/pkg/mod`…) |
| **Permisos** | Por defecto los agentes preguntan antes de cada comando (modos en la tabla de abajo). Lo destructivo de verdad (`rm -rf /`, `mkfs`, fork bombs) se bloquea **siempre** |
| **Sin usuario = denegar** | En MCP, en `serve` o en CI sin TTY, lo que requiere aprobación se deniega. En ACP la aprobación llega al IDE con `session/request_permission` |
| **Workspace de confianza** | La config, las skills y la memoria propias de un repo solo se cargan si confías en él (se pregunta una vez y se recuerda, o se usa `--trust-workspace`). Un repo clonado no puede redirigir tu endpoint ni inyectar instrucciones |
| **Checkpoints** | Antes de cada subagente que edita se crea un commit huérfano en `refs/oai/checkpoints/*` que incluye los archivos nuevos y no toca tu rama, tu índice ni tu stash. Se lista con `/checkpoints` y se restaura con `/undo`, `oai undo` o la herramienta `git_rollback` |

**Modos de trabajo**

| Modo | Comandos, scripts y acciones externas | Editar archivos |
| :--- | :--- | :--- |
| `ask` (por defecto) | Pregunta siempre, y marca los riesgosos | Sin preguntar (se deshace con `/undo`) |
| `auto` | Trabaja solo; pregunta lo riesgoso | Sin preguntar |
| `ask_all` | Pregunta siempre | Pregunta |
| `read_only` | No | No |
| `yolo` | Nunca pregunta | Sin preguntar |

En `auto` se considera riesgoso lo que borra en bloque o descarta trabajo de Git, publica o despliega, envía datos fuera, instala paquetes nuevos, toca credenciales o la configuración del sistema, escribe fuera del workspace o ejecuta código ofuscado. También se lee el contenido de los scripts del workspace y de `package.json` antes de lanzarlos. Son patrones, no un sandbox: con repos o encargos de poca confianza usa `ask` o un contenedor. Añade los tuyos en `permissions.ask_commands` y `deny_commands`.

Se elige con `--permissions <modo>` o `permissions.mode`. En la TUI, con `Shift+Tab` o `/permissions <modo>`; al aprobar un comando también puedes pasar a `auto`. Sin nadie que responda (CI, `serve`, MCP) usa `--permissions auto`: solo se deniega lo riesgoso.

---

## 6. Modos de ejecución e integraciones

```mermaid
flowchart LR
    TUI["oai chat"] --> Core
    MCP["oai mcp (stdio)"] --> Core
    ACP["oai acp (stdio)"] --> Core
    Proxy["oai serve (:8090)"] --> Core
    CLI["oai run · oai subagent"] --> Core
    Core["Núcleo: TI Manager + subagentes<br/>runtime · sandbox · checkpoints · bus de eventos"]
```

### 6.1. TUI — `oai chat`
HUD fijo con el plan, el KV usado y la velocidad. `<think>` se colapsa y se expande con `Ctrl+O`. Las aprobaciones de permisos aparecen como tarjetas y Ctrl+C cancela de forma segura.

| Comando | Acción |
| :--- | :--- |
| texto libre | TI Manager |
| `@agente <tarea>` · `/subagent <agente> <tarea>` | subagente directo |
| `/model [id\|manager]` | chat directo con un modelo (con herramientas) o volver al manager |
| `/plan` · `/resume` · `/clear` | plan, reanudar sesión, reiniciar |
| `/checkpoints` · `/undo [ref]` | listar / restaurar checkpoints |
| `/permissions [modo]` | cambiar el modo de permisos |
| `/vision` · `/rag` · `/agents` · `/skills` · `/status` | utilidades |
| `/exit` · `/quit` · Ctrl+D | salir (detiene los procesos `bg_start` lanzados en la sesión) |

### 6.2. ACP — Zed, codecompanion.nvim, avante.nvim
Implementa ACP v1:
* Sesiones: `session/new`, `session/load`, `session/prompt` y `session/cancel`.
* Streaming de pensamiento, tool calls con su estado y ubicación, y plan.
* Permisos vía `session/request_permission`.
* **Modos = agentes**: `ti_manager` o cualquier subagente directo.

```jsonc
// Zed: settings.json
"agent_servers": {
  "Opened-AI": { "command": "oai", "args": ["acp"] }
}
```

### 6.3. MCP — Claude Desktop, Cursor, VS Code, Antigravity
Herramientas: `oai_run_ti_manager`, `oai_delegate_subagent`, `oai_rollback`, `oai_vision_inspect`, `oai_web_rag` y `oai_catalog`. Soporta `notifications/progress` y cancelación.

```json
{ "mcpServers": { "opened-ai": { "command": "oai", "args": ["mcp", "--workspace", "/ruta/proyecto"] } } }
```
> En MCP no hay usuario interactivo: lo que requiere aprobación se deniega. Usa `--yolo` solo si confías en la tarea.

### 6.4. Proxy OpenAI — `oai serve`
Expone `oai-ti-manager` y `oai-<subagente>` como modelos en `/v1/models` y transmite el progreso como `reasoning_content`.
* Por defecto escucha solo en `127.0.0.1`.
* Con `--host 0.0.0.0` exige `serve.api_token` (o `OPENED_AI_SERVE_TOKEN`).
* Sin CORS salvo en `serve.allowed_origins`. Rechaza `Origin` y `Host` ajenos para cortar ataques desde el navegador y el DNS rebinding.

### 6.5. CLI
```bash
oai run "agrega validación al endpoint /login"
oai run --max-minutes 30 "…"   # cierra a tiempo con un informe de lo hecho y lo pendiente
oai subagent qa_tester "corre cargo test y reporta fallos"   # exit code 2 si no hubo avance
oai undo --list && oai undo                                  # deshacer
oai agents                                                   # coste en tokens del prompt de cada agente
oai skills · oai status                                      # skills instaladas · diagnóstico de config y conexión
oai web-rag "<consulta|url>"                                 # búsqueda web / URL a Markdown
oai vision <url|html|imagen> [--viewport mobile] [--prompt …]
oai bench --help                                             # mide qué modelos servidos rinden en este equipo
oai config-dump · oai agent-spec <agente>                    # config efectiva y lo que recibe un agente (JSON)
```

---

## 7. Configuración

La config se busca en este orden:
1. `--config` / `OPENED_AI_CONFIG`, o `--profile <nombre>` / `OPENED_AI_PROFILE` (carga `config.<nombre>.yaml` de tu carpeta de config o de `config/` junto al binario).
2. Si el workspace es de confianza: `.harness/config.yaml`, `config/config.local.yaml` u `opened-ai.yml`.
3. `~/.config/opened-ai/config.yaml` (o `%LOCALAPPDATA%\opened-ai\` en Windows).
4. La plantilla junto al binario.

Las claves desconocidas producen un error claro en lugar de ignorarse en silencio.

Variables de entorno:

| Variable | Uso |
| :--- | :--- |
| `OPENED_AI_CONFIG` | ruta de la config |
| `OPENED_AI_PROFILE` | perfil con nombre (`config.<perfil>.yaml`), igual que `--profile` |
| `OPENED_AI_HOST` · `OPENED_AI_BASE_URL` | URL del servidor (llama-swap / llama-server) |
| `OPENED_AI_API_KEY` | API key del servidor |
| `OPENED_AI_SERVE_TOKEN` | token de `oai serve` |
| `SEARXNG_URL` · `TAVILY_API_KEY` | buscadores opcionales de `web_rag`; sin ellos usa los gratuitos |
| `OPENED_AI_CHROME_NO_SANDBOX=1` | Chrome headless sin sandbox (contenedores) para `vision_inspect` |
| `OPENED_AI_BROWSER` | ruta o nombre del navegador para `vision_inspect` (si no está `vision.browser_path`) |

### Pruebas en navegador y otros servidores MCP

`oai` también es **cliente MCP** (stdio): cualquier servidor declarado en `mcp_servers:` da herramientas a los agentes que lo pidan con `mcp:<nombre>` (o `mcp:<nombre>/<tool>`) en `allowed_tools`. Arranca con el subagente y se cierra con él; si nadie lo usa, no gasta memoria ni tokens.

La config incluye **Playwright** para el agente `e2e_tester`. Necesita Node ≥ 20 y reutiliza tu Chrome, Edge o Chromium. La primera vez `npx` descarga el paquete.

```bash
oai subagent e2e_tester "Prueba el alta de clientes en http://127.0.0.1:8000: caso válido y campo vacío"
```

Solo se exponen las herramientas de `tools:`. Fuera de las de solo lectura piden permiso, salvo con `auto_approve: true`. Si el servidor no arranca, el agente recibe el aviso y debe reportar esa parte como no probada.

### Razonamiento

El modelo razona salvo que un agente tenga `reasoning_budget: 0`. Dentro de una misma tarea se le devuelve su propio razonamiento, con el formato que acepte el servidor, y si no acepta ninguno se omite. Se desactiva con `context_budget.return_reasoning: false`.

### Visión en otros equipos y modelos

La sección `vision:` de `config/config.yaml` documenta todas las opciones. Los casos habituales:

| Situación | Ajuste |
| :--- | :--- |
| Modelo multimodal en el mismo servidor | `vision.model: "<alias con --mmproj>"` |
| Visión en otra máquina o en otro puerto | `vision.base_url` (+ `vision.api_key`) |
| Equipo sin modelo de visión (solo mediciones) | `vision.require_visual_verdict: false` |
| Navegador fuera de las rutas habituales | `vision.browser_path` u `OPENED_AI_BROWSER` |
| Otros dispositivos | `vision.viewports` (p. ej. `phone: { width: 360, height: 780, mobile: true, scale: 3 }`) o `ANCHOxALTO` en la llamada |
| Servidor sin `/props` (vLLM, Ollama, APIs) | nada: se intenta la llamada real y su fallo se reporta como error |

Los nombres antiguos `LLAMA_HARNESS_CONFIG`, `LLAMA_HARNESS_BASE_URL` y `LLAMA_HARNESS_HOST` se siguen aceptando.

```yaml
server:
  base_url: "http://127.0.0.1:8080/v1"   # o OPENED_AI_HOST / --server
  timeout_seconds: 600                   # hasta el primer token (incluye hot-swap)
  stream_idle_timeout_seconds: 180
  max_retries: 3

context_budget:
  max_context_tokens: 32768
  soft_limit_tokens: 24576
  shell_timeout_seconds: 300

permissions:
  mode: ask         # ask | auto | ask_all | read_only | yolo

agents:
  ti_manager:
    model: "qwen38-distill"
    allowed_tools: [delegate_subagent, update_plan, read_file, git_rollback]
    system_prompt: "…"
  semi_sr_dev:
    model: "qwen38-distill"
    reasoning_budget: 0          # desactiva <think> (chat_template_kwargs.enable_thinking=false)
    extra_body: { top_k: 20 }    # parámetros propios del backend
    max_context_tokens: 16384    # opcional: contexto propio del agente (por defecto el global)
    allowed_tools: [read_file, apply_diff, write_file, shell_exec]
```

El presupuesto de contexto real de cada llamada es el menor entre `max_context_tokens` (del agente o
global) y el `n_ctx` que reporta el servidor (`/props`, también en Router Mode con `?model=`), menos
`max_tokens`, los schemas de tools y un margen. Si el servidor aun así reporta desborde, el harness
compacta y reintenta.

### 7.1. Hardware modesto y modelos pequeños (perfil `t480`)

[`config/config.t480.yaml`](config/config.t480.yaml) es un perfil para portátiles sin GPU dedicada con
modelos de 2-4B (por ejemplo un modelo general de ~2B y uno de código de ~3B) servidos por llama-server
en Router Mode:

```bash
llama-server --models-dir ~/models --models-max 2 --jinja -c 16384 --port 8080
oai --profile t480 chat
```

Qué cambia respecto a la config principal: contexto de 16K, timeouts largos para el prefill en CPU,
caché de slots KV desactivada, cuatro agentes (`ti_manager`, `explorer`, `semi_sr_dev`, `qa_tester`),
prompts cortos, thinking desactivado y verificación de Go en las reglas. Ajusta los `model:` a los ids
de `GET /v1/models`.

Pensado para modelos pequeños, el harness además:
- Prioriza los `tool_calls` nativos (usa `--jinja`) y repara JSON típico de modelos pequeños (saltos de
  línea sin escapar, escapes inválidos, comas finales). Si la llamada en texto sigue ilegible, se la
  devuelve al modelo como error de formato para que la reintente, en vez de tomarla como respuesta final.
- En `apply_diff`, acepta `search` con espacios aunque el archivo use tabs (Go) y re-indenta el
  `replace` al estilo del archivo; si no encuentra el bloque, devuelve el fragmento más parecido.
- Tras editar `.go`, corre `gofmt -l -e` si está instalado.
- Con `enable_slot_caching: true`, envía `model` a `/slots` (Router Mode) y, si el backend no lo
  soporta, avisa una vez y sigue sin caché.

**Verificación por proyecto.** Crea `.harness/project.yaml` con:
```yaml
verify_command: "cargo check -q"   # o "go build ./... && go vet ./...", "npm run -s typecheck", "pytest -q", …
```

Ver la plantilla completa y comentada en [`config/config.yaml`](config/config.yaml).

---

## 8. Desarrollo

```bash
cargo test                                   # unitarios + e2e con un servidor LLM simulado (SSE real)
cargo clippy --all-targets -- -D warnings
bash scripts/smoke_protocols.sh target/debug/oai   # handshake MCP/ACP y defensas del proxy
```

**Publicar una versión.** Sube `version` en `Cargo.toml`, haz commit y empuja un tag con el mismo número (`git tag vX.Y.Z && git push origin vX.Y.Z`). El workflow [`release.yml`](.github/workflows/release.yml) compila los binarios y publica la release con `SHA256SUMS`. Los instaladores buscan la release `v<version de Cargo.toml>`.

```text
src/
├── main.rs              # CLI, flags de permisos y confianza
├── config.rs            # carga en capas, defaults, validación estricta
├── skills.rs            # skills lazy (SKILL.md)
├── core/
│   ├── orchestrator.rs  # TI Manager
│   ├── subagent.rs      # subagentes efímeros + compuerta de verificación
│   ├── runtime.rs       # presupuesto de contexto + despacho de tools (compartido)
│   ├── client.rs        # cliente OpenAI/llama.cpp: streaming, reintentos, slots
│   ├── sandbox.rs       # confinamiento de rutas, permisos, confianza
│   ├── checkpoint.rs    # checkpoints Git y rollback
│   ├── source_gate.rs   # nadie escribe sin leer la fuente citada
│   ├── loop_guard.rs    # parser tolerante + anti-bucles
│   └── events.rs        # bus de eventos (TUI/ACP/MCP/proxy) + trazas JSONL
├── interfaces/          # chat_tui, tui_hud, mcp_server, acp_server, openai_proxy
└── tools/               # despachador, fsutil, proc, diagnostics, bg_process, documents, web_rag, vision_cdp, mcp_client
```

### Mejoras previstas

- **Crear y editar documentos** (sin implementar): hoy `oai` lee Word, Excel, PowerPoint y PDF, pero no los escribe. Tampoco reconoce el texto de un PDF escaneado (OCR).
- **`oai update`** (sin implementar): buscar versiones nuevas e instalarlas verificando su SHA-256, con aviso al iniciar e instalación automática opcional. Se compararán también alternativas como winget, Scoop o Homebrew. Mientras tanto, para actualizar: `git pull` y volver a ejecutar el instalador.

---

## Licencia

[MIT](LICENSE) © 2026 axtentz

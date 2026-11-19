#!/usr/bin/env bash
# Pruebas de humo de los protocolos (sin LLM): handshake MCP/ACP y defensas del proxy HTTP.
# Uso: scripts/smoke_protocols.sh [ruta_binario_oai]
set -euo pipefail
BIN="${1:-target/debug/oai}"
TMP="$(mktemp -d)"
# En Git Bash (Windows) el binario nativo necesita rutas estilo C:/...
if command -v cygpath >/dev/null 2>&1; then TMP="$(cygpath -m "$TMP")"; fi
trap 'kill ${SERVE_PID:-} 2>/dev/null || true; rm -rf "$TMP"' EXIT
cat > "$TMP/config.yaml" <<'YAML'
server: { base_url: "http://127.0.0.1:9/v1", enable_slot_caching: false }
context_budget: { trace: false }
agents:
  ti_manager: { model: m, allowed_tools: [delegate_subagent] }
  explorer: { model: m, role: Explorador, allowed_tools: [read_file] }
YAML
fail() { echo "❌ $*"; exit 1; }

echo "── MCP"
MCP_OUT=$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"ping"}' \
  '{"jsonrpc":"2.0","id":4,"method":"nope"}' \
  | "$BIN" --config "$TMP/config.yaml" -w "$TMP" mcp 2>/dev/null)
echo "$MCP_OUT" | grep -q '"protocolVersion":"2025-06-18"' || fail "MCP no negoció la versión"
echo "$MCP_OUT" | grep -q 'oai_run_ti_manager' || fail "MCP tools/list incompleto"
echo "$MCP_OUT" | grep '"id":4' | grep -q -- '-32601' || fail "MCP método desconocido sin -32601"
[ "$(echo "$MCP_OUT" | wc -l)" -eq 4 ] || fail "MCP respondió a una notificación o mezcló logs en stdout"
echo "✅ MCP ok"

echo "── ACP"
ACP_OUT=$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}' \
  "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"$TMP\",\"mcpServers\":[]}}" \
  '{"jsonrpc":"2.0","id":3,"method":"session/set_mode","params":{"sessionId":"oai-1","modeId":"explorer"}}' \
  '{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"nope","prompt":[{"type":"text","text":"x"}]}}' \
  | "$BIN" --config "$TMP/config.yaml" -w "$TMP" acp 2>/dev/null)
echo "$ACP_OUT" | grep -q '"protocolVersion":1' || fail "ACP initialize"
echo "$ACP_OUT" | grep -q '"loadSession":true' || fail "ACP capabilities"
echo "$ACP_OUT" | grep -q '"sessionId":"oai-' || fail "ACP session/new"
echo "$ACP_OUT" | grep -q '"currentModeId":"ti_manager"' || fail "ACP modos"
echo "$ACP_OUT" | grep -q 'current_mode_update' || fail "ACP set_mode"
echo "$ACP_OUT" | grep '"id":4' | grep -q 'Sesión desconocida' || fail "ACP sesión inválida"
echo "✅ ACP ok"

echo "── Proxy HTTP"
"$BIN" --config "$TMP/config.yaml" -w "$TMP" serve --port 18090 2>/dev/null &
SERVE_PID=$!
for _ in $(seq 1 50); do curl -s -o /dev/null http://127.0.0.1:18090/v1/models && break; sleep 0.1; done
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
[ "$(code http://127.0.0.1:18090/v1/models)" = 200 ] || fail "GET /v1/models"
[ "$(code -H 'Origin: https://evil.example' -H 'Content-Type: text/plain' -d '{}' http://127.0.0.1:18090/v1/chat/completions)" = 403 ] || fail "drive-by desde navegador no bloqueado"
[ "$(code -H 'Host: evil.example' http://127.0.0.1:18090/v1/models)" = 403 ] || fail "DNS rebinding (Host) no bloqueado"
[ "$(code -H 'Content-Type: text/plain' -d '{}' http://127.0.0.1:18090/v1/chat/completions)" = 400 ] || fail "Content-Type no validado"
[ "$(code -H 'Content-Type: application/json' -d '{"model":"oai-nope","messages":[{"role":"user","content":"x"}]}' http://127.0.0.1:18090/v1/chat/completions)" = 404 ] || fail "modelo desconocido"
curl -s -D - -o /dev/null http://127.0.0.1:18090/v1/models | grep -qi 'access-control-allow-origin' && fail "CORS abierto por defecto"
kill $SERVE_PID; wait $SERVE_PID 2>/dev/null || true
if "$BIN" --config "$TMP/config.yaml" -w "$TMP" serve --host 0.0.0.0 --port 18091 2>/dev/null; then
  fail "serve en 0.0.0.0 sin token debió rechazarse"
fi
echo "✅ Proxy ok"
echo "Todas las pruebas de humo pasaron."

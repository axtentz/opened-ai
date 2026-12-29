#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/opened-ai"
SERVER_HOST=""
FORCE_CONFIG=0
NON_INTERACTIVE=0
FROM_SOURCE=0
RELEASE_REPO="axtentz/opened-ai"

usage() {
  cat <<'EOF'
Uso: ./install.sh [opciones]

Opciones:
  --server <IP[:PUERTO]>   IP o URL del PC servidor con llama-swap (ej: 192.168.18.10 o 192.168.18.10:8080)
  --bin-dir <RUTA>         Carpeta donde instalar el binario oai (default: ~/.local/bin)
  --config-dir <RUTA>      Carpeta de configuración y skills (default: ~/.config/opened-ai)
  --force-config           Sobrescribir ~/.config/opened-ai/config.yaml si ya existe
  --from-source            Compilar con cargo en vez de descargar el binario precompilado
  -y, --non-interactive    No pedir datos interactivos
  -h, --help               Mostrar esta ayuda
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --server)
      SERVER_HOST="${2:-}"
      shift 2
      ;;
    --bin-dir)
      BIN_DIR="${2:-}"
      shift 2
      ;;
    --config-dir)
      CONFIG_DIR="${2:-}"
      shift 2
      ;;
    --force-config)
      FORCE_CONFIG=1
      shift
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    -y|--non-interactive)
      NON_INTERACTIVE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Opción desconocida: $1" >&2
      usage
      exit 1
      ;;
  esac
done

normalize_server_root() {
  local raw="$1"
  raw="${raw%/}"
  raw="${raw%/v1}"
  if [[ -z "$raw" ]]; then
    echo "http://127.0.0.1:8080"
    return
  fi
  if [[ "$raw" =~ ^https?:// ]]; then
    echo "$raw"
  elif [[ "$raw" == *:* ]]; then
    echo "http://$raw"
  else
    echo "http://$raw:8080"
  fi
}

# Target del binario precompilado (ver .github/workflows/release.yml)
detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64) echo "x86_64-unknown-linux-musl" ;;
        aarch64|arm64) echo "aarch64-unknown-linux-musl" ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        arm64) echo "aarch64-apple-darwin" ;;
        x86_64) echo "x86_64-apple-darwin" ;;
      esac
      ;;
  esac
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# Descarga el binario del release v<version de Cargo.toml>. Devuelve 1 si no hay release para
# esta plataforma (el instalador cae entonces a cargo build).
download_prebuilt() {
  local version target asset base tmp expected actual
  version="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "${REPO_DIR}/Cargo.toml" | head -n 1 | tr -d "\r")"
  target="$(detect_target)"
  if [[ -z "$version" || -z "$target" ]]; then
    return 1
  fi
  if ! command -v curl >/dev/null 2>&1; then
    return 1
  fi
  asset="oai-${target}.tar.gz"
  base="https://github.com/${RELEASE_REPO}/releases/download/v${version}"
  tmp="$(mktemp -d)"
  echo "    Descargando ${base}/${asset}..."
  if ! curl -fsSL "${base}/${asset}" -o "${tmp}/${asset}"; then
    rm -rf "$tmp"
    return 1
  fi
  if curl -fsSL "${base}/SHA256SUMS" -o "${tmp}/SHA256SUMS" 2>/dev/null; then
    expected="$(awk -v a="$asset" '{ f = $2; sub(/^\*/, "", f) } f == a { print $1 }' "${tmp}/SHA256SUMS")"
    actual="$(sha256_of "${tmp}/${asset}")"
    if [[ -n "$expected" && -n "$actual" && "$expected" != "$actual" ]]; then
      echo "Error: el SHA-256 de ${asset} no coincide con SHA256SUMS. Abortando." >&2
      rm -rf "$tmp"
      exit 1
    fi
    [[ -n "$expected" && -n "$actual" ]] || echo "Aviso: no se pudo verificar el SHA-256 de ${asset}." >&2
  else
    echo "Aviso: la release no publica SHA256SUMS; ${asset} se instala sin verificar." >&2
  fi
  mkdir -p "$BIN_DIR"
  if ! tar -xzf "${tmp}/${asset}" -C "$tmp" || ! cp "${tmp}/oai-${target}/oai" "${BIN_DIR}/oai"; then
    rm -rf "$tmp"
    return 1
  fi
  chmod +x "${BIN_DIR}/oai"
  rm -rf "$tmp"
  echo "    Binario precompilado v${version} (${target}) instalado."
}

build_from_source() {
  echo "    Verificando toolchain de Rust (cargo)..."
  if ! command -v cargo >/dev/null 2>&1; then
    if [[ -f "${HOME}/.cargo/env" ]]; then
      # shellcheck disable=SC1091
      source "${HOME}/.cargo/env"
    fi
  fi

  if ! command -v cargo >/dev/null 2>&1; then
    echo "No se encontró 'cargo'. Puedes instalar Rust con:"
    echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
    if [[ "$NON_INTERACTIVE" -eq 0 ]]; then
      read -r -p "¿Quieres instalar Rustup automáticamente ahora? [s/N]: " ans
      if [[ "$ans" =~ ^[sSyY]$ ]]; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
        # shellcheck disable=SC1091
        source "${HOME}/.cargo/env"
      else
        exit 1
      fi
    else
      exit 1
    fi
  fi

  if ! command -v cc >/dev/null 2>&1 && ! command -v gcc >/dev/null 2>&1 && ! command -v clang >/dev/null 2>&1; then
    echo "Aviso: No se detectó compilador C (cc/gcc/clang). Si Cargo falla al compilar dependencias nativas, instala build-essential / base-devel / Xcode CLT."
  fi

  echo "    Compilando opened-ai en modo release..."
  cargo build --release --manifest-path "${REPO_DIR}/Cargo.toml"
  mkdir -p "$BIN_DIR"
  cp "${REPO_DIR}/target/release/oai" "${BIN_DIR}/oai"
  chmod +x "${BIN_DIR}/oai"
}

echo "==> [1/3] Instalando el binario oai en ${BIN_DIR}..."
if [[ "$FROM_SOURCE" -eq 1 ]]; then
  build_from_source
elif ! download_prebuilt; then
  echo "    No hay binario precompilado para esta versión o plataforma; se compila desde el código fuente."
  build_from_source
fi

echo "==> [2/3] Configurando ${CONFIG_DIR} (skills + config.yaml)..."
mkdir -p "${CONFIG_DIR}/skills"
cp -R "${REPO_DIR}/skills/." "${CONFIG_DIR}/skills/"

TARGET_CONFIG="${CONFIG_DIR}/config.yaml"
if [[ ! -f "$TARGET_CONFIG" || "$FORCE_CONFIG" -eq 1 || -n "$SERVER_HOST" ]]; then
  if [[ -z "$SERVER_HOST" && "$NON_INTERACTIVE" -eq 0 ]]; then
    echo ""
    read -r -p "IP/host del PC servidor con llama-swap (Enter para usar 127.0.0.1:8080, ej. 192.168.18.10): " SERVER_HOST
  fi
  SERVER_ROOT="$(normalize_server_root "${SERVER_HOST:-127.0.0.1:8080}")"
  sed "s|http://127.0.0.1:8080|${SERVER_ROOT}|g" "${REPO_DIR}/config/config.yaml" > "$TARGET_CONFIG"
  echo "Configuración escrita en: ${TARGET_CONFIG} -> ${SERVER_ROOT}/v1"
else
  echo "Se conserva configuración existente en: ${TARGET_CONFIG} (usa --force-config o --server para actualizarla)."
fi

# Perfiles con nombre (config.<perfil>.yaml → `oai --profile <perfil>`): se copian si no existen
for PROFILE_SRC in "${REPO_DIR}"/config/config.*.yaml; do
  [[ -f "$PROFILE_SRC" ]] || continue
  # config.local* es la configuración privada de quien desarrolla y tendría prioridad sobre la global
  [[ "$(basename "$PROFILE_SRC")" == config.local* ]] && continue
  PROFILE_DST="${CONFIG_DIR}/$(basename "$PROFILE_SRC")"
  if [[ ! -f "$PROFILE_DST" || "$FORCE_CONFIG" -eq 1 ]]; then
    cp "$PROFILE_SRC" "$PROFILE_DST"
    echo "Perfil instalado: ${PROFILE_DST}"
  fi
done

echo ""
echo "==> [3/3] Instalación completada."
case ":$PATH:" in
  *":${BIN_DIR}:"*) ;;
  *)
    echo "IMPORTANTE: Agrega ${BIN_DIR} a tu PATH (por ejemplo en ~/.bashrc o ~/.zshrc):"
    echo "  export PATH=\"${BIN_DIR}:\$PATH\""
    ;;
esac

echo ""
"${BIN_DIR}/oai" agents || true
echo ""
echo "Comprobando conexión al servidor LLM (${TARGET_CONFIG})..."
"${BIN_DIR}/oai" status || echo "Aviso: No se pudo conectar aún al servidor llama-swap. Verifica que esté corriendo y el puerto 8080 abierto."


#!/usr/bin/env bash
set -euo pipefail

# CloudBridge Mac — macOS 원클릭 초기 설치 및 실행 스크립트
# 기본: Rust (Tauri v2) + Apple Swift 네이티브 파스텔 UI
# 옵션: --setup (마법사 강제 열기), --rebuild (네이티브 재빌드), --python (기존 PySide6 UI 실행)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

echo "=========================================="
echo "  CloudBridge Mac 원클릭 설치 및 실행"
echo "=========================================="

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "❌ 오류: CloudBridge Mac은 macOS 전용 앱입니다."
  exit 1
fi

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

FORCE_SETUP=0
FORCE_REBUILD=0
USE_PYTHON=0
for arg in "$@"; do
  case "$arg" in
    --setup) FORCE_SETUP=1 ;;
    --rebuild) FORCE_REBUILD=1 ;;
    --python) USE_PYTHON=1 ;;
  esac
done

# 1. Homebrew 확인
if ! command -v brew >/dev/null 2>&1; then
  echo "⚠️ Homebrew가 설치되어 있지 않습니다."
  read -r -p "지금 Homebrew를 설치할까요? [y/N]: " install_brew
  if [[ "$install_brew" =~ ^[Yy]$ ]]; then
    /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
    if [[ -x "/opt/homebrew/bin/brew" ]]; then
      eval "$(/opt/homebrew/bin/brew shellenv)"
    elif [[ -x "/usr/local/bin/brew" ]]; then
      eval "$(/usr/local/bin/brew shellenv)"
    fi
  else
    echo "ℹ️ Homebrew 설치 후 다시 실행해 주세요: https://brew.sh"
    exit 1
  fi
fi

# 2. rclone 확인 및 자동 설치
if ! command -v rclone >/dev/null 2>&1; then
  echo "📦 rclone이 없어 Homebrew로 설치합니다..."
  brew install rclone
else
  echo "✅ rclone 확인됨: $(command -v rclone) ($(rclone version | head -n 1))"
fi

# 3. 초기 Rclone 설정 여부 확인
RCLONE_CONF_PATH="$(rclone config file 2>/dev/null | tail -n 1 || true)"
RCLONE_REMOTES="$(rclone listremotes 2>/dev/null || true)"
NEED_SETUP=0
if [[ "$FORCE_SETUP" -eq 1 ]] || [[ -z "$RCLONE_REMOTES" ]] || [[ ! -s "$RCLONE_CONF_PATH" ]]; then
  NEED_SETUP=1
fi

# 레거시 Python UI 실행 모드 (--python)
if [[ "$USE_PYTHON" -eq 1 ]]; then
  pick_python() {
    local candidates=("/opt/homebrew/bin/python3" "/usr/local/bin/python3" "$(command -v python3 2>/dev/null || true)")
    for py in "${candidates[@]}"; do
      if [[ -n "$py" && -x "$py" ]]; then
        if "$py" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 9) else 1)' 2>/dev/null; then
          echo "$py"
          return 0
        fi
      fi
    done
    return 1
  }
  PYTHON_BIN="$(pick_python || true)"
  if [[ -z "$PYTHON_BIN" ]]; then
    brew install python
    PYTHON_BIN="$(pick_python || true)"
  fi
  if [[ ! -x "$SCRIPT_DIR/.venv/bin/python" ]]; then
    "$PYTHON_BIN" -m venv "$SCRIPT_DIR/.venv"
  fi
  "$SCRIPT_DIR/.venv/bin/pip" install --quiet --upgrade pip
  "$SCRIPT_DIR/.venv/bin/pip" install -r "$SCRIPT_DIR/requirements.txt"
  if [[ "$NEED_SETUP" -eq 1 ]]; then
    exec "$SCRIPT_DIR/.venv/bin/python" "$SCRIPT_DIR/app.py" --setup
  else
    exec "$SCRIPT_DIR/.venv/bin/python" "$SCRIPT_DIR/app.py"
  fi
fi

# 4. Apple Swift 로컬 브리지 컴파일
BRIDGE_BIN="$SCRIPT_DIR/src-tauri/bin/cb-macos-bridge"
if [[ "$FORCE_REBUILD" -eq 1 ]] || [[ ! -x "$BRIDGE_BIN" ]] || [[ "$SCRIPT_DIR/swift-bridge/cb_macos_bridge.swift" -nt "$BRIDGE_BIN" ]]; then
  echo "🍎 Apple Swift macOS 로컬 브리지(cb-macos-bridge)를 컴파일합니다..."
  mkdir -p "$SCRIPT_DIR/src-tauri/bin"
  /usr/bin/swiftc -O "$SCRIPT_DIR/swift-bridge/cb_macos_bridge.swift" -o "$BRIDGE_BIN"
else
  echo "✅ Swift 로컬 브리지 확인됨: $BRIDGE_BIN"
fi

# 5. Rust 툴체인 확인 및 설치
if ! command -v cargo >/dev/null 2>&1; then
  echo "🦀 Rust가 없어 Homebrew로 설치합니다..."
  brew install rust
else
  echo "✅ Rust 확인됨: $(rustc --version)"
fi

# 6. Rust + Tauri v2 네이티브 앱 빌드
APP_BIN="$SCRIPT_DIR/src-tauri/target/release/cloudbridge-mac"
if [[ "$FORCE_REBUILD" -eq 1 ]] || [[ ! -x "$APP_BIN" ]]; then
  echo "🦀 CloudBridge Mac (Rust + Tauri v2) 네이티브 앱을 빌드합니다..."
  cargo build --release --manifest-path "$SCRIPT_DIR/src-tauri/Cargo.toml"
else
  echo "✅ 네이티브 바이너리 확인됨: $APP_BIN"
fi

echo ""
if [[ "$NEED_SETUP" -eq 1 ]]; then
  echo "🧭 초기 Rclone 설정이 필요하여 [클라우드 연결 마법사]와 함께 앱을 실행합니다..."
  exec "$APP_BIN" --setup
else
  echo "🚀 CloudBridge Mac (Rust + Swift + Tauri v2)을 실행합니다..."
  exec "$APP_BIN"
fi

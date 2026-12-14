#!/usr/bin/env bash
set -euo pipefail

REPO="${MOASIS_UPDATE_REPO:-delight0517-art/moasis-cli}"
BIN_DIR="${MOASIS_BIN_DIR:-$HOME/.local/bin}"
DATA_DIR="${MOASIS_DATA_DIR:-$HOME/.local/share/moasis}"
TARGET_VERSION="latest"
FROM_SOURCE=0
AUTO_UPDATE_MODE="ask"
SKIP_MCP=0
SKIP_PATH=0
SKIP_POLICIES=0
ASSUME_YES=0
CLIENTS="auto"

usage() {
  cat <<'EOF'
M-Oasis MCP (moasis-cli) Installer

Usage:
  install.sh [options]

Options:
  --prefix <dir>       Install binaries into <dir> (default: ~/.local/bin)
  --version <tag>      Install a specific GitHub release tag (default: latest)
  --from-source        Build from local checkout or clone and build via cargo
  --auto-update        Enable daily background auto-update (macOS LaunchAgent)
  --no-auto-update     Skip background auto-update setup
  --clients <list>     Comma-separated MCP clients: auto,antigravity,codex,claude
  --skip-mcp           Do not modify MCP client config files
  --skip-path          Do not modify shell rc files for PATH
  --skip-policies      Do not install built-in AI light-session/slice-chain policies
  -y, --yes            Non-interactive mode (accept defaults)
  -h, --help           Show this help message
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      BIN_DIR="$2"
      shift 2
      ;;
    --version)
      TARGET_VERSION="$2"
      shift 2
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    --auto-update)
      AUTO_UPDATE_MODE="on"
      shift
      ;;
    --no-auto-update)
      AUTO_UPDATE_MODE="off"
      shift
      ;;
    --clients)
      CLIENTS="$2"
      shift 2
      ;;
    --skip-mcp)
      SKIP_MCP=1
      shift
      ;;
    --skip-path)
      SKIP_PATH=1
      shift
      ;;
    --skip-policies)
      SKIP_POLICIES=1
      shift
      ;;
    -y|--yes)
      ASSUME_YES=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

BOLD='\033[1m'
GREEN='\033[0;32m'
BLUE='\033[0;34m'
YELLOW='\033[0;33m'
RED='\033[0;31m'
NC='\033[0m'

info()  { echo -e "${BLUE}==>${NC} $*"; }
ok()    { echo -e "${GREEN}✓${NC} $*"; }
warn()  { echo -e "${YELLOW}!${NC} $*"; }
fail()  { echo -e "${RED}✗${NC} $*" >&2; exit 1; }

detect_target_triple() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os:$arch" in
    Darwin:arm64|Darwin:aarch64) echo "aarch64-apple-darwin" ;;
    Darwin:x86_64)               echo "x86_64-apple-darwin" ;;
    Linux:x86_64|Linux:amd64)    echo "x86_64-unknown-linux-gnu" ;;
    Linux:aarch64|Linux:arm64)   echo "aarch64-unknown-linux-gnu" ;;
    *)                           echo "unsupported" ;;
  esac
}

verify_sha256() {
  local file="$1"
  local expected="$2"
  local actual=""
  if command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | awk '{print tolower($1)}')"
  elif command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print tolower($1)}')"
  else
    warn "Neither shasum nor sha256sum found; skipping checksum check."
    return 0
  fi
  if [ "$actual" != "$(echo "$expected" | tr '[:upper:]' '[:lower:]')" ]; then
    fail "SHA-256 mismatch for $(basename "$file"): expected $expected, got $actual"
  fi
  ok "Verified SHA-256 checksum ($actual)"
}

SCRIPT_PATH="${BASH_SOURCE[0]:-}"
SCRIPT_DIR=""
if [ -n "$SCRIPT_PATH" ] && [ -f "$SCRIPT_PATH" ]; then
  SCRIPT_DIR="$(cd "$(dirname "$SCRIPT_PATH")" && pwd)"
fi

LOCAL_REPO_DIR=""
if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/Cargo.toml" ] && grep -q 'name = "moasis-cli"' "$SCRIPT_DIR/Cargo.toml"; then
  LOCAL_REPO_DIR="$SCRIPT_DIR"
fi

TARGET_TRIPLE="$(detect_target_triple)"
TMP_DIR="$(mktemp -d)"
cleanup() { rm -rf "$TMP_DIR"; }
trap cleanup EXIT

STAGED_BIN=""

download_release_binary() {
  [ "$TARGET_TRIPLE" != "unsupported" ] || return 1
  command -v curl >/dev/null 2>&1 || return 1

  local api_url
  if [ "$TARGET_VERSION" = "latest" ]; then
    api_url="https://api.github.com/repos/$REPO/releases/latest"
  else
    api_url="https://api.github.com/repos/$REPO/releases/tags/$TARGET_VERSION"
  fi

  local release_json="$TMP_DIR/release.json"
  if ! curl -fsSL -H "Accept: application/vnd.github+json" -H "User-Agent: moasis-cli-installer" "$api_url" -o "$release_json" 2>/dev/null; then
    return 1
  fi

  local parsed
  parsed="$(python3 - "$release_json" "$TARGET_TRIPLE" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
triple = sys.argv[2]
suffix = f"-{triple}.tar.gz"
tag = data.get("tag_name", "")
asset_url = ""
asset_name = ""
csum_url = ""
for a in data.get("assets", []):
    name = a.get("name", "")
    url = a.get("browser_download_url", "")
    if name.endswith(suffix):
        asset_url = url
        asset_name = name
    elif name in ("checksums.txt", "SHA256SUMS") or name.endswith(".sha256"):
        csum_url = url
print(tag)
print(asset_url)
print(asset_name)
print(csum_url)
PY
)"
  local tag asset_url asset_name csum_url
  tag="$(printf '%s\n' "$parsed" | sed -n '1p')"
  asset_url="$(printf '%s\n' "$parsed" | sed -n '2p')"
  asset_name="$(printf '%s\n' "$parsed" | sed -n '3p')"
  csum_url="$(printf '%s\n' "$parsed" | sed -n '4p')"

  [ -n "$asset_url" ] || return 1

  info "Downloading prebuilt moasis-cli $tag ($TARGET_TRIPLE)..."
  local archive="$TMP_DIR/$asset_name"
  curl -fsSL -H "User-Agent: moasis-cli-installer" "$asset_url" -o "$archive"

  if [ -n "$csum_url" ]; then
    local csum_file="$TMP_DIR/checksums.txt"
    if curl -fsSL "$csum_url" -o "$csum_file" 2>/dev/null; then
      local expected_hash
      expected_hash="$(awk -v fname="$asset_name" '{gsub(/^\*/, "", $2); if ($2 == fname || $2 ~ ("/" fname "$")) {print $1; exit}}' "$csum_file")"
      if [ -n "$expected_hash" ]; then
        verify_sha256 "$archive" "$expected_hash"
      fi
    fi
  fi

  local extract_dir="$TMP_DIR/extract"
  mkdir -p "$extract_dir"
  tar -xzf "$archive" -C "$extract_dir"
  local found
  found="$(find "$extract_dir" -type f \( -name "moasis" -o -name "moasis-cli" \) | head -n 1 || true)"
  [ -n "$found" ] || return 1
  STAGED_BIN="$found"
  ok "Downloaded release binary $tag"
  return 0
}

build_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
      export PATH="$HOME/.cargo/bin:$PATH"
    else
      fail "Rust 'cargo' is required to build from source. Install Rust via https://rustup.rs and re-run."
    fi
  fi

  local src_dir="$LOCAL_REPO_DIR"
  if [ -z "$src_dir" ]; then
    command -v git >/dev/null 2>&1 || fail "'git' is required to clone $REPO."
    src_dir="$DATA_DIR/src"
    mkdir -p "$(dirname "$src_dir")"
    if [ -d "$src_dir/.git" ]; then
      info "Updating source checkout at $src_dir..."
      git -C "$src_dir" pull --ff-only
    else
      info "Cloning https://github.com/$REPO.git -> $src_dir..."
      git clone --depth 1 "https://github.com/$REPO.git" "$src_dir"
    fi
    if [ "$TARGET_VERSION" != "latest" ]; then
      git -C "$src_dir" fetch --tags --depth 1 origin "$TARGET_VERSION" 2>/dev/null || true
      git -C "$src_dir" checkout "$TARGET_VERSION"
    fi
  else
    info "Building from local checkout at $src_dir..."
  fi

  (cd "$src_dir" && cargo build --release)
  local built="$src_dir/target/release/moasis-cli"
  [ -f "$built" ] || fail "Build completed but binary not found at $built"
  STAGED_BIN="$built"
  ok "Built release binary from source"
}

echo -e "${BOLD}==========================================${NC}"
echo -e "${BOLD}   M-Oasis MCP (moasis-cli) Installer     ${NC}"
echo -e "${BOLD}==========================================${NC}"
echo ""

if [ "$FROM_SOURCE" -eq 1 ]; then
  build_from_source
elif [ -n "$LOCAL_REPO_DIR" ] && [ "$TARGET_VERSION" = "latest" ]; then
  build_from_source
else
  if ! download_release_binary; then
    warn "No prebuilt release binary found for $TARGET_TRIPLE; falling back to source build."
    build_from_source
  fi
fi

mkdir -p "$BIN_DIR" "$DATA_DIR"
TARGET_BIN="$BIN_DIR/moasis"
COMPAT_LINK="$BIN_DIR/moasis-cli"

if [ -L "$TARGET_BIN" ] || [ -f "$TARGET_BIN" ]; then
  rm -f "$TARGET_BIN"
fi
cp "$STAGED_BIN" "$TARGET_BIN"
chmod 755 "$TARGET_BIN"
ln -sf "moasis" "$COMPAT_LINK"
if command -v xattr >/dev/null 2>&1; then
  xattr -d com.apple.quarantine "$TARGET_BIN" 2>/dev/null || true
fi
ok "Installed binary -> $TARGET_BIN (symlink: $COMPAT_LINK)"

if [ "$SKIP_PATH" -eq 0 ]; then
  case ":$PATH:" in
    *":$BIN_DIR:"*)
      ok "$BIN_DIR is already on PATH"
      ;;
    *)
      for rc in "$HOME/.zshrc" "$HOME/.bashrc"; do
        if [ -f "$rc" ] || [ "$(basename "${SHELL:-zsh}")" = "${rc#$HOME/.}" ]; then
          if ! grep -q "# >>> moasis-cli >>>" "$rc" 2>/dev/null; then
            {
              echo ""
              echo "# >>> moasis-cli >>>"
              echo "export PATH=\"$BIN_DIR:\$PATH\""
              echo "# <<< moasis-cli <<<"
            } >> "$rc"
            ok "Added $BIN_DIR to PATH in $rc"
          fi
        fi
      done
      export PATH="$BIN_DIR:$PATH"
      ;;
  esac
fi

if [ "$SKIP_MCP" -eq 0 ]; then
  info "Registering M-Oasis MCP server in detected AI clients..."
  python3 - "$TARGET_BIN" "$CLIENTS" "$DATA_DIR" <<'PY'
import json
import os
import pathlib
import re
import sys

bin_path = sys.argv[1]
clients_arg = sys.argv[2].lower()
data_dir = pathlib.Path(sys.argv[3])
home = pathlib.Path.home()

want_all = clients_arg == "auto"
wanted = set(c.strip() for c in clients_arg.split(",") if c.strip())

registered = []

def upsert_json_mcp(path: pathlib.Path, label: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists():
        raw = path.read_text(encoding="utf-8").strip()
        data = json.loads(raw) if raw else {}
    else:
        data = {}
    if not isinstance(data, dict):
        data = {}
    servers = data.setdefault("mcpServers", {})
    if not isinstance(servers, dict):
        servers = {}
        data["mcpServers"] = servers
    servers["moasis"] = {
        "command": bin_path,
        "args": ["mcp"],
        "disabled": False,
    }
    path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    registered.append({"client": label, "path": str(path)})
    print(f"  ✓ Registered {label}: {path}")

# 1. Antigravity
antigravity_targets = [
    home / ".gemini" / "config" / "mcp_config.json",
    home / ".gemini" / "antigravity" / "mcp_config.json",
]
if want_all or "antigravity" in wanted:
    any_ag_exists = any(p.parent.exists() or p.exists() for p in antigravity_targets)
    if any_ag_exists or "antigravity" in wanted:
        for p in antigravity_targets:
            if p.exists() or p.parent.exists() or p == antigravity_targets[0]:
                upsert_json_mcp(p, "Antigravity")
    else:
        # Default fallback so first-time Antigravity users still get config ready
        upsert_json_mcp(antigravity_targets[0], "Antigravity")

# 2. Codex CLI (~/.codex/config.toml)
codex_toml = home / ".codex" / "config.toml"
if (want_all and codex_toml.parent.exists()) or ("codex" in wanted):
    codex_toml.parent.mkdir(parents=True, exist_ok=True)
    text = codex_toml.read_text(encoding="utf-8") if codex_toml.exists() else ""
    new_section = f'[mcp_servers.moasis]\ncommand = "{bin_path}"\nargs = ["mcp"]\n'
    pattern = re.compile(r'(?ms)^\[mcp_servers\.moasis\]\n.*?(?=^\[|\Z)')
    if pattern.search(text):
        updated = pattern.sub(new_section + "\n", text, count=1)
    else:
        sep = "\n\n" if text and not text.endswith("\n\n") else ("\n" if text and not text.endswith("\n") else "")
        updated = text + sep + new_section
    codex_toml.write_text(updated, encoding="utf-8")
    registered.append({"client": "Codex", "path": str(codex_toml)})
    print(f"  ✓ Registered Codex: {codex_toml}")

# 3. Claude Code / Claude Desktop (if present or explicitly requested)
claude_targets = [
    ("Claude Code", home / ".claude.json"),
    ("Claude Desktop", home / "Library" / "Application Support" / "Claude" / "claude_desktop_config.json"),
]
for label, p in claude_targets:
    if p.exists() or ("claude" in wanted and label == "Claude Code"):
        upsert_json_mcp(p, label)

manifest = {
    "bin_path": bin_path,
    "compat_symlink": str(pathlib.Path(bin_path).parent / "moasis-cli"),
    "registered_clients": registered,
}
(data_dir / "install-manifest.json").write_text(
    json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
    encoding="utf-8",
)
PY
fi

if [ "$(uname -s)" = "Darwin" ]; then
  if [ "$AUTO_UPDATE_MODE" = "ask" ]; then
    if [ "$ASSUME_YES" -eq 1 ]; then
      AUTO_UPDATE_MODE="on"
    elif [ -r /dev/tty ]; then
      read -r -p "Enable daily background auto-update via launchd? [Y/n] " REPLY </dev/tty || REPLY="y"
      if [[ "${REPLY:-y}" =~ ^[Nn]$ ]]; then
        AUTO_UPDATE_MODE="off"
      else
        AUTO_UPDATE_MODE="on"
      fi
    else
      AUTO_UPDATE_MODE="off"
    fi
  fi

  if [ "$AUTO_UPDATE_MODE" = "on" ]; then
    info "Enabling daily auto-update LaunchAgent..."
    "$TARGET_BIN" update --auto on
    ok "Auto-update enabled"
  fi
fi

if [ "$SKIP_POLICIES" -eq 0 ] && { [ -d "$HOME/.gemini" ] || [ -d "$HOME/.codex" ]; }; then
  info "Applying M-Oasis AI light-session & slice-chain policies..."
  if "$TARGET_BIN" policies install >/dev/null 2>&1; then
    ok "Applied built-in AI policies (auto-slice-chain, moasis-light-session)"
  else
    warn "Policy install skipped (run 'moasis policies install' manually if needed)"
  fi
fi

info "Running verification checks..."
VER_OUT="$("$TARGET_BIN" --version)"
ok "CLI check: $VER_OUT"

MCP_OUT="$(printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n' | "$TARGET_BIN" mcp)"
if echo "$MCP_OUT" | grep -q '"serverInfo"' && echo "$MCP_OUT" | grep -q 'moasis_release_resume' && echo "$MCP_OUT" | grep -q 'moasis_session_handoff'; then
  ok "MCP stdio handshake & tools/list verified"
else
  fail "MCP smoke verification failed: $MCP_OUT"
fi

echo ""
echo -e "${GREEN}${BOLD}M-Oasis MCP installation complete!${NC}"
echo "  Binary:      $TARGET_BIN"
echo "  Update:      moasis update (or moasis update --check)"
echo "  Uninstall:   curl -fsSL https://raw.githubusercontent.com/$REPO/main/uninstall.sh | bash"
echo "  Next step:   Restart Antigravity / Codex to reload the 'moasis' MCP server."

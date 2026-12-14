#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${MOASIS_BIN_DIR:-$HOME/.local/bin}"
DATA_DIR="${MOASIS_DATA_DIR:-$HOME/.local/share/moasis}"
PURGE=0
ASSUME_YES=0

usage() {
  cat <<'EOF'
M-Oasis MCP (moasis-cli) Uninstaller

Usage:
  uninstall.sh [options]

Options:
  --prefix <dir>   Binary install directory (default: ~/.local/bin)
  --purge          Also delete saved release jobs, Q&A, assets, journal, and resume LaunchAgents
  -y, --yes        Non-interactive mode
  -h, --help       Show this help message
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      BIN_DIR="$2"
      shift 2
      ;;
    --purge)
      PURGE=1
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
NC='\033[0m'

info() { echo -e "${BLUE}==>${NC} $*"; }
ok()   { echo -e "${GREEN}✓${NC} $*"; }
warn() { echo -e "${YELLOW}!${NC} $*"; }

echo -e "${BOLD}==========================================${NC}"
echo -e "${BOLD}   M-Oasis MCP (moasis-cli) Uninstaller   ${NC}"
echo -e "${BOLD}==========================================${NC}"
echo ""

if [ "$ASSUME_YES" -eq 0 ] && [ -r /dev/tty ]; then
  read -r -p "Remove moasis-cli binaries and unregister MCP configs? [y/N] " CONFIRM </dev/tty || CONFIRM="n"
  if [[ ! "${CONFIRM:-n}" =~ ^[Yy]$ ]]; then
    echo "Uninstall cancelled."
    exit 0
  fi
fi

# 1. Stop & remove auto-update LaunchAgent (macOS)
if [ "$(uname -s)" = "Darwin" ]; then
  UID_NUM="$(id -u)"
  AUTO_PLIST="$HOME/Library/LaunchAgents/com.moasis.autoupdate.plist"
  if [ -f "$AUTO_PLIST" ]; then
    info "Disabling auto-update LaunchAgent..."
    launchctl bootout "gui/$UID_NUM" "$AUTO_PLIST" 2>/dev/null || true
    rm -f "$AUTO_PLIST"
    ok "Removed $AUTO_PLIST"
  fi
fi

# 2. Unregister M-Oasis from AI client MCP configs
info "Removing M-Oasis MCP entries from client configs..."
python3 - <<'PY'
import json
import pathlib
import re

home = pathlib.Path.home()

json_targets = [
    home / ".gemini" / "config" / "mcp_config.json",
    home / ".gemini" / "antigravity" / "mcp_config.json",
    home / ".claude.json",
    home / "Library" / "Application Support" / "Claude" / "claude_desktop_config.json",
]

for path in json_targets:
    if not path.is_file():
        continue
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        continue
    servers = data.get("mcpServers")
    if isinstance(servers, dict) and "moasis" in servers:
        del servers["moasis"]
        path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print(f"  ✓ Removed 'moasis' from {path}")

codex_toml = home / ".codex" / "config.toml"
if codex_toml.is_file():
    text = codex_toml.read_text(encoding="utf-8")
    pattern = re.compile(r'(?ms)\n?^\[mcp_servers\.moasis\]\n.*?(?=^\[|\Z)')
    if pattern.search(text):
        updated = pattern.sub("", text).rstrip() + "\n"
        codex_toml.write_text(updated, encoding="utf-8")
        print(f"  ✓ Removed [mcp_servers.moasis] from {codex_toml}")
PY

# 3. Remove binaries
for f in "$BIN_DIR/moasis" "$BIN_DIR/moasis-cli" "$BIN_DIR/moasis.bak"; do
  if [ -e "$f" ] || [ -L "$f" ]; then
    rm -f "$f"
    ok "Removed $f"
  fi
done

# 4. Clean PATH block from shell rc files
for rc in "$HOME/.zshrc" "$HOME/.bashrc"; do
  if [ -f "$rc" ] && grep -q "# >>> moasis-cli >>>" "$rc" 2>/dev/null; then
    python3 - "$rc" <<'PY'
import pathlib, re, sys
p = pathlib.Path(sys.argv[1])
text = p.read_text(encoding="utf-8")
cleaned = re.sub(r'\n?# >>> moasis-cli >>>\n.*?\n# <<< moasis-cli <<<\n?', '\n', text, flags=re.S)
p.write_text(cleaned.lstrip('\n'), encoding="utf-8")
PY
    ok "Removed PATH entry from $rc"
  fi
done

# 5. Optional state purge
if [ "$PURGE" -eq 0 ] && [ "$ASSUME_YES" -eq 0 ] && [ -r /dev/tty ]; then
  read -r -p "Also delete saved M-Oasis data ($DATA_DIR, ~/.moasis, resume schedules)? [y/N] " PURGE_REPLY </dev/tty || PURGE_REPLY="n"
  if [[ "${PURGE_REPLY:-n}" =~ ^[Yy]$ ]]; then
    PURGE=1
  fi
fi

if [ "$PURGE" -eq 1 ]; then
  if [ "$(uname -s)" = "Darwin" ]; then
    UID_NUM="$(id -u)"
    for plist in "$HOME"/Library/LaunchAgents/com.moasis.release.resume.*.plist; do
      [ -f "$plist" ] || continue
      launchctl bootout "gui/$UID_NUM" "$plist" 2>/dev/null || true
      rm -f "$plist"
      ok "Removed scheduled resume agent $plist"
    done
  fi
  for dir in "$DATA_DIR" "$HOME/.moasis"; do
    if [ -d "$dir" ]; then
      rm -rf "$dir"
      ok "Removed $dir"
    fi
  done
  if [ -f "$HOME/.mac-windows-handoff/moasis-handoff.json" ]; then
    rm -f "$HOME/.mac-windows-handoff/moasis-handoff.json"
    ok "Removed ~/.mac-windows-handoff/moasis-handoff.json"
  fi
else
  warn "Preserved saved data at $DATA_DIR (use --purge to remove)."
fi

echo ""
echo -e "${GREEN}${BOLD}M-Oasis MCP uninstall complete.${NC}"

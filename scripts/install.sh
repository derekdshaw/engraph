#!/usr/bin/env bash
set -euo pipefail

# Engraph installer for macOS and Linux.
# Resolves the `engraph` binary relative to this script's directory (matches
# the layout of the release archive), installs it under a per-user prefix,
# and wires Claude Code hooks into settings.json, Codex SessionStart/Stop
# hooks into hooks.json, and, when Pi is present, the Pi extension.

BINARY="engraph"
CLAUDE_DIR="$HOME/.claude"
SETTINGS_FILE="$CLAUDE_DIR/settings.json"
CODEX_DIR="${CODEX_HOME:-$HOME/.codex}"
CODEX_HOOKS_FILE="$CODEX_DIR/hooks.json"
PI_DIR="${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}"
PI_DIR="${PI_DIR/#\~/$HOME}"
PI_MODE="auto"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
CYAN='\033[0;36m'
BOLD='\033[1m'
RESET='\033[0m'

info()  { printf "${CYAN}${BOLD}==> ${RESET}${BOLD}%s${RESET}\n" "$*"; }
ok()    { printf "${GREEN}${BOLD} OK ${RESET}%s\n" "$*"; }
warn()  { printf "${YELLOW}${BOLD}WARN${RESET} %s\n" "$*"; }
err()   { printf "${RED}${BOLD}ERR ${RESET}%s\n" "$*"; exit 1; }

usage() {
    cat <<'EOF'
Usage: install.sh [--pi | --no-pi]

  --pi      Install the Pi extension even if Pi is not detected
  --no-pi   Do not install the Pi extension (an installed one is left alone)

By default the Pi extension is installed when ~/.pi/agent (or
$PI_CODING_AGENT_DIR) exists or `pi` is on PATH.
EOF
}

for arg in "$@"; do
    case "$arg" in
        --pi) PI_MODE="on" ;;
        --no-pi) PI_MODE="off" ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; err "Unknown option: $arg" ;;
    esac
done

# Resolve the directory containing this script (handles symlinks).
script_dir() {
    local src="${BASH_SOURCE[0]}"
    while [ -h "$src" ]; do
        local dir
        dir="$(cd -P "$(dirname "$src")" && pwd)"
        src="$(readlink "$src")"
        [[ "$src" != /* ]] && src="$dir/$src"
    done
    cd -P "$(dirname "$src")" && pwd
}

SCRIPT_DIR="$(script_dir)"

info "Engraph installer"
echo ""

# --- Locate binary ---
# Primary: same directory as this script (release archive layout).
# Fallback: ./target/release relative to the repo root, for running from a
# source checkout without first untarring.
BIN_PATH=""
if [ -x "$SCRIPT_DIR/$BINARY" ]; then
    BIN_PATH="$SCRIPT_DIR/$BINARY"
elif [ -x "$SCRIPT_DIR/../target/release/$BINARY" ]; then
    BIN_PATH="$SCRIPT_DIR/../target/release/$BINARY"
fi

if [ -z "$BIN_PATH" ]; then
    echo "Could not find $BINARY next to this script ($SCRIPT_DIR)."
    echo "Either run this script from inside an extracted release archive,"
    echo "or build first with: cargo build --release"
    echo ""
    read -rp "Enter the path to the engraph binary: " user_path
    user_path="${user_path/#\~/$HOME}"
    if [ -x "$user_path" ]; then
        BIN_PATH="$user_path"
    else
        err "Binary not executable at '$user_path'."
    fi
fi

ok "Found binary at $BIN_PATH"

# --- Check existing settings ---
# The hooks are merged into these files. Stop before the first change when one
# cannot be read: a merge into an empty object would discard the user's settings.

if ! command -v python3 &>/dev/null && ! command -v python &>/dev/null; then
    err "python3 or python is required for JSON merging. Install Python and retry."
fi

PYTHON=$(command -v python3 2>/dev/null || command -v python 2>/dev/null)

"$PYTHON" - "$SETTINGS_FILE" "$CODEX_HOOKS_FILE" <<'PYEOF' || err "Nothing was installed or changed. Fix the file above and run the installer again."
import json, os, sys

failed = False
for path in sys.argv[1:]:
    if not os.path.exists(path):
        continue
    try:
        with open(path, encoding="utf-8-sig") as f:
            text = f.read()
        settings = json.loads(text) if text.strip() else {}
        if not isinstance(settings, dict):
            raise ValueError("expected a JSON object")
        hooks = settings.get("hooks", {})
        if not isinstance(hooks, dict) or not all(
            isinstance(entries, list) and all(isinstance(e, dict) for e in entries)
            for entries in hooks.values()
        ):
            raise ValueError('"hooks" must be an object of lists of objects')
    except (OSError, ValueError) as e:
        print(f"Cannot use {path}: {e}")
        failed = True
sys.exit(1 if failed else 0)
PYEOF

# --- Determine install location ---

if [ "$(uname)" = "Darwin" ]; then
    INSTALL_DIR="/usr/local/bin"
    if [ ! -w "$INSTALL_DIR" ]; then
        INSTALL_DIR="$HOME/.local/bin"
    fi
else
    INSTALL_DIR="$HOME/.local/bin"
fi

echo ""
read -rp "Install $BINARY to [$INSTALL_DIR]: " custom_dir
if [ -n "$custom_dir" ]; then
    INSTALL_DIR="${custom_dir/#\~/$HOME}"
fi

mkdir -p "$INSTALL_DIR"

# --- Copy binary ---

info "Installing $BINARY to $INSTALL_DIR"

# Delete-then-copy, NOT cp-overwrite. Overwriting a running binary in place
# mutates the same inode that long-lived Claude sessions may have mmap'd;
# macOS's AMFI later revalidates code pages against the on-disk hash, fails,
# and SIGKILLs those processes. Unlinking first creates a fresh inode for
# the new binary while the old inode (held by existing mmaps) lives on.
DEST="$INSTALL_DIR/$BINARY"
rm -f "$DEST"
cp "$BIN_PATH" "$DEST"
chmod +x "$DEST"
ok "$BINARY"

# Check if install dir is on PATH
if ! echo "$PATH" | tr ':' '\n' | grep -qx "$INSTALL_DIR"; then
    warn "$INSTALL_DIR is not on your PATH"
    echo "  Add to your shell profile:"
    echo "    export PATH=\"$INSTALL_DIR:\$PATH\""
    echo ""
fi

ENGRAPH="$INSTALL_DIR/$BINARY"

# --- Configure Claude Code settings.json ---

info "Configuring Claude Code hooks"

mkdir -p "$CLAUDE_DIR"

"$PYTHON" - "$SETTINGS_FILE" "$ENGRAPH" <<'PYEOF'
import json, os, sys

settings_path, engraph = sys.argv[1], sys.argv[2]

settings = {}
if os.path.exists(settings_path):
    with open(settings_path, encoding="utf-8-sig") as f:
        text = f.read()
    # A malformed file stops the installer here too, with the file as it was.
    settings = json.loads(text) if text.strip() else {}

# The hooks engraph implements today.
hooks_config = {
    "SessionStart": [{
        "matcher": "",
        "hooks": [{"type": "command", "command": f"{engraph} hook session-start"}],
    }],
    "PreToolUse": [
        {
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": f"{engraph} hook pre-bash"}],
        },
        {
            "matcher": "Grep",
            "hooks": [{"type": "command", "command": f"{engraph} hook pre-grep"}],
        },
    ],
    "PostToolUse": [
        {
            "matcher": "Read",
            "hooks": [{"type": "command", "command": f"{engraph} hook post-read"}],
        },
        {
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": f"{engraph} hook post-bash"}],
        },
    ],
    "SessionEnd": [{
        "matcher": "",
        "hooks": [{"type": "command", "command": f"{engraph} hook session-end"}],
    }],
}

existing_hooks = settings.get("hooks", {})
for event, entries in hooks_config.items():
    if event in existing_hooks:
        # Filter out any existing engraph entry so a re-install replaces
        # rather than duplicates.
        filtered = [
            e for e in existing_hooks[event]
            if not any("engraph" in h.get("command", "") for h in e.get("hooks", []))
        ]
        existing_hooks[event] = filtered + entries
    else:
        existing_hooks[event] = entries

settings["hooks"] = existing_hooks

with open(settings_path, "w") as f:
    json.dump(settings, f, indent=2)
    f.write("\n")
PYEOF

ok "Updated $SETTINGS_FILE"

# --- Configure Codex hooks ---

info "Configuring Codex hooks"

mkdir -p "$CODEX_DIR"

"$PYTHON" - "$CODEX_HOOKS_FILE" "$ENGRAPH" <<'PYEOF'
import json, os, sys

hooks_path, engraph = sys.argv[1], sys.argv[2]

settings = {}
if os.path.exists(hooks_path):
    with open(hooks_path, encoding="utf-8-sig") as f:
        text = f.read()
    settings = json.loads(text) if text.strip() else {}

hooks_config = {
    "SessionStart": [{
        "matcher": "",
        "hooks": [{"type": "command", "command": f"{engraph} hook session-start --client codex"}],
    }],
    "Stop": [{
        "hooks": [{"type": "command", "command": f"{engraph} hook session-end"}],
    }],
}

existing_hooks = settings.get("hooks", {})
for event, entries in hooks_config.items():
    if event in existing_hooks:
        filtered = [
            e for e in existing_hooks[event]
            if not any("engraph" in h.get("command", "") for h in e.get("hooks", []))
        ]
        existing_hooks[event] = filtered + entries
    else:
        existing_hooks[event] = entries

settings["hooks"] = existing_hooks

with open(hooks_path, "w") as f:
    json.dump(settings, f, indent=2)
    f.write("\n")
PYEOF

ok "Updated $CODEX_HOOKS_FILE"

# --- Install Pi extension ---
# Pi has no hooks file: an extension in its agent directory calls the same
# `engraph hook` commands. Resolve the source like the binary: next to this
# script (release archive layout), else the repo root (source checkout).

info "Configuring Pi"

PI_EXTENSION="$PI_DIR/extensions/engraph.ts"
PI_INSTALLED=""

if [ "$PI_MODE" = "off" ]; then
    echo "Skipped (--no-pi)."
elif [ "$PI_MODE" = "auto" ] && [ ! -d "$PI_DIR" ] && ! command -v pi &>/dev/null; then
    echo "Pi not found. Install its extension later with: $0 --pi"
else
    PI_EXTENSION_SRC=""
    if [ -f "$SCRIPT_DIR/integrations/pi/engraph.ts" ]; then
        PI_EXTENSION_SRC="$SCRIPT_DIR/integrations/pi/engraph.ts"
    elif [ -f "$SCRIPT_DIR/../integrations/pi/engraph.ts" ]; then
        PI_EXTENSION_SRC="$SCRIPT_DIR/../integrations/pi/engraph.ts"
    fi

    if [ -n "$PI_EXTENSION_SRC" ]; then
        mkdir -p "$PI_DIR/extensions"
        # Unlink first: the destination can be a symlink to the source.
        rm -f "$PI_EXTENSION"
        cp "$PI_EXTENSION_SRC" "$PI_EXTENSION"
        PI_INSTALLED=1
        ok "Wrote $PI_EXTENSION"
    else
        warn "Could not find integrations/pi/engraph.ts next to the installer; skipping Pi"
    fi
fi

# True when Pi's settings.json already lists ~/.claude/skills (or the
# engraph-refresh directory in it) under "skills". Only reads the file.
pi_loads_claude_skills() {
    "$PYTHON" - "$PI_DIR" "$CLAUDE_DIR/skills" <<'PYEOF'
import json, os, sys

pi_dir, claude_skills = sys.argv[1], os.path.realpath(sys.argv[2])
try:
    with open(os.path.join(pi_dir, "settings.json"), encoding="utf-8-sig") as f:
        entries = json.load(f).get("skills") or []
    # Pi resolves relative entries from its agent directory; `!` and `-` exclude.
    paths = [
        os.path.realpath(os.path.join(pi_dir, os.path.expanduser(e.lstrip("+"))))
        for e in entries
        if isinstance(e, str) and e[:1] not in ("!", "-")
    ]
except (OSError, ValueError, AttributeError, TypeError):
    sys.exit(1)
wanted = (claude_skills, os.path.join(claude_skills, "engraph-refresh"))
sys.exit(0 if any(p in wanted for p in paths) else 1)
PYEOF
}

# --- Install memory-capture guidance ---
# The writer commands (remember/bug/save) only get called if Claude is told
# when to call them. Ship a memory file and import it from CLAUDE.md so the
# guidance loads in every session (same pattern as the SessionStart hook's
# consumers). engraph becomes the single capture path.

info "Installing memory-capture guidance"

ENGRAPH_MD="$CLAUDE_DIR/engraph.md"
MEMORY_IMPORT="@engraph.md"

# Copy the shipped guidance file rather than emitting it inline, so
# docs/engraph.md stays the single source of truth. Resolve it like the binary:
# next to this script (release archive layout), else ../docs (source checkout).
ENGRAPH_MD_SRC=""
if [ -f "$SCRIPT_DIR/engraph.md" ]; then
    ENGRAPH_MD_SRC="$SCRIPT_DIR/engraph.md"
elif [ -f "$SCRIPT_DIR/../docs/engraph.md" ]; then
    ENGRAPH_MD_SRC="$SCRIPT_DIR/../docs/engraph.md"
fi

if [ -n "$ENGRAPH_MD_SRC" ]; then
    cp "$ENGRAPH_MD_SRC" "$ENGRAPH_MD"
    ok "Wrote $ENGRAPH_MD (from $ENGRAPH_MD_SRC)"

    CLAUDE_MD="$CLAUDE_DIR/CLAUDE.md"
    # The embeddings variant is a superset of engraph.md: importing both would
    # load the shared guidance twice.
    if [ -f "$CLAUDE_MD" ] && grep -q '@engraph-embeddings\.md' "$CLAUDE_MD"; then
        MEMORY_IMPORT="@engraph-embeddings.md"
        info "$MEMORY_IMPORT already imported in $CLAUDE_MD"
    elif [ ! -f "$CLAUDE_MD" ] || ! grep -q '@engraph.md' "$CLAUDE_MD"; then
        printf '\n@engraph.md\n' >> "$CLAUDE_MD"
        ok "Imported @engraph.md in $CLAUDE_MD"
    else
        info "@engraph.md already imported in $CLAUDE_MD"
    fi

    # Refresh the embeddings variant only where it is in use: a lean build has
    # no `recall --hybrid`. Both files ship in the same directory.
    EMBEDDINGS_MD="$CLAUDE_DIR/engraph-embeddings.md"
    EMBEDDINGS_MD_SRC="$(dirname "$ENGRAPH_MD_SRC")/engraph-embeddings.md"
    if [ -f "$EMBEDDINGS_MD" ] || [ "$MEMORY_IMPORT" = "@engraph-embeddings.md" ]; then
        if [ -f "$EMBEDDINGS_MD_SRC" ]; then
            cp "$EMBEDDINGS_MD_SRC" "$EMBEDDINGS_MD"
            ok "Wrote $EMBEDDINGS_MD (from $EMBEDDINGS_MD_SRC)"
        else
            warn "Could not find $EMBEDDINGS_MD_SRC; $EMBEDDINGS_MD not refreshed"
        fi
    fi
else
    warn "Could not find docs/engraph.md next to the installer; skipping memory guidance"
fi

# --- Install optional skill(s) ---
# Ship the `engraph-refresh` skill (reindex embeddings + opt-in code-graph
# rebuild) into the user's skill directory, opt-in. Resolve the source like the
# binary/md: next to this script (release archive layout), else ../skills
# (source checkout). Pi gets its own copy unless it already loads Claude Code's
# skills: two copies would make it warn about a name collision.
info "Optional skill for Claude Code and Pi"

SKILL_SRC=""
if [ -f "$SCRIPT_DIR/skills/engraph-refresh/SKILL.md" ]; then
    SKILL_SRC="$SCRIPT_DIR/skills/engraph-refresh"
elif [ -f "$SCRIPT_DIR/../skills/engraph-refresh/SKILL.md" ]; then
    SKILL_SRC="$SCRIPT_DIR/../skills/engraph-refresh"
fi

if [ -n "$SKILL_SRC" ]; then
    read -rp "Install the 'engraph-refresh' skill (reindex embeddings + optional code-graph rebuild)? [y/N]: " run_skill
    case "$run_skill" in
        [yY] | [yY][eE][sS])
            SKILL_DEST="$CLAUDE_DIR/skills/engraph-refresh"
            mkdir -p "$SKILL_DEST"
            cp "$SKILL_SRC/SKILL.md" "$SKILL_DEST/SKILL.md"
            ok "Installed skill to $SKILL_DEST"
            if [ -n "$PI_INSTALLED" ]; then
                if pi_loads_claude_skills; then
                    info "Pi already loads skills from $CLAUDE_DIR/skills"
                else
                    PI_SKILL_DEST="$PI_DIR/skills/engraph-refresh"
                    mkdir -p "$PI_SKILL_DEST"
                    cp "$SKILL_SRC/SKILL.md" "$PI_SKILL_DEST/SKILL.md"
                    ok "Installed skill to $PI_SKILL_DEST"
                fi
            fi
            ;;
        *)
            echo "Skipped. Install later by copying $SKILL_SRC to $CLAUDE_DIR/skills/"
            ;;
    esac
else
    warn "Could not find skills/engraph-refresh next to the installer; skipping skill"
fi

echo ""
printf "${GREEN}${BOLD}Engraph installed successfully!${RESET}\n"
echo ""
echo "Binary:    $ENGRAPH"
echo "Claude:    $SETTINGS_FILE"
echo "Codex:     $CODEX_HOOKS_FILE"
if [ -n "$PI_INSTALLED" ]; then
    echo "Pi:        $PI_EXTENSION (run /reload in open Pi sessions)"
fi
echo "Memory:    $CLAUDE_DIR/${MEMORY_IMPORT#@} (imported via $MEMORY_IMPORT)"
echo "Database:  \$ENGRAPH_DB_PATH (default: ~/.local/share/engraph/engraph.db)"
echo ""
echo "Sanity check:"
echo "  $ENGRAPH --version"
echo "  $ENGRAPH gain"
echo ""
echo "Next: open Claude Code, Codex, or Pi in any project. Session start will"
echo "auto-inject a brief if there's prior context for that cwd. In Claude and Pi,"
echo "Bash commands matching a wrapper (git log, cargo test, etc.) will be"
echo "silently rewritten to route through 'engraph run'. After"
echo "'engraph index .', Grep on a bareword symbol indexed in the codegraph"
echo "is redirected to 'engraph subgraph <symbol>'."
echo ""
echo "Codegraph features (engraph index / subgraph) need external SCIP"
echo "indexers — one per language (rust-analyzer, scip-python, scip-go,"
echo "scip-typescript, scip-java)."

SCIP_INSTALLER="$SCRIPT_DIR/install-scip-indexers.sh"
if [ -x "$SCIP_INSTALLER" ]; then
    echo ""
    read -rp "Install the SCIP indexers now? [y/N]: " run_scip
    case "$run_scip" in
        [yY] | [yY][eE][sS])
            echo ""
            "$SCIP_INSTALLER"
            ;;
        *)
            echo "Skipped. Run later with: $SCIP_INSTALLER"
            ;;
    esac
else
    echo "Run the companion installer when ready: $SCIP_INSTALLER"
fi

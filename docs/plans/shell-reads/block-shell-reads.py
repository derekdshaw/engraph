#!/usr/bin/env python3
"""PreToolUse hook for Bash: reject shell commands that read files the Read/Grep tools should handle.

settings.json:
  "hooks": {"PreToolUse": [{"matcher": "Bash",
    "hooks": [{"type": "command", "command": "python3 ~/.claude/hooks/block-shell-reads.py"}]}]}

Exit 2 = block; stderr is shown to the agent.
Allowed on purpose: anything piped into a limiter (| head, | wc, ...), heredoc writes
(cat > f <<EOF, cat <<EOF), rg with -l/-c/-q/-m/--files, and sed -i.
"""
import json
import re
import sys

LIMITERS = re.compile(r"\|\s*(head|tail|wc|sort|uniq|jq|rg|grep)\b")
RG_BOUNDED = re.compile(r"\s(-[a-zA-Z]*[lcqm][a-zA-Z]*|--files(-with-matches)?|--count|--quiet|--max-count)\b")


def check(seg):
    seg = seg.strip()
    seg = re.sub(r"^(timeout\s+\S+\s+)", "", seg)
    if LIMITERS.search(seg):
        return None
    head = seg.split("|", 1)[0].strip()
    if re.match(r"^cat\s+(?![<>])\S", head) and "<<" not in head:
        return "Use the Read tool (with offset/limit for large files) instead of cat. Edit requires a prior Read."
    if re.match(r"^sed\s+(-[a-zA-Z]*n[a-zA-Z]*\s|.*\s-n\s)", head) and not re.search(r"\s-i", head):
        return "Use Read with offset/limit instead of sed -n for line ranges. Edit requires a prior Read."
    if re.match(r"^(head|tail)\s+(-n\s*)?-?\d*\s*\S+", head) and not head.startswith(("tail -f", "tail -F")):
        return "Use Read with offset/limit instead of head/tail on files."
    if re.match(r"^rg\s", head) and not RG_BOUNDED.search(" " + head):
        return "Use the Grep tool (with head_limit or files_with_matches), or bound rg with -l, -c, -m N, or | head."
    return None


def main():
    try:
        cmd = json.load(sys.stdin).get("tool_input", {}).get("command", "")
    except Exception:
        sys.exit(0)
    # drop heredoc bodies so their contents aren't parsed as commands
    cmd = re.sub(r"<<-?\s*['\"]?(\w+)['\"]?.*?^\1\s*$", "<<HEREDOC", cmd, flags=re.S | re.M)
    for seg in re.split(r"&&|\|\||;|\n", cmd):
        msg = check(seg)
        if msg:
            print(f"Blocked: `{seg.strip()[:80]}`. {msg}", file=sys.stderr)
            sys.exit(2)
    sys.exit(0)


if __name__ == "__main__":
    main()

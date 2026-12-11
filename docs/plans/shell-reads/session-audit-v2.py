#!/usr/bin/env python3
"""Audit Claude Code session transcripts for inefficient tool use.

Usage:
    python session-audit.py <projects-dir-or-jsonl> [--big-read 8000] [--top 20] [--json out.json]

Default input on Windows: %USERPROFILE%\\.claude\\projects
Stdlib only. Token counts are estimates (chars / 4).
"""
import argparse
import collections
import json
import os
import re
import sys
from pathlib import Path

SHELL_FOR_BUILTIN = {"cat", "head", "tail", "grep", "rg", "find", "fd", "more"}
HEREDOC_RE = re.compile(r"(python3?|node|bash|sh)\b[^\n]*<<\s*['\"]?(\w+)", re.I)


def est_tokens(content):
    if content is None:
        return 0
    if isinstance(content, str):
        return len(content) // 4
    if isinstance(content, list):
        total = 0
        for c in content:
            if isinstance(c, dict):
                total += len(c.get("text") or "") // 4
                if c.get("type") == "image":
                    total += 1500
            else:
                total += len(str(c)) // 4
        return total
    return len(str(content)) // 4


def first_word(cmd):
    cmd = cmd.lstrip()
    # skip env assignments and 'cd x &&'
    cmd = re.sub(r"^(cd\s+\S+\s*(&&|;)\s*)+", "", cmd)
    parts = cmd.split(None, 1)
    return os.path.basename(parts[0]) if parts else ""


SEEN = set()

def cmd_key(cmd):
    cmd = re.sub(r"^(cd\s+\S+\s*(&&|;)\s*)+", "", cmd.lstrip())
    toks = [t for t in cmd.split()[:3] if not t.startswith("-") and "=" not in t]
    if not toks:
        return "?"
    head = os.path.basename(toks[0])
    if head in {"cargo", "git", "go", "npm", "pnpm", "uv", "pip", "docker", "kubectl", "bazel", "make"} and len(toks) > 1:
        return f"{head} {toks[1]}"
    return head


def audit_session(path, big_read):
    uses = {}          # tool_use_id -> (name, input)
    order = []         # sequence of (name, normalized input) for thrash detection
    findings = []
    reads = collections.Counter()
    edited_since_read = {}
    result_sizes = []  # (tokens, name, summary)
    totals = collections.Counter()
    tool_counts = collections.Counter()
    skills_used = collections.Counter()
    bash_cmds = collections.Counter()

    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            try:
                e = json.loads(line)
            except json.JSONDecodeError:
                continue
            msg = e.get("message") or {}
            content = msg.get("content")
            if not isinstance(content, list):
                continue
            for b in content:
                if not isinstance(b, dict):
                    continue
                t = b.get("type")
                if t in ("tool_use", "tool_result"):
                    key = (t, b.get("id") or b.get("tool_use_id"))
                    if key[1] and key in SEEN:
                        continue
                    SEEN.add(key)
                if t == "tool_use":
                    name, inp = b.get("name", "?"), b.get("input") or {}
                    uses[b.get("id")] = (name, inp)
                    tool_counts[name] += 1
                    order.append((name, json.dumps(inp, sort_keys=True)[:300]))
                    if name == "Skill":
                        skills_used[inp.get("skill", "?")] += 1
                    if name == "Read":
                        fp = inp.get("file_path", "?")
                        if reads[fp] and not edited_since_read.get(fp):
                            findings.append(("reread_no_edit", fp, ""))
                        reads[fp] += 1
                        edited_since_read[fp] = False
                    elif name in ("Edit", "Write", "MultiEdit"):
                        edited_since_read[inp.get("file_path", "?")] = True
                    elif name == "Bash":
                        cmd = inp.get("command", "")
                        w = first_word(cmd)
                        if w in SHELL_FOR_BUILTIN:
                            findings.append(("shell_for_builtin", w, cmd[:120]))
                        m = HEREDOC_RE.search(cmd)
                        if m and re.search(r"read_text|open\(", cmd) and re.search(r"write_text|\.replace\(|\.write\(", cmd):
                            findings.append(("python_as_edit", m.group(1), f"{cmd.count(chr(10))} lines: {cmd[:100]!r}"))
                        elif m and cmd.count("\n") >= 20:
                            findings.append(("custom_script", m.group(1), f"{cmd.count(chr(10))} lines: {cmd[:100]!r}"))
                elif t == "tool_result":
                    tok = est_tokens(b.get("content"))
                    name, inp = uses.get(b.get("tool_use_id"), ("?", {}))
                    totals[name] += tok
                    summary = inp.get("file_path") or inp.get("command") or inp.get("pattern") or inp.get("url") or ""
                    result_sizes.append((tok, name, str(summary)[:120]))
                    if name == "Read" and "/tool-results/" in str(inp.get("file_path", "")):
                        findings.append(("spilled_output_reread", inp.get("file_path", "?")[-60:], f"~{tok} tok"))
                    if name == "Bash":
                        bash_cmds[cmd_key(inp.get("command", ""))] += tok
                    if name == "Read" and tok >= big_read and "limit" not in inp and "offset" not in inp:
                        findings.append(("big_full_read", inp.get("file_path", "?"), f"~{tok} tok"))
                    if b.get("is_error"):
                        findings.append(("tool_error", name, str(summary)[:120]))

    # thrash: same call 3+ times in a row
    run = 1
    for i in range(1, len(order)):
        run = run + 1 if order[i] == order[i - 1] else 1
        if run == 3:
            findings.append(("thrash", order[i][0], order[i][1][:120]))

    return {
        "session": str(path),
        "findings": findings,
        "tool_counts": tool_counts,
        "result_tokens": totals,
        "top_results": sorted(result_sizes, reverse=True)[:5],
        "skills_used": skills_used,
        "bash_cmds": bash_cmds,
    }


def main():
    ap = argparse.ArgumentParser()
    default = Path(os.environ.get("USERPROFILE") or Path.home()) / ".claude" / "projects"
    ap.add_argument("path", nargs="?", default=str(default))
    ap.add_argument("--big-read", type=int, default=8000, help="token threshold for a 'big' full read")
    ap.add_argument("--top", type=int, default=20)
    ap.add_argument("--exclude", help="regex; skip transcript paths that match (e.g. hfi)")
    ap.add_argument("--json", help="write per-session details to this file")
    a = ap.parse_args()

    p = Path(a.path)
    files = [p] if p.is_file() else sorted(p.rglob("*.jsonl"))
    if a.exclude:
        files = [f for f in files if not re.search(a.exclude, str(f))]
    if not files:
        sys.exit(f"no .jsonl files under {p}")

    agg_find = collections.Counter()
    agg_tok = collections.Counter()
    agg_tools = collections.Counter()
    agg_skills = collections.Counter()
    agg_bash = collections.Counter()
    examples = collections.defaultdict(list)
    biggest = []
    sessions = []
    for fp in files:
        r = audit_session(fp, a.big_read)
        sessions.append(r)
        agg_tok.update(r["result_tokens"])
        agg_tools.update(r["tool_counts"])
        agg_skills.update(r["skills_used"])
        agg_bash.update(r["bash_cmds"])
        for kind, x, y in r["findings"]:
            agg_find[kind] += 1
            if len(examples[kind]) < 5:
                examples[kind].append(f"{x}  {y}".strip())
        biggest += [(t, n, s, fp.parent.name) for t, n, s in r["top_results"]]

    total_tok = sum(agg_tok.values()) or 1
    print(f"# Session audit: {len(files)} sessions\n")
    print("## Tool-result tokens by tool (est.)")
    for n, t in agg_tok.most_common(12):
        print(f"  {n[:28]:<28} {t:>10,}  {100*t/total_tok:5.1f}%   calls={agg_tools[n]:<6} avg={t//max(agg_tools[n],1):,}")
    print("\n## Bash result tokens by command (top 15)")
    btot = sum(agg_bash.values()) or 1
    for c, t in agg_bash.most_common(15):
        print(f"  {c:<20} {t:>10,}  {100*t/btot:5.1f}%")
    print("\n## Findings")
    for k, c in agg_find.most_common():
        print(f"  {k:<20} {c:>6}")
        for ex in examples[k]:
            print(f"      e.g. {ex}")
    print(f"\n## Largest single tool results (top {a.top})")
    for t, n, s, proj in sorted(biggest, reverse=True)[: a.top]:
        print(f"  ~{t:>7,} tok  {n:<10} {s}   [{proj}]")
    print("\n## Skills invoked")
    print("  " + (", ".join(f"{k}={v}" for k, v in agg_skills.most_common()) or "(none)"))

    if a.json:
        with open(a.json, "w", encoding="utf-8") as f:
            json.dump(sessions, f, default=list, indent=1)


if __name__ == "__main__":
    main()

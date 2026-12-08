"""Small JSON helpers for employee-scenario.sh. Run with python3 -I.

Usage: lib.py COMMAND ARGS...  (each prints one result on stdout)
"""
import json
import sys


def tool_text(path):
    """The text of an `erlkonig call --output json` result, and its isError."""
    d = json.load(open(path))
    text = "".join(c.get("text", "") for c in d.get("content", []))
    return text, bool(d.get("isError"))


def main():
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "text":  # PATH -> text; exit 1 when the tool reported an error
        text, err = tool_text(args[0])
        print(text)
        sys.exit(1 if err else 0)
    if cmd == "field":  # PATH KEY[.KEY...] -> value of a field in a JSON text result
        text, _ = tool_text(args[0])
        v = json.loads(text)
        for k in args[1].split("."):
            v = v[int(k)] if isinstance(v, list) else v[k]
        print(v if isinstance(v, str) else json.dumps(v))
        return
    if cmd == "json":  # PATH KEY... -> field of a plain JSON file
        v = json.load(open(args[0]))
        for k in args[1].split("."):
            v = v[int(k)] if isinstance(v, list) else v[k]
        print(v if isinstance(v, str) else json.dumps(v))
        return
    if cmd == "workspace":  # INSPECT_PATH LABEL -> current revision id of the workspace with that label
        text, _ = tool_text(args[0])
        rows = [w for w in json.loads(text).get("workspaces", []) if w.get("label") == args[1]]
        if len(rows) != 1:
            sys.exit(f"expected one workspace labelled {args[1]}, found {len(rows)}")
        w = rows[0]
        print(w["workspace"])
        return
    if cmd == "routes":  # INSPECT_PATH LABEL -> sorted route roots, one per line
        text, _ = tool_text(args[0])
        for w in json.loads(text).get("workspaces", []):
            if w.get("label") == args[1]:
                for root in sorted({r["root"] for r in w.get("roles", [])}):
                    print(root)
        return
    if cmd == "workspace_by_roots":  # INSPECT_PATH ROOTS_FILE -> revision(s) whose roles cover exactly those roots
        text, _ = tool_text(args[0])
        want = set(open(args[1]).read().split())
        for w in json.loads(text).get("workspaces", []):
            if want and {r["root"] for r in w.get("roles", [])} == want:
                print(w["workspace"])
        return
    if cmd == "pending":  # PENDING_PATH -> "anchor root root ..." per pending anchor
        text, _ = tool_text(args[0])
        d = json.loads(text)
        for share in d.get("shares", []):
            if share.get("enrollable"):
                print(share["anchor"], " ".join(sorted(c["root"] for c in share["collections"])))
        return
    if cmd == "readable":  # COLLECTIONS_PATH -> roots this node is admitted to READ; exit 3 unless a well-formed listing
        text, err = tool_text(args[0])
        cols = json.loads(text).get("collections") if not err else None
        if not isinstance(cols, list) or not all(isinstance(c, dict) and "root" in c and "read" in c for c in cols):
            sys.exit(3)
        for c in cols:
            if c["read"] is True:
                print(c["root"])
        return
    if cmd == "roles":  # INSPECT_PATH LABEL -> "role root" per route of the workspace with that label
        text, _ = tool_text(args[0])
        rows = [w for w in json.loads(text).get("workspaces", []) if w.get("label") == args[1]]
        if len(rows) != 1:
            sys.exit(3)
        for r in sorted(rows[0]["roles"], key=lambda r: r["role"]):
            print(r["role"], r["root"])
        return
    if cmd == "peer":  # INSPECT_PATH NODE_ID -> "alpn key_scheme authenticated" of the live connection to NODE_ID
        text, _ = tool_text(args[0])
        for p in json.loads(text).get("peers", []) or []:
            if str(p.get("node_id", "")).lower() == args[1]:
                print(p.get("alpn") or "-", p.get("key_scheme") or "-", str(p.get("authenticated")).lower())
                return
        sys.exit(1)
    if cmd == "migration_pending":  # INSPECT_PATH -> the after build's explicit pending list (JSON), exit 1 if absent
        text, _ = tool_text(args[0])
        pend = (json.loads(text).get("migration") or {}).get("pending")
        if not pend:
            sys.exit(1)
        print(json.dumps(pend))
        return
    if cmd == "records":  # TRIBLE_LOG_FILE -> "kind commit signer status sources authors" per record ('-' if absent)
        import re
        for line in open(args[0]):
            m = re.match(r"(commit|merge|derive\S*|map\S*|adopt\S*)\s+([0-9A-Fa-f]{64})\b", line)
            if not m:
                continue
            f = dict(re.findall(r"(\w+)=(\S+)", line))
            print(m.group(1), m.group(2).lower(), f.get("signer", "-").lower(), f.get("signature", "-"),
                  f.get("sources", "-").lower(), f.get("authors", "-").lower())
        return
    sys.exit(f"unknown command {cmd}")


if __name__ == "__main__":
    main()

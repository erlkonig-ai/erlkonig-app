"""Small JSON helpers for employee-scenario.sh. Run with python3 -I.

Usage: lib.py COMMAND ARGS...  (each prints one result on stdout)
"""
import json
import sys

# The two concrete names of the one scheme the /38 identity uses: trible's CLI name and
# SCHEME_ML_DSA_44 (triblespace-core signing.rs; trible signing.rs scheme_name).
ML_DSA_44_NAMES = {"ml-dsa-44", "4f17cebe3e215c5ff276fba80cd2eac2"}


def tool_text(path):
    """The text of an `erlkonig call --output json` result, and its isError."""
    d = json.load(open(path))
    text = "".join(c.get("text", "") for c in d.get("content", []))
    return text, bool(d.get("isError"))


def verified_keyed_commit(f):
    """A `records` line (kind id signer signature ...) that is a keyed commit with signature=ok."""
    return f[0] == "keyed-commit" and f[3] == "ok"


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
    if cmd == "records":  # TRIBLE_LOG_FILE -> "kind record signer status sources authors data" per record ('-' if absent)
        # Every record line `trible pile collection log --long` prints has the shape
        # "<kind>  <64 hex>  key=value...", whatever the kind (commit, merge, derive,
        # attach, and whatever the after build adds for keyed records). Any other
        # non-header line is printed as kind "unparsed" so the caller fails on it
        # rather than skipping it: a check that claims every record sees every line.
        import re
        for line in open(args[0]):
            s = line.strip()
            if not s or s.startswith(("collection:", "records:")):
                continue
            m = re.match(r"([a-z][\w-]*)\s+([0-9A-Fa-f]{64})\b", s)
            if not m:
                print("unparsed - - - - - -")
                continue
            f = dict(re.findall(r"(\w+)=(\S+)", s))
            print(m.group(1), m.group(2).lower(), f.get("signer", "-").lower(), f.get("signature", "-"),
                  f.get("sources", "-").lower(), f.get("authors", "-").lower(), f.get("data", "-").lower())
        return
    if cmd == "has_entity":  # BLOB_FILE ID32 -> exit 0 iff ID is the entity of some trible in a SimpleArchive blob
        b = open(args[0], "rb").read()
        want = bytes.fromhex(args[1])
        ok = len(b) % 64 == 0 and any(b[i:i + 16] == want for i in range(0, len(b), 64))
        sys.exit(0 if ok else 1)
    if cmd == "carried":  # RECORDS_FILE COMMIT -> exit 0 iff a verified keyed commit names COMMIT in sources=
        c = args[1].lower()
        for line in open(args[0]):
            f = line.split()
            if len(f) >= 5 and verified_keyed_commit(f) and c in f[4].split(","):
                sys.exit(0)
        sys.exit(1)
    if cmd == "pending_names":  # INSPECT_PATH ID... -> pending entries naming one of the IDs; exit 1 if none
        text, _ = tool_text(args[0])
        try:
            pend = (json.loads(text).get("migration") or {}).get("pending") or []
        except (ValueError, AttributeError):
            pend = []
        ids = [i.lower() for i in args[1:] if i and i != "-"]
        hits = [e for e in pend if any(i in json.dumps(e).lower() for i in ids)] if isinstance(pend, list) else []
        if not hits:
            sys.exit(1)
        print(json.dumps(hits))
        return
    if cmd == "transport":  # EXPECT_ALPN ALPN SCHEME AUTHD -> PASS/FAIL: exact ALPN, exactly ML-DSA-44, authenticated
        want, alpn, scheme, authd = args
        ok = alpn == want and scheme.lower() in ML_DSA_44_NAMES and authd == "true"
        print("PASS" if ok else "FAIL")
        return
    if cmd == "provenance":  # LEGACY_FILE SUCC_FILE COMPASS_ROOT NODE WS -> problems, one per line
        # Legacy lines: "root commit signer status kind". Successor lines: records output.
        # Each legacy goals commit must appear as a (source, author) PAIR in some successor
        # record, author = that commit's own signer; and no successor record may pair a known
        # legacy commit with any other author. Independent signers of the same content are
        # separate legacy commits, so they are separate pairs and both must resolve.
        n, w = args[3], args[4]
        legacy = {}
        for line in open(args[0]):
            f = line.split()
            if len(f) >= 3 and f[0] == args[2]:
                legacy[f[1]] = f[2]
        pairs = set()
        for line in open(args[1]):
            f = line.split()
            # Only a keyed commit whose signature verified is an adoption; the log
            # still prints resolved sources on an INVALID line, and that is not
            # provenance.
            if len(f) < 6 or f[4] == "-" or not verified_keyed_commit(f):
                continue
            src, aut = f[4].split(","), f[5].split(",")
            if len(src) != len(aut):
                print(f"{n}:{w}:{f[1][:8]}:sources-authors-unpaired")
                continue
            for c, a in zip(src, aut):
                pairs.add((c, a))
                if c in legacy and a != legacy[c]:
                    print(f"{n}:{w}:{c[:8]}:misattributed-to-{a[:8]}")
        for c, signer in sorted(legacy.items()):
            if (c, signer) not in pairs:
                print(f"{n}:{w}:{c[:8]}:unresolved")
        return
    if cmd == "keyed_tie":  # RECORDS_FILE BLOBDIR WRITER_HANDLE GOAL NODE -> exit 0 iff a non-carried, verified record
        # signed by WRITER_HANDLE has a data blob holding GOAL as an entity; prints what it found.
        import os
        recs, blobdir, k, g, node = args
        found = []
        for line in open(recs):
            f = line.split()
            if len(f) < 7 or f[6] == "-":
                continue
            p = os.path.join(blobdir, f"{node}-{f[6]}")
            if not os.path.exists(p):
                continue
            b = open(p, "rb").read()
            want = bytes.fromhex(g)
            if len(b) % 64 == 0 and any(b[i:i + 16] == want for i in range(0, len(b), 64)):
                found.append(f)
        good = [f for f in found if f[2] == k.lower() and f[3] == "ok" and f[4] == "-"]
        if good:
            print(f"{good[0][0]}:{good[0][1][:8]}")
            sys.exit(0)
        print("in:" + (",".join(f"{f[1][:8]}/{f[2][:8]}/{f[3]}/{'carried' if f[4] != '-' else 'fresh'}" for f in found) or "none"))
        sys.exit(1)
    if cmd == "grants":  # GRANTS_LOG -> "subject access signer status" per grant line; exit 3 if no grant line
        # The after build's read-only grant listing (README, "What the after build must expose").
        import re
        n = 0
        for line in open(args[0]):
            if not re.match(r"grant\s+[0-9A-Fa-f]{64}\b", line.strip()):
                continue
            f = dict(re.findall(r"(\w+)=(\S+)", line))
            print(f.get("subject", "-").lower(), f.get("access", "-"), f.get("signer", "-").lower(), f.get("signature", "-"))
            n += 1
        sys.exit(0 if n else 3)
    sys.exit(f"unknown command {cmd}")


if __name__ == "__main__":
    main()

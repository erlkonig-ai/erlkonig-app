#!/bin/bash
# selftest.sh -- the decisions employee-scenario.sh makes through lib.py, on fabricated
# inputs: for each check changed after Astra's re-review (cba08259, b65bd065), the
# legitimate case is green and each planted break is red. On /36 those checks are red
# anyway (no successor exists), so this is where they show they discriminate.
# Needs only python3 and a scratch dir; touches no pile or node.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
LIB="python3 -I $HERE/lib.py"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
fails=0
expect() { # expect WANT(0|1) NAME CMD... : WANT 0 = must succeed (green), 1 = must fail (red)
  local want=$1 name=$2; shift 2; local got
  if "$@" >/dev/null 2>&1; then got=0; else got=1; fi
  if [ "$got" = "$want" ]; then echo "ok    $name"; else echo "WRONG $name (wanted $([ "$want" = 0 ] && echo green || echo red))"; fails=$((fails+1)); fi; }
is_pass() { [ "$("$@")" = PASS ]; }
h() { python3 -c "import hashlib,sys;print(hashlib.sha256(sys.argv[1].encode()).hexdigest())" "$1"; }  # a 64-hex id

GOAL=9dba73cf5c2d431b400c475de9613d5f; OTHER=36fd578cbbf940b458b5bdcd78966dd8
CU=$(h unswitched-commit); CX=$(h another-commit); KA=$(h A-new); KB=$(h B-new); OA=$(h A-old); OB=$(h B-old)
mkres() { python3 -c "import json,sys;print(json.dumps({'content':[{'type':'text','text':sys.argv[1]}]}))" "$1"; }

echo "# 1. unswitched-edit-not-lost: pending must name B's goal or commit; carried must name the commit on a verified keyed-commit line"
mkres '{"migration":{"pending":[{"recipient":"'"$OA"'","reason":"no binding"}]}}' > "$T/pend-unrelated.json"
mkres '{"migration":{"pending":[{"goal":"'"$GOAL"'","reason":"made on /36 after the switch"}]}}' > "$T/pend-goal.json"
mkres '{"migration":{"pending":[{"commit":"'"${CU^^}"'"}]}}' > "$T/pend-commit.json"
expect 0 "pending names the goal id" $LIB pending_names "$T/pend-goal.json" "$GOAL" "$CU"
expect 0 "pending names the commit id (case-insensitive)" $LIB pending_names "$T/pend-commit.json" "$GOAL" "$CU"
expect 1 "PLANT unrelated pending recipient" $LIB pending_names "$T/pend-unrelated.json" "$GOAL" "$CU"
echo "keyed-commit $(h s1) $KB ok $CU $OB d1" > "$T/succ-carried"
echo "keyed-commit $(h s1) $KB ok $CX $OB d1" > "$T/succ-other"
echo "keyed-commit $(h s1) $KB INVALID $CU $OB d1" > "$T/succ-invalid"
echo "keyed-attach $(h s1) $KB ok $CU $OB d1" > "$T/succ-attach"
expect 0 "successor record carries the commit" $LIB carried "$T/succ-carried" "$CU"
expect 1 "PLANT successor carries only another commit" $LIB carried "$T/succ-other" "$CU"
expect 1 "PLANT the carrying keyed commit's signature is INVALID" $LIB carried "$T/succ-invalid" "$CU"
expect 1 "PLANT the line naming the commit is an attach, not a keyed commit" $LIB carried "$T/succ-attach" "$CU"

echo "# 2. pq-transport: exact ALPN, exactly ML-DSA-44, authenticated"
W=/triblespace/pile-sync/38
expect 0 "exact ALPN, ml-dsa-44" is_pass $LIB transport "$W" "$W" ml-dsa-44 true
expect 0 "exact ALPN, scheme id" is_pass $LIB transport "$W" "$W" 4F17CEBE3E215C5FF276FBA80CD2EAC2 true
expect 1 "PLANT wrong ALPN expectation (/38/ substring)" is_pass $LIB transport "/38/" "$W" ml-dsa-44 true
expect 1 "PLANT negotiated /36" is_pass $LIB transport "$W" /triblespace/pile-sync/36 ml-dsa-44 true
expect 1 "PLANT ALPN with /38 as a substring" is_pass $LIB transport "$W" /x/triblespace/pile-sync/38/y ml-dsa-44 true
expect 1 "PLANT another non-Ed25519 scheme" is_pass $LIB transport "$W" "$W" ml-dsa-65 true
expect 1 "PLANT ed25519" is_pass $LIB transport "$W" "$W" ed25519 true
expect 1 "PLANT not authenticated" is_pass $LIB transport "$W" "$W" ml-dsa-44 false

echo "# 3. keyed-edits: goal id -> its own record's data blob, fresh, verified, writer's handle"
mkdir -p "$T/blobs"
python3 - "$T/blobs" "$GOAL" "$OTHER" <<'EOF'
import sys, os
d, g, o = sys.argv[1], bytes.fromhex(sys.argv[2]), bytes.fromhex(sys.argv[3])
def trible(e, v=b"\0" * 32): return e + b"\x11" * 16 + v
open(os.path.join(d, "B-dgoal"), "wb").write(trible(g) + trible(o))
open(os.path.join(d, "B-dother"), "wb").write(trible(o))
open(os.path.join(d, "B-dvalue"), "wb").write(trible(o, g + b"\0" * 16))  # goal only in a value position
EOF
tie() { $LIB keyed_tie "$T/r" "$T/blobs" "$KA" "$GOAL" B; }
echo "commit $(h r) $KA ok - - dgoal" > "$T/r"; expect 0 "fresh verified record by the writer holds the goal" tie
echo "commit $(h r) $KA ok $CX $OA dgoal" > "$T/r"; expect 1 "PLANT the only record holding it is carried" tie
echo "commit $(h r) $OA ok - - dgoal" > "$T/r"; expect 1 "PLANT signed by the old key" tie
echo "commit $(h r) $KA INVALID - - dgoal" > "$T/r"; expect 1 "PLANT signature invalid" tie
printf 'commit %s %s ok - - dother\ncommit %s %s ok - - dother\n' "$(h r1)" "$KA" "$(h r2)" "$KA" > "$T/r"; expect 1 "PLANT two fresh records by the writer, neither holds this goal (old count check passed)" tie
echo "commit $(h r) $KA ok - - dvalue" > "$T/r"; expect 1 "PLANT goal id only inside a value" tie

echo "# 4. provenance: (source, author) pairs, not 'A in the author set', only from keyed-commit lines with signature=ok"
LC=blake3:compassroot; CA=$(h a-commit); CB=$(h b-commit)
printf '%s %s %s ok commit\n%s %s %s ok commit\n' "$LC" "$CA" "$OA" "$LC" "$CB" "$OB" > "$T/legacy"
echo "keyed-commit $(h s) $KA ok $CA,$CB $OA,$OB d" > "$T/succ-both"
expect 0 "A and B independently signed the same content; one successor resolves both" test -z "$($LIB provenance "$T/legacy" "$T/succ-both" "$LC" A team)"
echo "keyed-commit $(h s) $KA ok $CA,$CB $OA,$OA d" > "$T/succ-mis"
expect 1 "PLANT B's commit attributed to A" test -z "$($LIB provenance "$T/legacy" "$T/succ-mis" "$LC" A team)"
echo "keyed-commit $(h s) $KA ok $CA $OA d" > "$T/succ-miss"
expect 1 "PLANT B's commit not carried" test -z "$($LIB provenance "$T/legacy" "$T/succ-miss" "$LC" A team)"
echo "keyed-commit $(h s) $KA ok $CA,$CB $OA d" > "$T/succ-unpaired"
expect 1 "PLANT sources and authors of different length" test -z "$($LIB provenance "$T/legacy" "$T/succ-unpaired" "$LC" A team)"
echo "keyed-commit $(h s) $KA INVALID $CA,$CB $OA,$OB d" > "$T/succ-prov-invalid"
expect 1 "PLANT both pairs only on a keyed commit whose signature is INVALID" test -z "$($LIB provenance "$T/legacy" "$T/succ-prov-invalid" "$LC" A team)"
echo "keyed-attach $(h s) $KA ok $CA,$CB $OA,$OB d" > "$T/succ-prov-attach"
expect 1 "PLANT both pairs only on an attach line" test -z "$($LIB provenance "$T/legacy" "$T/succ-prov-attach" "$LC" A team)"
printf 'keyed-commit %s %s INVALID %s %s d\nkeyed-commit %s %s ok %s,%s %s,%s d\n' "$(h s0)" "$KA" "$CA" "$OB" "$(h s)" "$KA" "$CA" "$CB" "$OA" "$OB" > "$T/succ-prov-mixed"
expect 0 "an INVALID line's wrong pairing is not provenance; a verified line resolves both" test -z "$($LIB provenance "$T/legacy" "$T/succ-prov-mixed" "$LC" A team)"

echo "# 5. every record line parsed; grant listing read on its own"
cat > "$T/log" <<EOF
collection: blake3:x  (team · compass)
records: 3 (commits=1 merges=0 derives-from=0 derives-into=0 attaches=1)

commit  ${CA^^}  data=dd  meta=mm  signer=${OA^^}  signature=ok
attach  ${CB^^}  node=nn  attachment=aa  signer=${OA^^}  signature=ok
EOF
expect 0 "attach line is parsed, not skipped" test "$($LIB records "$T/log" | awk '$1=="attach"' | wc -l)" = 1
echo "keyed-thing ${CX^^} signer=${KA^^} signature=ok data=dd" >> "$T/log"
expect 0 "a new record kind is parsed by shape" test "$($LIB records "$T/log" | awk '$1=="keyed-thing" && $7=="dd"' | wc -l)" = 1
echo "… 4 more (pass --limit 0 for all of them)" >> "$T/log"
expect 1 "PLANT a truncated listing is reported, not dropped" test "$($LIB records "$T/log" | awk '$1=="unparsed"' | wc -l)" = 0
printf 'grant  %s  subject=%s  access=write  signer=%s  signature=ok\n' "$(h g)" "${KB^^}" "${KA^^}" > "$T/grants"
expect 0 "grant line parsed" test "$($LIB grants "$T/grants")" = "$KB write $KA ok"
echo "no grants here" > "$T/grants-empty"
expect 1 "PLANT an empty grant listing does not count as read" $LIB grants "$T/grants-empty"

echo "selftest: $fails wrong"
[ "$fails" = 0 ]

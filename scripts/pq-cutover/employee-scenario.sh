#!/bin/bash
# employee-scenario.sh -- one employee's two devices (A, B), a colleague (C), and colleagues D, E (missing / conflicting binding)
# through the post-quantum key upgrade, on real Erlkonig app nodes.
# liora-firod-vizat for liora-cc, goal a5fcb3bb, 2026-12-08. See README.md.
#
# This is the EMPLOYEE path (Astra 8de22b41), not the colony C1..C7 rehearsal of
# pq-key-design DESIGN.md section 3: no SSH coordinator, no journals, no colony
# manifest. Each device prepares its own new identity while its old key can still
# attest the old->new binding; owners reissue rights to recipients whose binding
# they hold; A upgrades while B is offline; B comes back later.
#
# Run it inside the sandbox (sandbox.sh): its own network namespace, no session
# bus, scratch HOMEs, live paths hidden. It refuses to run outside one.
#
#   sandbox.sh SCRATCH employee-scenario.sh
#
# Inputs (environment):
#   PQEMP_BEFORE   app CLI for the before state (default: the deployed r9 /36 CLI)
#   PQEMP_AFTER    app CLI after the upgrade (default: PQEMP_BEFORE -- on /36 there is none)
#   PQEMP_TRIBLE_BEFORE / PQEMP_TRIBLE_AFTER   trible CLI matching each build
#   PQEMP_HOOK     the upgrade tool (default: hook-unavailable.sh, which refuses).
#                  The assembled build fills it. Contract: README.md, "The hook".
#   PQEMP_PEER_MAP inject (default) | app
#                  inject: the scenario hands each owner a map of its peers'
#                  prepared bindings. THIS IS A TEST INPUT, not product behaviour.
#                  app: the ordinary app must obtain and verify the bindings itself.
#   PQEMP_WAIT     seconds to wait for sync convergence (default 300)
#
# Output: $PQEMP_SCRATCH/out/checks.tsv, one line per check: phase id PASS|FAIL detail.
# Exit 0 only when every check passes.
set -u
S=${PQEMP_SCRATCH:?run me through sandbox.sh}
HERE=$(cd "$(dirname "$0")" && pwd)
BEFORE=${PQEMP_BEFORE:-/home/liora/.local/lib/erlkonig/aa3dfcce-r9/erlkonig}
AFTER=${PQEMP_AFTER:-$BEFORE}
TRIBLE_BEFORE=${PQEMP_TRIBLE_BEFORE:-/home/liora/.local/lib/trible/1394c0269eafbf242b62d9df28dcb49ef127572e/trible}
TRIBLE_AFTER=${PQEMP_TRIBLE_AFTER:-$TRIBLE_BEFORE}
HOOK=${PQEMP_HOOK:-$HERE/hook-unavailable.sh}
PEER_MAP=${PQEMP_PEER_MAP:-inject}
WAIT=${PQEMP_WAIT:-300}
OUT=$S/out
LIB="python3 -I $HERE/lib.py"
declare -A PORT=([A]=47101 [B]=47102 [C]=47103 [D]=47104 [E]=47105)
EXPECT_ALPN=${PQEMP_EXPECT_ALPN:-/triblespace/pile-sync/38}  # exact ALPN (triblespace-net protocol.rs PILE_SYNC_ALPN on the /38 line)
declare -A PID=()

mkdir -p "$OUT"; : > "$OUT/checks.tsv"
log() { echo "$(date -u +%T) $*" | tee -a "$OUT/scenario.log" >&2; }
check() { # check PHASE ID PASS|FAIL DETAIL
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$OUT/checks.tsv"; log "CHECK $1 $2 $3 $4"; }
ok() { if "$@" >/dev/null 2>&1; then echo PASS; else echo FAIL; fi; }

# --- isolation preflight: refuse to run anywhere but the sandbox -------------
preflight() {
  local links; links=$(ip -o link | awk -F': ' '{print $2}' | sort | tr '\n' ' ')
  [ "$links" = "d0 lo " ] || { log "refusing: links are '$links', not the sandbox's 'd0 lo'"; exit 2; }
  ip route | grep -q '^default' && { log "refusing: a default route exists"; exit 2; }
  (exec 3<>/dev/tcp/127.0.0.1/41773) 2>/dev/null && { log "refusing: something answers on 127.0.0.1:41773 before any node started"; exit 2; }
  [ -e /run/user/1000/bus ] && { log "refusing: a session bus is visible"; exit 2; }
  [ -e /home/liora/liora/self.pile ] && { log "refusing: the live pile is visible"; exit 2; }
  env | grep -qE '^(TRIBLESPACE_|PILE=|PERSONA=)' && { log "refusing: ambient TRIBLESPACE_/PILE/PERSONA"; exit 2; }
  case $HOME in "$S") ;; *) log "refusing: HOME is not the scratch dir"; exit 2 ;; esac
  log "isolation preflight ok: links {$links} no default route, 41773 closed, no bus, live pile hidden"
}

# --- nodes -------------------------------------------------------------------
home_of() { echo "$S/$1"; }
data_of() { echo "$S/$1/app"; }
key_of() { echo "$S/$1/.local/share/triblespace/custody/self.key"; }
pile_of() { echo "$S/$1/.local/share/triblespace/custody/self.pile"; }
url_of() { echo "http://127.0.0.1:${PORT[$1]}/"; }

serve() { # serve NODE BIN -> starts in the background; sets PID[NODE] and URL (the announced endpoint)
  local n=$1 bin=$2 h; h=$(home_of "$n"); mkdir -p "$(data_of "$n")"; chmod 700 "$h" "$(data_of "$n")"
  [ -e "$OUT/serve-$n.log" ] && mv "$OUT/serve-$n.log" "$OUT/serve-$n.log.$(date +%s%N)"
  HOME=$h "$bin" serve --data-dir "$(data_of "$n")" > "$OUT/serve-$n.log" 2>&1 < /dev/null &
  PID[$n]=$!
  local i; for i in $(seq 90); do
    grep -q '^Local endpoint: ' "$OUT/serve-$n.log" && break
    kill -0 "${PID[$n]}" 2>/dev/null || break; sleep 1; done
  URL=$(sed -n 's/^Local endpoint: //p' "$OUT/serve-$n.log" | tail -1)
  log "serve $n ($(basename "$(dirname "$bin")")) pid=${PID[$n]} url=${URL:-none}"
}
stop() { local n=$1; [ -n "${PID[$n]:-}" ] || return 0
  kill -TERM "${PID[$n]}" 2>/dev/null; wait "${PID[$n]}"; local rc=$?; unset "PID[$n]"; log "stopped $n rc=$rc"; return $rc; }
cleanup() { local n; for n in "${!PID[@]}"; do kill -TERM "${PID[$n]}" 2>/dev/null; done; wait 2>/dev/null; }
trap cleanup EXIT

call() { # call NODE BIN TOOL JSON OUTFILE  (returns the tool's error state)
  local n=$1 bin=$2 tool=$3 json=$4 out=$5
  HOME=$(home_of "$n") "$bin" call "$tool" --url "$(url_of "$n")" --data-dir "$(data_of "$n")" \
    --json "$json" --output json > "$out" 2> "$out.err" < /dev/null; local rc=$?
  $LIB text "$out" > "$out.txt" 2>/dev/null; local t=$?  # always written: the stale-observation retries read it
  [ $rc = 0 ] || return 2; return $t
}
inspect() { call "$1" "$2" config_inspect '{}' "$OUT/inspect-$1-$3.json"; }
observation() { $LIB field "$OUT/inspect-$1-$2.json" observation; }

first_start() { # first start on the default port inside the netns, then move to PORT[n]
  local n=$1 url; serve "$n" "$BEFORE"; url=$URL
  [ "$url" = "http://127.0.0.1:41773/" ] || { log "first start of $n gave '$url'"; return 1; }
  HOME=$(home_of "$n") "$BEFORE" call config_inspect --url "$url" --data-dir "$(data_of "$n")" --output json > "$OUT/inspect-$n-first.json" < /dev/null || return 1
  local obs; obs=$($LIB field "$OUT/inspect-$n-first.json" observation)
  HOME=$(home_of "$n") "$BEFORE" call config_set_settings --url "$url" --data-dir "$(data_of "$n")" --output json \
    --json "{\"observation\":\"$obs\",\"mcp_port\":${PORT[$n]},\"sync_enabled\":true,\"maintenance_enabled\":true}" \
    > "$OUT/settings-$n.json" < /dev/null || return 1
  stop "$n"; serve "$n" "$BEFORE"; url=$URL
  [ "$url" = "$(url_of "$n")" ] || { log "restart of $n gave '$url'"; return 1; }
  log "$n up at $url"
}

titles() { # titles NODE BIN WORKSPACE_REV TAG -> goal titles visible to NODE in that workspace
  call "$1" "$2" goals_list "{\"workspace\":\"$3\",\"all\":true}" "$OUT/goals-$1-$4.json" || return 1
  cat "$OUT/goals-$1-$4.json.txt"
}
until_sees() { # until_sees NODE BIN WORKSPACE_REV TITLE...
  local n=$1 bin=$2 ws=$3; shift 3; local t end=$((SECONDS + WAIT)) missing
  while :; do
    missing=""; local seen; seen=$(titles "$n" "$bin" "$ws" wait 2>/dev/null)
    for t in "$@"; do grep -qF "$t" <<<"$seen" || missing="$missing [$t]"; done
    [ -z "$missing" ] && return 0
    [ $SECONDS -ge $end ] && { echo "$missing"; return 1; }
    sleep 5
  done
}
add_goal() { call "$1" "$2" goals_add "{\"workspace\":\"$3\",\"title\":\"$4\"}" "$OUT/add-$1-$(echo "$4" | tr ' ' _).json"; }

pending_until() { # pending_until NODE -> waits until NODE lists N pending anchors; prints them
  local n=$1 want=$2 end=$((SECONDS + WAIT))
  while :; do
    call "$n" "$BEFORE" config_list_pending_shares '{}' "$OUT/pending-$n.json" >/dev/null 2>&1
    local rows; rows=$($LIB pending "$OUT/pending-$n.json" 2>/dev/null)
    [ "$(grep -c . <<<"$rows")" -ge "$want" ] && { echo "$rows"; return 0; }
    [ $SECONDS -ge $end ] && { echo "$rows"; return 1; }
    sleep 5
  done
}

records() { # records TRIBLE NODE ROOT TAG -> "kind commit signer status sources authors" per record naming ROOT in NODE's (stopped) pile
  local f=$OUT/log-$2-$(echo "$3" | cut -c8-19)-$4
  "$1" pile collection log "$(pile_of "$2")" "$3" --limit 0 --long > "$f" 2> "$f.err"
  $LIB records "$f"
}
goal_id() { sed -nE 's/^Added goal ([0-9a-f]{32}).*/\1/p' "$OUT/add-$1-$(echo "$2" | tr ' ' _).json.txt" 2>/dev/null; }
privacy() { # privacy PHASE ID NODE BIN FORBIDDEN_ROOTS_FILE REQUIRED_ROOTS_FILE GATE(1|0) TAG
  # One config_list_collections response must succeed, parse as a well-formed
  # listing, show at least one REQUIRED root readable, and no FORBIDDEN root readable.
  local ph=$1 id=$2 n=$3 bin=$4 forb=$5 req=$6 gate=$7 f=$OUT/collections-$3-$8.json r v
  if ! call "$n" "$bin" config_list_collections '{}' "$f"; then check "$ph" "$id" FAIL "config_list_collections failed: $(head -c 200 "$f.txt" "$f.err" 2>/dev/null)"; return; fi
  if ! r=$($LIB readable "$f"); then check "$ph" "$id" FAIL "collections listing malformed or missing"; return; fi
  local have; have=$(comm -12 <(sort "$req") <(sort <<<"$r") | grep -c .)
  local leak; leak=$(comm -12 <(sort "$forb") <(sort <<<"$r") | tr '\n' ' ')
  v=$([ "$have" -gt 0 ] && [ -z "$leak" ] && echo 1)
  [ "$gate" = 1 ] && v=$(verdict "$v") || v=$([ "$v" = 1 ] && echo PASS || echo FAIL)
  check "$ph" "$id" "$v" "$n reads $have of the expected team roots in the same listing; forbidden roots readable: ${leak:-none}$([ "$gate" = 1 ] && note)"; }
SUCC=1; NOSUCC="no successor collections, so this observed the LEGACY routes"
verdict() { if [ "$1" = 1 ] && [ $SUCC = 1 ]; then echo PASS; else echo FAIL; fi; }
note() { [ $SUCC = 1 ] || echo "; $NOSUCC"; }

# =============================================================================
preflight
log "before=$BEFORE ($(sha256sum "$BEFORE" | cut -c1-12)) after=$AFTER ($(sha256sum "$AFTER" | cut -c1-12)) hook=$HOOK peer_map=$PEER_MAP"
NODES="A B C D E"  # A, B: one employee's devices. C: a colleague. D, E: colleagues whose bindings will be missing / conflicting.

# --- BEFORE: build the state on today's release ------------------------------
for n in $NODES; do first_start "$n" || { check before up-$n FAIL "node $n did not start"; exit 1; }
  inspect "$n" "$BEFORE" b0; done
declare -A OLD
for n in $NODES; do OLD[$n]=$($LIB field "$OUT/inspect-$n-b0.json" node_id); cp -p "$(key_of "$n")" "$OUT/old-key-$n"; done
log "old node ids: $(for n in $NODES; do printf '%s=%s ' $n "${OLD[$n]}"; done)"

for label in team personal; do
  inspect A "$BEFORE" create
  call A "$BEFORE" config_create_workspace "{\"observation\":\"$(observation A create)\",\"label\":\"$label\"}" "$OUT/create-$label.json" \
    || { check before create-$label FAIL "$(cat "$OUT/create-$label.json.txt" "$OUT/create-$label.json.err")"; exit 1; }
done
inspect A "$BEFORE" ws
WS_TEAM=$($LIB workspace "$OUT/inspect-A-ws.json" team); WS_PERS=$($LIB workspace "$OUT/inspect-A-ws.json" personal)
for w in team personal; do $LIB routes "$OUT/inspect-A-ws.json" $w > "$OUT/routes-$w-before"; $LIB roles "$OUT/inspect-A-ws.json" $w > "$OUT/roles-$w-before"; done
cat "$OUT/routes-team-before" "$OUT/routes-personal-before" | sort -u > "$OUT/routes-legacy"
role_root() { awk -v r="$2" '$1==r{print $2}' "$1"; }  # role_root ROLES_FILE ROLE
log "A team=$WS_TEAM ($(wc -l < "$OUT/roles-team-before") roles) personal=$WS_PERS ($(wc -l < "$OUT/roles-personal-before") roles)"

add_goal A "$BEFORE" "$WS_TEAM" "A team before"; add_goal A "$BEFORE" "$WS_PERS" "A personal before"

share() { local i; for i in 1 2 3 4 5; do  # a fresh observation per try: background config writes race the share
  inspect A "$BEFORE" share
  call A "$BEFORE" config_share_workspace "{\"observation\":\"$(observation A share)\",\"workspace\":\"$1\",\"recipient\":\"$2\",\"access\":\"read_write\"}" "$OUT/share-$3.json" && return 0
  grep -q 'inspect before' "$OUT/share-$3.json.txt" || return 1; log "share $3: observation stale, retry $i"; sleep 1; done; return 1; }
for n in B C D E; do share "$WS_TEAM" "${OLD[$n]}" team-$n || { check before share FAIL "team to $n: $(cat "$OUT/share-team-$n.json.txt")"; exit 1; }; done
share "$WS_PERS" "${OLD[B]}" personal-B || { check before share FAIL "personal to B: $(cat "$OUT/share-personal-B.json.txt")"; exit 1; }

enroll() { # enroll NODE COUNT LABELPREFIX
  local n=$1 rows; rows=$(pending_until "$n" "$2") || { check before discover-$n FAIL "pending shares after ${WAIT}s: ${rows:-none}"; return 1; }
  local i=0 anchor roots
  while read -r anchor roots; do i=$((i+1))
    local arr; arr=$(printf '"%s",' $roots); arr="[${arr%,}]"; local t
    for t in 1 2 3 4 5; do inspect "$n" "$BEFORE" enroll
      call "$n" "$BEFORE" config_enroll_pending_share "{\"observation\":\"$(observation "$n" enroll)\",\"anchor\":\"$anchor\",\"roots\":$arr,\"label\":\"$3-$anchor\"}" "$OUT/enroll-$n-$i.json" && break
      grep -q 'inspect before\|changed' "$OUT/enroll-$n-$i.json.txt" && [ $t -lt 5 ] || { check before enroll-$n FAIL "$(cat "$OUT/enroll-$n-$i.json.txt")"; return 1; }
      log "enroll $n: observation stale, retry $t"; sleep 1; done
  done <<<"$rows"
}
enroll B 2 shared && enroll C 1 shared && enroll D 1 shared && enroll E 1 shared || exit 1
ws_by_routes() { $LIB workspace_by_roots "$OUT/inspect-$1-$2.json" "$3" 2>/dev/null; } # NODE INSPECT_TAG ROUTES_FILE
inspect B "$BEFORE" ws; inspect C "$BEFORE" ws
B_TEAM=$(ws_by_routes B ws "$OUT/routes-team-before"); B_PERS=$(ws_by_routes B ws "$OUT/routes-personal-before")
C_TEAM=$(ws_by_routes C ws "$OUT/routes-team-before"); C_PERS=$(ws_by_routes C ws "$OUT/routes-personal-before")
log "B team=$B_TEAM personal=$B_PERS; C team=$C_TEAM personal=${C_PERS:-none}"

add_goal B "$BEFORE" "$B_TEAM" "B team before"; add_goal B "$BEFORE" "$B_PERS" "B personal before"
add_goal C "$BEFORE" "$C_TEAM" "C team before"

seen() { # seen PHASE ID NODE BIN WS GATE TITLE...
  local ph=$1 id=$2 n=$3 bin=$4 ws=$5 gate=$6; shift 6; local m v
  if [ -z "$ws" ]; then check "$ph" "$id" FAIL "$n has no workspace over the expected routes"; return; fi
  m=$(until_sees "$n" "$bin" "$ws" "$@"); v=$([ -z "$m" ] && echo 1)
  if [ "$gate" = 1 ]; then v=$(verdict "$v"); else v=$([ "$v" = 1 ] && echo PASS || echo FAIL); fi
  check "$ph" "$id" "$v" "$n sees: $(IFS='|'; echo "$*")${m:+; missing$m}$([ "$gate" = 1 ] && note)"; }
seen before A-team A "$BEFORE" "$WS_TEAM" 0 "A team before" "B team before" "C team before"
seen before A-personal A "$BEFORE" "$WS_PERS" 0 "A personal before" "B personal before"
seen before B-team B "$BEFORE" "$B_TEAM" 0 "A team before" "B team before" "C team before"
seen before B-personal B "$BEFORE" "$B_PERS" 0 "A personal before" "B personal before"
seen before C-team C "$BEFORE" "$C_TEAM" 0 "A team before" "B team before" "C team before"
check before C-no-personal "$([ -z "$C_PERS" ] && echo PASS || echo FAIL)" "C has no workspace over personal's roots"
privacy before C-cannot-read-personal C "$BEFORE" "$OUT/routes-personal-before" "$OUT/routes-team-before" 0 before

# Writers stopped; the legacy record stream of every holder, record by record.
for n in $NODES; do stop "$n"; done
for n in A B C; do for r in $(cat "$OUT/routes-legacy"); do
  records "$TRIBLE_BEFORE" "$n" "$r" before | awk -v r="$r" '{print r, $2, $3, $4, $1}'; done | sort > "$OUT/legacy-$n-before"; done
nb=$(cat "$OUT"/legacy-[ABC]-before | awk '{print $3}' | sort -u | tr '\n' ' ')
want=$(printf '%s\n' "${OLD[A]}" "${OLD[B]}" "${OLD[C]}" | sort | tr '\n' ' ')
bad=$(cat "$OUT"/legacy-[ABC]-before | awk '$4 != "ok"' | head -3)
kinds() { cat "$@" | awk '{c[$5]++} END{for(k in c) printf "%s=%d ", k, c[k]}' | sed 's/ $//'; }  # record kinds seen, unparsed lines included
check before authors "$([ "$nb" = "$want" ] && [ -z "$bad" ] && echo PASS || echo FAIL)" "$(cat "$OUT"/legacy-[ABC]-before | wc -l) legacy records (every line of the log, kinds: $(kinds "$OUT"/legacy-[ABC]-before)); signers exactly A, B, C's old keys; all signatures ok${bad:+; unverified or unparsed: $bad}"
# Commit ids of the goals (compass) history each holder must carry.
for w in team personal; do role_root "$OUT/roles-$w-before" compass > "$OUT/compass-$w-before"; done

# --- UPGRADE: the employee path, through the hook ----------------------------
# prepare: every device but D, while /36 still runs, makes its new identity and an
# old-key-attested binding (Astra 8de22b41). D never prepares: its binding is MISSING.
for n in $NODES; do serve "$n" "$BEFORE"; done
declare -A NEW
for n in A B C E; do
  "$HOOK" prepare --home "$(home_of "$n")" --data-dir "$(data_of "$n")" --url "$(url_of "$n")" \
    --out "$OUT/binding-$n" < /dev/null > "$OUT/hook-prepare-$n.out" 2> "$OUT/hook-prepare-$n.err"; rc=$?
  NEW[$n]=$(grep -oE '^[0-9a-f]{64}$' "$OUT/hook-prepare-$n.out" | head -1)
  check upgrade prepare-$n "$([ $rc = 0 ] && [ -n "${NEW[$n]}" ] && [ -s "$OUT/binding-$n" ] && echo PASS || echo FAIL)" "rc=$rc new=${NEW[$n]:-none} binding=$([ -s "$OUT/binding-$n" ] && echo present || echo absent): $(head -c 200 "$OUT/hook-prepare-$n.err")"
done
if [ "$PEER_MAP" = inject ]; then
  # TEST INPUT: the scenario, not the app, hands each owner its peers' prepared
  # bindings. With PQEMP_PEER_MAP=app this file is not written, and the app must
  # obtain and verify the bindings itself. D has no line (missing binding); E's
  # line carries B's binding, which attests B's old identity, not E's (conflict).
  { echo "# TEST INPUT (employee-scenario.sh, PQEMP_PEER_MAP=inject): old node id, new handle, binding file"
    for n in A B C; do echo "${OLD[$n]} ${NEW[$n]:-none} $OUT/binding-$n"; done
    echo "${OLD[E]} ${NEW[E]:-none} $OUT/binding-B"; } > "$OUT/peer-map.test-input"
  MAPARG=(--peer-map "$OUT/peer-map.test-input")
else MAPARG=(); fi

for n in $NODES; do stop "$n"; done
HOOK_FAILS=$(grep -c $'^upgrade\t.*\tFAIL\t' "$OUT/checks.tsv")
hook() { # hook VERB NODE ARGS... : one offline hook step, stdin closed, rc recorded
  local verb=$1 n=$2; shift 2
  "$HOOK" "$verb" --home "$(home_of "$n")" --data-dir "$(data_of "$n")" "$@" \
    < /dev/null > "$OUT/hook-$verb-$n.out" 2> "$OUT/hook-$verb-$n.err"; local rc=$?
  [ $rc = 0 ] || HOOK_FAILS=$((HOOK_FAILS + 1))
  check upgrade $verb-$n "$([ $rc = 0 ] && echo PASS || echo FAIL)" "rc=$rc, stdin closed: $(head -c 200 "$OUT/hook-$verb-$n.err")"; }

# A switches, reissues its shares and starts on the after build. B, C, D, E are offline.
hook switch A; hook regrant A "${MAPARG[@]}"; serve A "$AFTER"
inspect A "$AFTER" ws2 || true
A_TEAM2=$($LIB workspace "$OUT/inspect-A-ws2.json" team 2>/dev/null); A_PERS2=$($LIB workspace "$OUT/inspect-A-ws2.json" personal 2>/dev/null)
for w in team personal; do $LIB routes "$OUT/inspect-A-ws2.json" $w > "$OUT/routes-$w-after" 2>/dev/null; $LIB roles "$OUT/inspect-A-ws2.json" $w > "$OUT/roles-$w-after" 2>/dev/null; done
# Every role by name must have a successor: same role set, every root new.
for w in team personal; do
  bad=$(join -a1 -e MISSING -o 1.1,1.2,2.2 <(sort "$OUT/roles-$w-before") <(sort "$OUT/roles-$w-after") \
    | awk -v L="$OUT/routes-legacy" 'BEGIN{while((getline x < L)>0) leg[x]=1} $3=="MISSING"||($3 in leg){print $1}' | tr '\n' ' ')
  extra=$(join -v2 <(sort "$OUT/roles-$w-before") <(sort "$OUT/roles-$w-after") | awk '{print $1}' | tr '\n' ' ')
  ok=$([ -s "$OUT/roles-$w-after" ] && [ -z "$bad" ] && [ -z "$extra" ] && echo PASS || echo FAIL); [ $ok = PASS ] || SUCC=0
  check after successor-roles-$w $ok "every one of $(wc -l < "$OUT/roles-$w-before") $w roles has a successor root, by name; without one: $(wc -w <<<"$bad")${extra:+; unexpected roles: $extra}"
done
# Repeated references reuse one successor (Astra 8a0a02c9 (5)): one legacy root, one successor.
for w in team personal; do join <(sort "$OUT/roles-$w-before") <(sort "$OUT/roles-$w-after") | awk '{print $2, $3}'; done | sort -u > "$OUT/successor-map"
check after successor-map-function "$(verdict "$([ -s "$OUT/successor-map" ] && awk '{c[$1]++} END{for(k in c) if(c[k]>1) bad=1; print bad?"":1}' "$OUT/successor-map")")" "each legacy root maps to exactly one successor across A's workspaces$(note)"
# A writes while B is offline.
[ -n "$A_TEAM2" ] && add_goal A "$AFTER" "$A_TEAM2" "A team during B offline"

# B, still unswitched and alone, makes a local edit on /36, then goes offline again.
serve B "$BEFORE"; add_goal B "$BEFORE" "$B_PERS" "B personal while unswitched"; stop B
# Pin that edit by its own ids (Astra cba08259 (1)): the goal id the tool returned, and the
# commit on B's legacy personal goals collection whose data blob holds that goal as an entity.
G_UNSW=$(goal_id B "B personal while unswitched"); C_UNSW=""
mkdir -p "$OUT/blobs"
blob() { # blob TRIBLE NODE DATA_HEX -> extracts that blob from NODE's stopped pile into $OUT/blobs/NODE-DATA
  local f=$OUT/blobs/$2-$3; [ -s "$f" ] || "$1" pile blob get "$(pile_of "$2")" "blake3:$3" "$f" 2>> "$OUT/blobs/errors" || rm -f "$f"; }
while read -r _ cid _ _ _ _ data; do [ -n "$G_UNSW" ] && [ "$data" != - ] || continue
  blob "$TRIBLE_BEFORE" B "$data"; [ -s "$OUT/blobs/B-$data" ] && $LIB has_entity "$OUT/blobs/B-$data" "$G_UNSW" && { C_UNSW=$cid; break; }
done < <(records "$TRIBLE_BEFORE" B "$(cat "$OUT/compass-personal-before")" unswitched)
log "B's unswitched edit: goal ${G_UNSW:-none} commit ${C_UNSW:-not found}"

hook switch C; hook regrant C "${MAPARG[@]}"; serve C "$AFTER"
hook switch B; hook regrant B "${MAPARG[@]}"; serve B "$AFTER"   # B returns last; D, E stay offline

# --- AFTER: the checks the assembled build must pass -------------------------
declare -A SWITCHED
for n in A B C; do
  inspect "$n" "$AFTER" a0 || true
  id=$($LIB field "$OUT/inspect-$n-a0.json" node_id 2>/dev/null)
  SWITCHED[$n]=$([ -n "${NEW[$n]}" ] && [ "$id" = "${NEW[$n]}" ] && [ "$id" != "${OLD[$n]}" ] && echo 1 || echo 0)
  check after identity-$n "$([ "${SWITCHED[$n]}" = 1 ] && echo PASS || echo FAIL)" "node_id=$id prepared=${NEW[$n]:-none} old=${OLD[$n]}"
  running=$($LIB field "$OUT/inspect-$n-a0.json" runtime.services 2>/dev/null)
  check after no-manual-step-$n "$([ "$running" = running ] && [ "$HOOK_FAILS" = 0 ] && echo PASS || echo FAIL)" "services=$running after a start with stdin closed; $HOOK_FAILS hook step(s) failed, every one run with stdin closed"
  k=$(key_of "$n"); e=${k%self.key}self.ed25519.key
  check after old-key-retained-$n "$(cmp -s "$e" "$OUT/old-key-$n" && echo PASS || echo FAIL)" "self.ed25519.key byte-identical to the old self.key$([ -e "$e" ] || echo ' (absent)')"
done
SW_AB=$([ "${SWITCHED[A]}${SWITCHED[B]}" = 11 ] && echo 1 || echo 0)

# Only the recipients without a valid binding stay pending (A's regrant report).
regrant_status() { awk -v id="$1" '$1==id{print $2; exit}' "$OUT/hook-regrant-A.out" 2>/dev/null; }
for n in B C; do s=$(regrant_status "${OLD[$n]}")
  check after regrant-$n-admitted "$([ "$s" = admitted ] && echo PASS || echo FAIL)" "A's regrant reports $n (verified binding): ${s:-no line}"; done
s=$(regrant_status "${OLD[D]}"); check after regrant-D-missing-pending "$([ "$s" = pending ] && echo PASS || echo FAIL)" "A's regrant reports D (no binding): ${s:-no line}"
if [ "$PEER_MAP" = inject ]; then s=$(regrant_status "${OLD[E]}")
  check after regrant-E-conflict-pending "$([ "$s" = pending ] && echo PASS || echo FAIL)" "A's regrant reports E (binding attests another identity): ${s:-no line}"
else check after regrant-E-conflict-pending SKIP "a conflicting binding is only injectable with PQEMP_PEER_MAP=inject"; fi

inspect B "$AFTER" ws2 || true; inspect C "$AFTER" ws2 || true
B_TEAM2=$(ws_by_routes B ws2 "$OUT/routes-team-after"); B_PERS2=$(ws_by_routes B ws2 "$OUT/routes-personal-after")
C_TEAM2=$(ws_by_routes C ws2 "$OUT/routes-team-after"); C_PERS2=$(ws_by_routes C ws2 "$OUT/routes-personal-after")
seen after A-team-history A "$AFTER" "$A_TEAM2" 1 "A team before" "B team before" "C team before"
seen after A-personal-history A "$AFTER" "$A_PERS2" 1 "A personal before" "B personal before"
seen after B-team-history B "$AFTER" "$B_TEAM2" 1 "A team before" "B team before" "C team before"
seen after B-personal-history B "$AFTER" "$B_PERS2" 1 "A personal before" "B personal before"
seen after C-team-history C "$AFTER" "$C_TEAM2" 1 "A team before" "B team before" "C team before"
seen after offline-write-reaches-B B "$AFTER" "$B_TEAM2" 1 "A team during B offline"
# B's unswitched /36 edit: reconciled into the successor on both devices, or explicitly pending on B.
# Seen by its goal id on both devices now; the verdict (carried or pending, by id) comes after the records are read.
UNSW_SEEN=$( [ -n "$G_UNSW" ] && { [ -n "$B_PERS2" ] && until_sees B "$AFTER" "$B_PERS2" "$G_UNSW"; } >/dev/null && { [ -n "$A_PERS2" ] && until_sees A "$AFTER" "$A_PERS2" "$G_UNSW"; } >/dev/null && echo 1)
check after C-no-personal "$(verdict "$([ -z "$C_PERS2" ] && [ -n "$C_TEAM2" ] && echo 1)")" "C has a team workspace and none over personal's current roots$(note)"
privacy after C-cannot-read-personal C "$AFTER" "$OUT/routes-personal-after" "$OUT/routes-team-after" 1 after
privacy after C-cannot-read-legacy-personal C "$AFTER" "$OUT/routes-personal-before" <(cat "$OUT/routes-team-after" "$OUT/routes-team-before") 0 after-legacy

# Fresh edits after everyone is back, tracked by goal id: A->B (team), B->A (personal), C->A and C->B (team).
fresh() { # fresh ID WRITER WS_W TITLE READER WS_R...
  local id=$1 w=$2 ws=$3 t=$4; shift 4; local g m r ok=1 det=""
  if [ -z "$ws" ]; then check after "$id" FAIL "$w has no successor workspace to write"; return; fi
  add_goal "$w" "$AFTER" "$ws" "$t"; g=$(goal_id "$w" "$t")
  while [ $# -ge 2 ]; do r=$1; local rws=$2; shift 2
    if [ -z "$rws" ] || [ -z "$g" ]; then ok=0; det="$det $r:no-workspace-or-goal"; continue; fi
    m=$(until_sees "$r" "$AFTER" "$rws" "$g") || { ok=0; det="$det $r:missing"; }
  done
  check after "$id" "$(verdict "$([ $ok = 1 ] && [ "${SWITCHED[$w]:-0}" = 1 ] && echo 1)")" "goal ${g:-none} \"$t\" by $w${det:+;$det}$([ "${SWITCHED[$w]:-0}" = 1 ] || echo "; $w still on its old identity")$(note)"; }
fresh edit-A-to-B A "$A_TEAM2" "A team after" B "$B_TEAM2"
fresh edit-B-to-A B "$B_PERS2" "B personal after" A "$A_PERS2"
fresh edit-C-to-A-and-B C "$C_TEAM2" "C team after" A "$A_TEAM2" B "$B_TEAM2"

# /38 evidence from the live post-switch connection between A and B, read from both ends
# (Astra 8a0a02c9 (4), cba08259 (2)): exactly the /38 ALPN, exactly the ML-DSA-44 identity scheme
# (lib.py ML_DSA_44_NAMES), authenticated.
transport() { # transport ID VIEWER PEER
  local id=$1 v=$2 p=$3 pv alpn scheme authd
  inspect "$v" "$AFTER" peers || true
  pv=$($LIB peer "$OUT/inspect-$v-peers.json" "${NEW[$p]:-none}" 2>/dev/null)
  [ -n "$pv" ] || pv=$(sed -nE "s/.*peer connection node=${NEW[$p]:-none} alpn=(\S+) key_scheme=(\S+) authenticated=(\S+).*/\1 \2 \3/p" "$OUT/serve-$v.log" 2>/dev/null | tail -1)
  read -r alpn scheme authd <<<"${pv:-- - -}"
  check after "$id" "$([ -n "${NEW[$p]}" ] && echo "$($LIB transport "$EXPECT_ALPN" "$alpn" "$scheme" "$authd")" || echo FAIL)" "$v's live connection to $p's new handle ${NEW[$p]:-none}: alpn=$alpn key_scheme=$scheme authenticated=$authd (want alpn exactly $EXPECT_ALPN, key_scheme exactly ml-dsa-44 or its scheme id 4F17CEBE3E215C5FF276FBA80CD2EAC2, authenticated=true; from config_inspect.peers[] or the serve log line)"; }
transport pq-transport-A-B A B
transport pq-transport-B-A B A

# Records, read with every node stopped.
for n in A B C; do stop "$n" || true; done
for n in A B C; do for r in $(cat "$OUT/routes-legacy"); do
  records "$TRIBLE_AFTER" "$n" "$r" after | awk -v r="$r" '{print r, $2, $3, $4, $1}'; done | sort > "$OUT/legacy-$n-after"; done
d=""; for n in A B C; do
  lost=$(comm -23 "$OUT/legacy-$n-before" "$OUT/legacy-$n-after" | wc -l); nok=$(awk '$4!="ok"' "$OUT/legacy-$n-after" | wc -l)
  [ "$lost" = 0 ] && [ "$nok" = 0 ] || d="$d $n:lost=$lost,unverified=$nok"; done
check after legacy-records-unchanged "$([ -z "$d" ] && echo PASS || echo FAIL)" "every legacy record (kind, id, signer) each holder had is still there and verifies, every log line parsed (kinds after: $(kinds "$OUT"/legacy-[ABC]-after))${d:+;$d}"

# Successor compass (goals) records on each holder.
succ_compass() { role_root "$OUT/roles-$1-after" compass 2>/dev/null; }
for w in team personal; do sc=$(succ_compass $w); for n in A B C; do
  [ -n "$sc" ] && ! grep -qxF "$sc" "$OUT/routes-legacy" && records "$TRIBLE_AFTER" "$n" "$sc" succ-$w > "$OUT/succ-$w-$n" || : > "$OUT/succ-$w-$n"; done; done
# Provenance (Astra 8a0a02c9 (1), cba08259 (3)): every legacy goals commit resolves from the successor as a
# (sources=, authors=) PAIR whose author is that commit's own signer; no successor record pairs a legacy
# commit with another author. A and B independently signing the same content are two legacy commits,
# two pairs, and both must resolve; A appearing in an author set is not by itself a problem.
prov=""; for w in team personal; do lc=$(cat "$OUT/compass-$w-before"); holders=$([ $w = team ] && echo "A B C" || echo "A B")
  for n in $holders; do prov="$prov $($LIB provenance "$OUT/legacy-$n-before" "$OUT/succ-$w-$n" "$lc" "$n" "$w" | tr '\n' ' ')"; done; done
prov=$(xargs <<<"$prov")
check after provenance-original-authors "$(verdict "$([ -z "$prov" ] && echo 1)")" "every legacy goals commit is named by a successor record as a (source, author) pair with its own signer, and no legacy commit is paired with another author$([ -n "$prov" ] && echo "; $(wc -w <<<"$prov") problems, first:$(cut -d' ' -f1-4 <<<"$prov")")$(note)"
# The data blob of every successor goals record, for the id ties below.
for w in team personal; do for n in A B C; do
  while read -r _ _ _ _ _ _ data; do [ "$data" != - ] && blob "$TRIBLE_AFTER" "$n" "$data"; done < "$OUT/succ-$w-$n"; done; done
# Each fresh edit, by its goal id, is held on the receiving device in its own record (Astra cba08259 (3)):
# a record whose data blob holds that goal as an entity, not carried (no sources=), signed by the
# writer's new handle, signature ok. And no record by that handle fails verification there.
keyed() { # keyed ID WORKSPACE WRITER RECEIVERS TITLE...
  local id=$1 w=$2 wr=$3 rs=$4; shift 4; local r t g got bad="" det=""
  for t in "$@"; do g=$(goal_id "$wr" "$t")
    for r in $rs; do
      if [ -z "$g" ]; then det="$det $r:[$t]:no-goal-id"; continue; fi
      got=$($LIB keyed_tie "$OUT/succ-$w-$r" "$OUT/blobs" "${NEW[$wr]:-NONE}" "$g" "$r") && det="$det $r:${g:0:8}->$got" || { det="$det $r:${g:0:8}:$got"; bad=1; }
    done; done
  local nbad; nbad=$(for r in $rs; do awk -v k="${NEW[$wr]:-NONE}" '$3==k && $4!="ok"' "$OUT/succ-$w-$r"; done | wc -l)
  [ "$nbad" = 0 ] || { det="$det; $nbad record(s) by ${wr}'s handle fail verification"; bad=1; }
  check after "$id" "$(verdict "$([ -n "${NEW[$wr]}" ] && [ -z "${bad:-}" ] && echo 1)")" "fresh $w goals by $wr (new handle ${NEW[$wr]:-none}), each tied by goal id to its own non-carried, verified record:$det$(note)"; }
keyed keyed-edits-A-on-B team A B "A team during B offline" "A team after"
keyed keyed-edit-B-on-A personal B A "B personal after"
keyed keyed-edit-C-on-A-and-B team C "A B" "C team after"
# B's unswitched /36 edit (Astra cba08259 (1)), by its own ids: carried into the successor on both A and B
# (seen there by goal id, and a verified successor keyed-commit line names its commit in sources=), or B's
# config_inspect.migration.pending names that goal or commit. An unrelated pending entry does not count.
carried=$([ "$UNSW_SEEN" = 1 ] && [ -n "$C_UNSW" ] && $LIB carried "$OUT/succ-personal-A" "$C_UNSW" && $LIB carried "$OUT/succ-personal-B" "$C_UNSW" && echo 1)
pend=$([ -n "$G_UNSW$C_UNSW" ] && $LIB pending_names "$OUT/inspect-B-a0.json" "${G_UNSW:--}" "${C_UNSW:--}" 2>/dev/null)
allpend=$($LIB migration_pending "$OUT/inspect-B-a0.json" 2>/dev/null)
check after unswitched-edit-not-lost "$( { [ "$carried" = 1 ] && [ $SUCC = 1 ]; } || [ -n "$pend" ] && echo PASS || echo FAIL)" "B's edit made on /36 after A switched, goal ${G_UNSW:-none} commit ${C_UNSW:-unknown}: $([ "$carried" = 1 ] && echo 'carried (seen by id on A and B, commit in a successor sources= on both)' || echo "not carried (seen by id on A and B: ${UNSW_SEEN:-no}; commit in successor sources=: $({ [ -n "$C_UNSW" ] && $LIB carried "$OUT/succ-personal-A" "$C_UNSW" && echo A; } 2>/dev/null)$({ [ -n "$C_UNSW" ] && $LIB carried "$OUT/succ-personal-B" "$C_UNSW" && echo B; } 2>/dev/null))"); B's migration.pending entries naming it: ${pend:-none}$([ -n "$allpend" ] && [ -z "$pend" ] && echo " (pending list present but names neither id: $(head -c 160 <<<"$allpend"))")$(note)"
# Which successor grants actually landed (Astra b65bd065): read from A's stopped pile with the after
# trible's grant listing, independent of the regrant command's own report. D (no binding) and E
# (conflicting binding) must hold no grant on any successor root, under any of their identities;
# B and C must hold a grant on the team successors, so an empty listing can't pass.
succ_roots=$(cat "$OUT/routes-team-after" "$OUT/routes-personal-after" 2>/dev/null | sort -u | grep -vxFf "$OUT/routes-legacy")
: > "$OUT/grants-A"; glist=ok
for r in $succ_roots; do f=$OUT/grantlog-A-$(echo "$r" | cut -c8-19)
  "$TRIBLE_AFTER" pile collection grants "$(pile_of A)" "$r" --long > "$f" 2> "$f.err" || glist="failed: $(head -c 120 "$f.err")"
  $LIB grants "$f" 2>/dev/null | awk -v r="$r" '{print r, $0}' >> "$OUT/grants-A"; done
[ -n "$succ_roots" ] || glist="no successor roots"
holds() { awk -v k="$1" '$2==k && $5=="ok"' "$OUT/grants-A" | grep -c .; }  # verified grants naming subject K
team_succ=$(grep -vxFf "$OUT/routes-legacy" "$OUT/routes-team-after" 2>/dev/null | grep -c .)
nB=$(holds "${NEW[B]:-NONE}"); nC=$(holds "${NEW[C]:-NONE}")
gnote="listing: $glist; B's new handle holds $nB verified grant(s), C's $nC, over $team_succ team successor roots"
for who in D E; do ids="${OLD[$who]} ${NEW[$who]:-}"; landed=""
  for k in $ids; do c=$(awk -v k="$k" '$2==k' "$OUT/grants-A" | grep -c .); [ "$c" = 0 ] || landed="$landed ${k:0:8}:$c"; done
  check after grants-$who-none "$(verdict "$([ "$glist" = ok ] && [ "$nB" -gt 0 ] && [ "$nC" -gt 0 ] && [ -z "$landed" ] && echo 1)")" "no successor grant on A names $who ($([ $who = D ] && echo 'missing binding' || echo 'conflicting binding'); ids: $(for k in $ids; do printf '%s ' "${k:0:8}"; done)); landed:${landed:- none}; $gnote$(note)"
done
nold=""; for f in "$OUT"/succ-*-[ABC]; do awk -v a="${OLD[A]}" -v b="${OLD[B]}" -v c="${OLD[C]}" '$3==a||$3==b||$3==c' "$f" | grep -q . && nold="$nold $(basename "$f")"; done
check after no-ed25519-in-successors "$(verdict "$([ -z "$nold" ] && [ -s "$OUT/succ-team-A" ] && echo 1)")" "no successor goals record is signed by an old Ed25519 key${nold:+; found in$nold}$([ -s "$OUT/succ-team-A" ] || echo '; no successor records read')$(note)"

pass=$(grep -c $'\tPASS\t' "$OUT/checks.tsv"); fail=$(grep -c $'\tFAIL\t' "$OUT/checks.tsv"); skip=$(grep -c $'\tSKIP\t' "$OUT/checks.tsv")
log "done: $pass PASS, $fail FAIL, $skip SKIP (checks in $OUT/checks.tsv)"
[ "$fail" = 0 ]

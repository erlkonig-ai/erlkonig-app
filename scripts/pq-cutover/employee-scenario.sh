#!/bin/bash
# employee-scenario.sh -- one employee's two devices (A, B) and a colleague (C)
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
declare -A PORT=([A]=47101 [B]=47102 [C]=47103)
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
    --json "$json" --output json > "$out" 2> "$out.err" < /dev/null || return 2
  $LIB text "$out" > "$out.txt"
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

authors() { # authors TRIBLE NODE ROOT -> sorted distinct "signer(lowercase) signature-state" of records naming ROOT in NODE's pile
  local f; f=$OUT/log-$2-$(echo "$3" | cut -c8-19)-$(basename "$1" | head -c 12)
  "$1" pile collection log "$(pile_of "$2")" "$3" --limit 0 --long > "$f" 2> "$f.err"
  sed -nE 's/.* signer=([0-9A-Fa-f]{64}) +signature=([a-z]+).*/\1 \2/p' "$f" | tr 'A-F' 'a-f' | sort -u
}

# =============================================================================
preflight
log "before=$BEFORE ($(sha256sum "$BEFORE" | cut -c1-12)) after=$AFTER ($(sha256sum "$AFTER" | cut -c1-12)) hook=$HOOK peer_map=$PEER_MAP"

# --- BEFORE: build the state on today's release ------------------------------
for n in A B C; do first_start "$n" || { check before up-$n FAIL "node $n did not start"; exit 1; }
  inspect "$n" "$BEFORE" b0; done
declare -A OLD
for n in A B C; do OLD[$n]=$($LIB field "$OUT/inspect-$n-b0.json" node_id); cp -p "$(key_of "$n")" "$OUT/old-key-$n"; done
log "old node ids: A=${OLD[A]} B=${OLD[B]} C=${OLD[C]}"

for label in team personal; do
  inspect A "$BEFORE" create
  call A "$BEFORE" config_create_workspace "{\"observation\":\"$(observation A create)\",\"label\":\"$label\"}" "$OUT/create-$label.json" \
    || { check before create-$label FAIL "$(cat "$OUT/create-$label.json.txt" "$OUT/create-$label.json.err")"; exit 1; }
done
inspect A "$BEFORE" ws
WS_TEAM=$($LIB workspace "$OUT/inspect-A-ws.json" team); WS_PERS=$($LIB workspace "$OUT/inspect-A-ws.json" personal)
$LIB routes "$OUT/inspect-A-ws.json" team > "$OUT/routes-team-before"; $LIB routes "$OUT/inspect-A-ws.json" personal > "$OUT/routes-personal-before"
log "A team=$WS_TEAM ($(wc -l < "$OUT/routes-team-before") roots) personal=$WS_PERS ($(wc -l < "$OUT/routes-personal-before") roots)"

add_goal A "$BEFORE" "$WS_TEAM" "A team before"; add_goal A "$BEFORE" "$WS_PERS" "A personal before"

share() { inspect A "$BEFORE" share
  call A "$BEFORE" config_share_workspace "{\"observation\":\"$(observation A share)\",\"workspace\":\"$1\",\"recipient\":\"$2\",\"access\":\"read_write\"}" "$OUT/share-$3.json"; }
share "$WS_TEAM" "${OLD[B]}" team-B && share "$WS_TEAM" "${OLD[C]}" team-C && share "$WS_PERS" "${OLD[B]}" personal-B \
  || { check before share FAIL "$(cat "$OUT"/share-*.json.txt 2>/dev/null | tail -3)"; exit 1; }

enroll() { # enroll NODE COUNT LABELPREFIX
  local n=$1 rows; rows=$(pending_until "$n" "$2") || { check before discover-$n FAIL "pending shares after ${WAIT}s: ${rows:-none}"; return 1; }
  local i=0 anchor roots
  while read -r anchor roots; do i=$((i+1))
    inspect "$n" "$BEFORE" enroll
    local arr; arr=$(printf '"%s",' $roots); arr="[${arr%,}]"
    call "$n" "$BEFORE" config_enroll_pending_share "{\"observation\":\"$(observation "$n" enroll)\",\"anchor\":\"$anchor\",\"roots\":$arr,\"label\":\"$3-$anchor\"}" "$OUT/enroll-$n-$i.json" \
      || { check before enroll-$n FAIL "$(cat "$OUT/enroll-$n-$i.json.txt")"; return 1; }
  done <<<"$rows"
}
enroll B 2 shared && enroll C 1 shared || exit 1
# Labels on the recipients are "shared-<anchor>"; find which one is team by its routes.
ws_by_routes() { $LIB workspace_by_roots "$OUT/inspect-$1-$2.json" "$3" 2>/dev/null; } # NODE INSPECT_TAG ROUTES_FILE
inspect B "$BEFORE" ws; inspect C "$BEFORE" ws
B_TEAM=$(ws_by_routes B ws "$OUT/routes-team-before"); B_PERS=$(ws_by_routes B ws "$OUT/routes-personal-before")
C_TEAM=$(ws_by_routes C ws "$OUT/routes-team-before"); C_PERS=$(ws_by_routes C ws "$OUT/routes-personal-before")
log "B team=$B_TEAM personal=$B_PERS; C team=$C_TEAM personal=${C_PERS:-none}"

add_goal B "$BEFORE" "$B_TEAM" "B team before"; add_goal B "$BEFORE" "$B_PERS" "B personal before"
add_goal C "$BEFORE" "$C_TEAM" "C team before"

m=$(until_sees A "$BEFORE" "$WS_TEAM" "A team before" "B team before" "C team before"); check before A-team "$([ -z "$m" ] && echo PASS || echo FAIL)" "A sees team records of A, B, C${m:+; missing$m}"
m=$(until_sees A "$BEFORE" "$WS_PERS" "A personal before" "B personal before"); check before A-personal "$([ -z "$m" ] && echo PASS || echo FAIL)" "A sees personal records of A, B${m:+; missing$m}"
m=$(until_sees B "$BEFORE" "$B_TEAM" "A team before" "B team before" "C team before"); check before B-team "$([ -z "$m" ] && echo PASS || echo FAIL)" "B sees team records of A, B, C${m:+; missing$m}"
m=$(until_sees B "$BEFORE" "$B_PERS" "A personal before" "B personal before"); check before B-personal "$([ -z "$m" ] && echo PASS || echo FAIL)" "B sees personal records of A, B${m:+; missing$m}"
m=$(until_sees C "$BEFORE" "$C_TEAM" "A team before" "B team before" "C team before"); check before C-team "$([ -z "$m" ] && echo PASS || echo FAIL)" "C sees team records of A, B, C${m:+; missing$m}"
check before C-no-personal "$([ -z "$C_PERS" ] && echo PASS || echo FAIL)" "C has no workspace over personal's roots"
call C "$BEFORE" config_list_collections '{}' "$OUT/collections-C-before.json"
leak=$(comm -12 <(sort "$OUT/routes-personal-before") <($LIB readable "$OUT/collections-C-before.json" | sort))
check before C-cannot-read-personal "$([ -z "$leak" ] && echo PASS || echo FAIL)" "C is admitted to READ none of personal's roots${leak:+; leaked $leak}"

# Writers stopped, then authors of the history as it stands (the legacy record stream).
for n in A B C; do stop "$n"; done
for n in A B C; do for r in $(cat "$OUT/routes-team-before" "$OUT/routes-personal-before"); do
  authors "$TRIBLE_BEFORE" "$n" "$r" | sed "s/^/$r /" ; done > "$OUT/authors-$n-before"; done
nb=$(sort -u "$OUT"/authors-*-before | awk '{print $2}' | sort -u | tr '\n' ' ')
want=$(printf '%s\n' "${OLD[A]}" "${OLD[B]}" "${OLD[C]}" | sort | tr '\n' ' ')
bad=$(cat "$OUT"/authors-*-before | awk '$3 != "ok"' | head -3)
check before authors "$([ "$nb" = "$want" ] && [ -z "$bad" ] && echo PASS || echo FAIL)" "signers of the shared history are exactly A, B, C's old keys, all signatures ok (got: ${nb:-none}${bad:+; unverified: $bad})"

# --- UPGRADE: the employee path, through the hook ----------------------------
# prepare: every device, while /36 still runs, makes its new identity and an
# old-key-attested binding (Astra 8de22b41). Nodes are running for this step.
for n in A B C; do serve "$n" "$BEFORE"; done
declare -A NEW
for n in A B C; do
  "$HOOK" prepare --home "$(home_of "$n")" --data-dir "$(data_of "$n")" --url "$(url_of "$n")" \
    --out "$OUT/binding-$n" < /dev/null > "$OUT/hook-prepare-$n.out" 2> "$OUT/hook-prepare-$n.err"; rc=$?
  NEW[$n]=$(grep -oE '^[0-9a-f]{64}$' "$OUT/hook-prepare-$n.out" | head -1)
  check upgrade prepare-$n "$([ $rc = 0 ] && [ -n "${NEW[$n]}" ] && [ -s "$OUT/binding-$n" ] && echo PASS || echo FAIL)" "rc=$rc new=${NEW[$n]:-none} binding=$([ -s "$OUT/binding-$n" ] && echo present || echo absent): $(head -c 200 "$OUT/hook-prepare-$n.err")"
done
if [ "$PEER_MAP" = inject ]; then
  # TEST INPUT: the scenario, not the app, hands each owner its peers' prepared
  # bindings. With PQEMP_PEER_MAP=app this file is not written, and the app must
  # obtain and verify the bindings itself.
  { echo "# TEST INPUT (employee-scenario.sh, PQEMP_PEER_MAP=inject): old node id, new handle, binding file"
    for n in A B C; do echo "${OLD[$n]} ${NEW[$n]:-none} $OUT/binding-$n"; done; } > "$OUT/peer-map.test-input"
  MAPARG=(--peer-map "$OUT/peer-map.test-input")
else MAPARG=(); fi

for n in A B C; do stop "$n"; done
HOOK_FAILS=$(grep -c $'^upgrade\t.*\tFAIL\t' "$OUT/checks.tsv")
hook() { # hook VERB NODE ARGS... : one offline hook step, stdin closed, rc recorded
  local verb=$1 n=$2; shift 2
  "$HOOK" "$verb" --home "$(home_of "$n")" --data-dir "$(data_of "$n")" "$@" \
    < /dev/null > "$OUT/hook-$verb-$n.out" 2> "$OUT/hook-$verb-$n.err"; local rc=$?
  [ $rc = 0 ] || HOOK_FAILS=$((HOOK_FAILS + 1))
  check upgrade $verb-$n "$([ $rc = 0 ] && echo PASS || echo FAIL)" "rc=$rc, stdin closed: $(head -c 200 "$OUT/hook-$verb-$n.err")"; }
# A switches, reissues its shares and starts on the after build while B stays
# offline; then C; B last, returning from offline.
for n in A C B; do hook switch "$n"; hook regrant "$n" "${MAPARG[@]}"; serve "$n" "$AFTER"; done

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

inspect A "$AFTER" ws2 || true
A_TEAM2=$($LIB workspace "$OUT/inspect-A-ws2.json" team 2>/dev/null); A_PERS2=$($LIB workspace "$OUT/inspect-A-ws2.json" personal 2>/dev/null)
$LIB routes "$OUT/inspect-A-ws2.json" team > "$OUT/routes-team-after" 2>/dev/null; $LIB routes "$OUT/inspect-A-ws2.json" personal > "$OUT/routes-personal-after" 2>/dev/null
SUCC=1
for w in team personal; do
  same=$(comm -12 "$OUT/routes-$w-before" "$OUT/routes-$w-after" | grep -c .)
  ok=$([ -s "$OUT/routes-$w-after" ] && [ "$same" = 0 ] && echo PASS || echo FAIL); [ $ok = PASS ] || SUCC=0
  check after successor-routes-$w $ok "A's $w routes all moved to successor collections ($same of $(grep -c . "$OUT/routes-$w-after") still legacy)"
done
# Without successor routes every "after" observation below is of the legacy
# collections: it is still run and its observation recorded, but it cannot pass.
NOSUCC="no successor collections, so this observed the LEGACY routes"
verdict() { # verdict OBSERVED_OK -> PASS only with successor routes
  if [ "$1" = 1 ] && [ $SUCC = 1 ]; then echo PASS; else echo FAIL; fi; }
note() { [ $SUCC = 1 ] || echo "; $NOSUCC"; }
inspect B "$AFTER" ws2 || true; inspect C "$AFTER" ws2 || true
B_TEAM2=$(ws_by_routes B ws2 "$OUT/routes-team-after"); B_PERS2=$(ws_by_routes B ws2 "$OUT/routes-personal-after")
C_TEAM2=$(ws_by_routes C ws2 "$OUT/routes-team-after"); C_PERS2=$(ws_by_routes C ws2 "$OUT/routes-personal-after")
history() { # history ID NODE WS TITLE...
  local id=$1 n=$2 ws=$3; shift 3; local m
  if [ -z "$ws" ]; then check after "$id" FAIL "$n has no workspace over A's current routes"; return; fi
  m=$(until_sees "$n" "$AFTER" "$ws" "$@")
  check after "$id" "$(verdict "$([ -z "$m" ] && echo 1)")" "$n sees: $(IFS='|'; echo "$*")${m:+; missing$m}$(note)"; }
history A-team-history A "$A_TEAM2" "A team before" "B team before" "C team before"
history A-personal-history A "$A_PERS2" "A personal before" "B personal before"
history B-team-history B "$B_TEAM2" "A team before" "B team before" "C team before"
history B-personal-history B "$B_PERS2" "A personal before" "B personal before"
history C-team-history C "$C_TEAM2" "A team before" "B team before" "C team before"
check after C-no-personal "$(verdict "$([ -z "$C_PERS2" ] && echo 1)")" "C has no workspace over personal's current roots$(note)"
call C "$AFTER" config_list_collections '{}' "$OUT/collections-C-after.json" || true
leak=$(comm -12 <(sort "$OUT/routes-personal-after" 2>/dev/null) <($LIB readable "$OUT/collections-C-after.json" 2>/dev/null | sort))
check after C-cannot-read-personal "$(verdict "$([ -z "$leak" ] && echo 1)")" "C is admitted to READ none of personal's current roots${leak:+; leaked $leak}$(note)"
leak=$(comm -12 <(sort "$OUT/routes-personal-before") <($LIB readable "$OUT/collections-C-after.json" 2>/dev/null | sort))
check after C-cannot-read-legacy-personal "$([ -z "$leak" ] && echo PASS || echo FAIL)" "C still READs none of personal's legacy roots${leak:+; leaked $leak}"

# A fresh cross-device edit after the upgrade, each way, from the switched identities.
if [ -n "$A_TEAM2" ] && [ -n "$B_TEAM2" ] && [ -n "$A_PERS2" ] && [ -n "$B_PERS2" ]; then
  add_goal A "$AFTER" "$A_TEAM2" "A team after"; add_goal B "$AFTER" "$B_PERS2" "B personal after"
  sw=$([ "${SWITCHED[A]}${SWITCHED[B]}" = 11 ] && echo 1 || echo 0)
  m=$(until_sees B "$AFTER" "$B_TEAM2" "A team after")
  check after edit-A-to-B "$(verdict "$([ -z "$m" ] && [ $sw = 1 ] && echo 1)")" "A's new team edit reaches B${m:+; missing$m}$([ $sw = 1 ] || echo '; A or B still on its old identity')$(note)"
  m=$(until_sees A "$AFTER" "$A_PERS2" "B personal after")
  check after edit-B-to-A "$(verdict "$([ -z "$m" ] && [ $sw = 1 ] && echo 1)")" "B (offline while A upgraded) gets a new personal edit to A${m:+; missing$m}$([ $sw = 1 ] || echo '; A or B still on its old identity')$(note)"
else
  check after edit-A-to-B FAIL "no common workspace to edit"; check after edit-B-to-A FAIL "no common workspace to edit"
fi

# Authors: the legacy record stream keeps its signers; new records are signed by new handles.
for n in A B C; do stop "$n" || true; done
for n in A B C; do for r in $(cat "$OUT/routes-team-before" "$OUT/routes-personal-before"); do
  authors "$TRIBLE_AFTER" "$n" "$r" | sed "s/^/$r /"; done > "$OUT/authors-$n-after-legacy"; done
d=$(for n in A B C; do diff <(sort "$OUT/authors-$n-before") <(sort "$OUT/authors-$n-after-legacy") >/dev/null || echo "$n"; done | tr '\n' ' ')
check after legacy-authors-unchanged "$([ -z "$d" ] && echo PASS || echo FAIL)" "each holder's legacy record stream still verifies with the same signers${d:+; differs on $d}"
newsig=""; for r in $(cat "$OUT/routes-team-after" 2>/dev/null); do newsig="$newsig $(authors "$TRIBLE_AFTER" B "$r" | tr '\n' ' ')"; done
check after edit-signed-by-new-handle "$([ -n "${NEW[A]}" ] && grep -q "${NEW[A]}" <<<"$newsig" && echo PASS || echo FAIL)" "B holds team successor records signed by A's new handle ${NEW[A]:-none}"
nold=""; for r in $(cat "$OUT/routes-team-after" "$OUT/routes-personal-after" 2>/dev/null); do for n in A B C; do
  authors "$TRIBLE_AFTER" "$n" "$r" | grep -qE "^(${OLD[A]}|${OLD[B]}|${OLD[C]}) " && nold="$nold $n:$r"; done; done
check after no-ed25519-in-successors "$(verdict "$([ -z "$nold" ] && echo 1)")" "no record on the current routes is signed by an old Ed25519 key${nold:+; found on $(wc -w <<<"$nold") node:root pairs}$(note)"
check after build-differs "$([ "$(sha256sum < "$AFTER")" != "$(sha256sum < "$BEFORE")" ] && echo PASS || echo FAIL)" "the after build is not the /36 release (sync over /38 is by construction of that build, not observed here)"

pass=$(grep -c $'\tPASS\t' "$OUT/checks.tsv"); fail=$(grep -c $'\tFAIL\t' "$OUT/checks.tsv")
log "done: $pass PASS, $fail FAIL (checks in $OUT/checks.tsv)"
[ "$fail" = 0 ]

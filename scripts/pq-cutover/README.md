# Employee upgrade scenario (post-quantum cutover, goal a5fcb3bb)

This directory holds a harness and fixture, not a cutover tool. It runs real
Erlkönig app nodes on scratch keys and piles in a private network namespace. It
never touches a live node, pile, key or device.

## Two scenarios, kept apart

| | Employee path (this directory) | Colony rehearsal (DESIGN.md §3, C1–C7) |
|---|---|---|
| Who | one person's devices (laptop A, second device B) and a colleague C | managed colony hosts |
| Driven by | each app, on its own device | the SSH coordinator, journals, manifest digest M |
| New identity | each device prepares its own while its old key can still attest the old→new binding | the coordinator stages it per host |
| Rights | the owner reissues to recipients whose binding it has verified; a missing or conflicting binding leaves only that recipient pending | manifest-driven |
| Online | A upgrades while B is offline; B returns later | coordinated window |

Only the employee path is here (Astra's design answer 8de22b41). Nothing in
`employee-scenario.sh` uses the coordinator, journals or the manifest.

## Files

- `sandbox.sh SCRATCH CMD...` runs CMD as liora in netns `pqemp-firod`, which holds only `lo` and a multicast dummy `d0` and has no route out. CMD runs in a capped transient system unit under bwrap. Every live pile, key, app and Orient path is covered with tmpfs, and so is `/run/user/1000`, so there is no session bus. The environment is rebuilt from `env -i`, so no `TRIBLESPACE_*`, `PILE` or `PERSONA` reaches it. Each sudo call is appended to the lane's `receipts/sudo.log`.
- `employee-scenario.sh` is the driver. It refuses to run unless its isolation preflight passes.
- `hook-unavailable.sh` is the placeholder upgrade hook. On /36 every verb refuses with exit code 3.
- `lib.py` holds JSON helpers over `erlkonig call --output json` results, and the pure decisions of the checks changed after Astra's re-review (record parsing, goal-to-commit ties, provenance pairs, transport, pending-by-id, grant listing).
- `selftest.sh` runs those decisions on fabricated inputs: each legitimate case green, each planted break red. On /36 the checks are red anyway, so this is where they show they discriminate. It needs no netns and touches no pile.

Bash rather than a Rust test, because the scenario has to exercise the shipped
binaries unchanged. The before build, the after build and the hook are
swapped in by path, and the "after" checks only observe what a user would
observe: tool output and the records in each pile.

## Network namespace (sudo, one-time; record every command)

```
sudo ip netns add pqemp-firod
sudo ip -n pqemp-firod link set lo up
sudo ip -n pqemp-firod link add d0 type dummy
sudo ip -n pqemp-firod addr replace 10.77.0.1/24 dev d0
sudo ip -n pqemp-firod link set d0 multicast on up
# afterwards
sudo ip netns del pqemp-firod; ip netns list; systemctl list-units 'pqemp-*' --all
```

No veth, no host routing, forwarding or firewall change, and nothing listens
outside the namespace. The live owner's 127.0.0.1:41773 is the host's
loopback, which the namespace cannot reach. The preflight checks this before
any node starts.

## Running

```
sandbox.sh /home/liora/lanes/<lane>/run DIR/employee-scenario.sh
# with an assembled build:
sandbox.sh RUN /usr/bin/env PQEMP_AFTER=/path/erlkonig PQEMP_TRIBLE_AFTER=/path/trible \
    PQEMP_HOOK=/path/pq-upgrade-hook DIR/employee-scenario.sh
```

Results go to `RUN/out/checks.tsv`, one line per check in the form `phase id PASS|FAIL detail`.
Everything else lands in `RUN/out` as well: each tool call's JSON, the serve logs, the
`trible pile collection log` dumps and the hook output.

`PQEMP_PEER_MAP=inject` is the default. The scenario hands each owner a file
`peer-map.test-input` listing old node id, new handle and binding file for
every peer. **That file is a test input, not product behaviour.** With
`PQEMP_PEER_MAP=app` the file is not written, and the "after" checks pass only
if the ordinary app obtains and verifies the bindings itself (Astra's real flow).

## Design answers this harness assumes (Astra 8a0a02c9)

- **Where the migration lives.** It lives in the app's ordinary upgrade or startup path. The hook CLI drives that same code; it is not a separate migration tool.
- **Inventory.** The inventory is the named workspace routes. Each old role maps to a successor of the same role name, and a legacy root referenced more than once reuses one successor (`successor-map-function`).
- **Authorship.** The adopter signs only the act of adoption. Original authors stay with the retained /36 commits, and history display resolves carried content against its source commits, of which there may be several.
- **No bridge.** There is no live /36↔/38 bridge. An edit made by a device that hasn't switched must end up reconciled into the successor or shown as explicitly pending, never silently lost.

## Steps

Nodes:
- A and B are one employee's laptop and second device.
- C is a colleague.
- D and E are colleagues on `team` who exist so that a missing binding (D) and a conflicting binding (E) can be tested.

Before, on the /36 release (each node with its own HOME, data dir and Ed25519 key):

1. A–E start one at a time, first on 41773 inside the namespace. Each is then moved to its own port, 47101–47105, and restarted.
2. A creates workspaces `team` and `personal`, and adds a goal to each.
3. A shares `team` read-write with B, C, D and E, and `personal` with B. A's config collection stays private to A.
4. B, C, D and E find the pending shares over mDNS on `d0` and enroll. Config writes retry on a stale observation.
5. B writes to `team` and `personal`, and C writes to `team`. So A and B each hold records the other wrote and they received by sync.
6. Before checks: every holder sees every title. C sees only `team`. One `config_list_collections` response must parse, show C reading team roots, and show C reading no `personal` root.
7. All nodes stop. Every legacy record is captured per holder as root, commit id, signer and signature status (`trible pile collection log --long`).

Upgrade, the employee path:

1. All nodes run /36. `prepare` runs on A, B, C and E. D never prepares, so its binding is **missing**.
2. In inject mode the peer map gives E B's binding, which is a **conflicting** binding.
3. All nodes stop. A runs `switch` and `regrant`, then starts on the after build. B, C, D and E are offline.
4. A writes to `team` (**a write during B's offline interval**).
5. B, still unswitched and with no peer on its protocol, starts on /36, makes a local edit to `personal`, and stops (**the no-bridge variant**).
6. C runs `switch` and `regrant` and starts. Then B does the same, returning last. D and E stay offline.

After: the checks below, then fresh edits A→B, B→A and C→A+B, tracked by goal id. Finally every record is read with the nodes stopped.

## Checks

| id | what must hold |
|---|---|
| `identity-N`, `old-key-retained-N`, `no-manual-step-N` | runs as the prepared identity; old key kept byte-identical as `self.ed25519.key`; services run and every hook step succeeded with stdin closed |
| `successor-roles-{team,personal}` | **every** role of the workspace, by name, has a root that is not any legacy root; no role is added or lost |
| `successor-map-function` | each legacy root maps to exactly one successor |
| `regrant-{B,C}-admitted`, `regrant-D-missing-pending`, `regrant-E-conflict-pending` | A's regrant report: only recipients with a missing or conflicting binding are pending (the conflict case is SKIP in app mode) |
| `grants-D-none`, `grants-E-none` | independent of that report: the after trible's grant listing over every successor root in A's stopped pile names no grant for D's or E's old id or E's prepared handle, and B's and C's new handles each hold a verified grant (so an empty listing can't pass). Limit: a grant to B's new handle made because of E's conflicting line is indistinguishable from B's own |
| `{A,B,C}-*-history` | A and B see their whole history under the successor routes, and C sees the team history |
| `offline-write-reaches-B` | A's write made while B was offline is visible to B after it returns |
| `unswitched-edit-not-lost` | B's /36 edit made after A switched is pinned by its goal id (from `goals_add`) and its commit id (the record on B's legacy goals collection whose data blob holds that goal as an entity). Then either it is carried (seen by goal id on A and B, and a successor goals record on each names that commit in `sources=` on a `keyed-commit` line with `signature=ok`), or an entry of B's `config_inspect.migration.pending` names that goal or commit. Any other pending entry does not count |
| `C-no-personal`, `C-cannot-read-personal`, `C-cannot-read-legacy-personal` | one successful, well-formed `config_list_collections` response shows C reading team roots and no `personal` root, successor or legacy |
| `edit-A-to-B`, `edit-B-to-A`, `edit-C-to-A-and-B` | each fresh edit, found by its goal id, reaches each reader through a switched writer |
| `pq-transport-A-B`, `pq-transport-B-A` | A's live connection to B's new handle, and B's to A's: ALPN exactly `PQEMP_EXPECT_ALPN` (default `/triblespace/pile-sync/38`, triblespace-net protocol.rs:77 `PILE_SYNC_ALPN` on the /38 line), `key_scheme` exactly `ml-dsa-44` or its scheme id `4F17CEBE3E215C5FF276FBA80CD2EAC2` (triblespace-core `SCHEME_ML_DSA_44`), `authenticated=true` |
| `legacy-records-unchanged` | every legacy record (kind, id, signer) each holder had is still there, and all of them verify. Every line of `collection log` is read: any record kind is parsed by its shape (`<kind> <64 hex> key=value...`), and a line that is neither a header nor a record (for example a truncation notice) counts as an unverified record, so it fails. The detail names the kinds seen |
| `provenance-original-authors` | every legacy goals commit appears in some successor `keyed-commit` line with `signature=ok` as a (`sources=`, `authors=`) pair, matched by position, whose author is that commit's own signer; no successor record pairs a legacy commit with any other author. If A and B independently signed the same content, those are two legacy commits and both pairs must resolve: A in an author set is not a problem by itself |
| `keyed-edits-*` | for each fresh edit, by its goal id: the receiver holds a record whose data blob (`trible pile blob get`) has that goal id as the entity of a trible (64-byte aligned), not carried (no `sources=`), signed by the writer's new handle, `signature=ok`; and no record by that handle fails verification there |
| `no-ed25519-in-successors` | no successor goals record is signed by an old Ed25519 key |

On /36, every check that needs successor collections is failed with "no successor collections". It can't pass on the legacy routes.

## The hook, and what the after build must expose

The hook is one executable, `PQEMP_HOOK`, called with a verb. Stdin is always `/dev/null`: a hook that needs a password or answer fails the scenario. Exit 0 means done; anything else is recorded as FAIL with the hook's stderr.

```
HOOK prepare --home H --data-dir D --url URL --out BINDING
    The node is RUNNING on the before build at URL. Create the device's new
    typed identity in H's custody, never printing the private key to stdout. Write the
    old->new binding attested by the old key to BINDING. Print the new handle
    as one line of 64 lowercase hex; config_inspect.node_id must equal it after the switch.
HOOK switch --home H --data-dir D
    The node is STOPPED. Make the new identity the node's own, and keep the old key
    byte-identical as H/.local/share/triblespace/custody/self.ed25519.key. Give
    every named workspace route a successor by role, reusing one successor
    per legacy root, and carry the legacy content in. Leave legacy collections as they are.
HOOK regrant --home H --data-dir D [--peer-map FILE]
    The node is STOPPED and has switched. As owner, reissue each share on the successors
    to recipients whose binding verifies against their old identity. Print one
    line per recipient: "<old node id hex> admitted <new handle>" or
    "<old node id hex> pending <reason>". A missing or conflicting binding
    leaves only that recipient pending. FILE (inject mode only) has lines
    "old_node_id new_handle binding_path" and is a TEST INPUT.
```

The after build must then start with `erlkonig serve --data-dir D` (HOME=H), with no further step, and expose the following:

- **Provenance.** `trible pile collection log --long` on a successor prints, on each carried record, `sources=<legacy commit id>[,...]` and `authors=<original signer>[,...]`. Fresh records print neither. `sources=` and `authors=` on keyed-commit lines are resolved, not recorded: `log` finds every verified legacy COMMIT in another collection over the identical (data, metadata) pair through Core's `migration::resolve_sources`. A keyed commit records no provenance itself. `log` prints the resolved pairs on an INVALID keyed commit too, because the line says INVALID; the scenario counts pairs only from `keyed-commit` lines with `signature=ok`, never from an INVALID or attach line (Astra 76fef282 (2)). Content asserted independently and identically elsewhere also appears as a source, which is the intended reading (Astra 8a0a02c9: "there may be several").
- **Explicit pending state.** `config_inspect.migration.pending` is a non-empty list naming edits that couldn't be carried, such as an unswitched device's /36 edits. Each entry must name the goal id or the commit id it is about (any field; the check searches the entry). It is absent or empty when nothing is pending.
- **Keyed records in the log.** On the /38 line (sim39 46117ba2) `trible pile collection log` prints only commit, merge, derive and attach records (collection.rs ~2036-2073), not keyed commits. The after trible must print every keyed record of the collection as `<kind>  <64 hex>  data=<handle>  ...  signer=<handle>  signature=ok|INVALID(...)`, with `sources=` and `authors=` on carried ones. Built on triblespace lane/pq-cli-log-20261208 (0bb169dd over 25be5a77): `keyed-commit  <ID>  data=<h>  meta=<h>  signer=<key blob handle>  scheme=ml-dsa-44|ed25519|unavailable|malformed|unknown  signature=ok|INVALID (<core error>)  [sources=<ID>,...  authors=<Ed25519 PK>,...]` and `keyed-attach  <ID>  node=<h>  attachment=<h>  signer=<h>  scheme=..  signature=..`. The header counts keyed-commits= and keyed-attaches=. On keyed lines signer= is the key-blob handle; on legacy lines it stays the raw Ed25519 key.
- **Grant listing.** `trible pile collection grants PILE ROOT --long` (read-only) prints each capability grant on ROOT as `grant  <64 hex proof id>  subject=<handle>  access=read|write  signer=<handle>  signature=ok|INVALID(...)`. No such verb exists on the /38 line yet; the name and shape are this harness's proposal.
- **Transport evidence.** `config_inspect.peers[]` lists live connections as `{node_id, alpn, key_scheme, authenticated}`, with `alpn` the negotiated protocol string and `key_scheme` the peer's authenticated identity scheme by name. As an alternative, the serve log carries a line `peer connection node=<hex> alpn=<protocol> key_scheme=<scheme> authenticated=true`.

## Result on /36 (`receipts-36/`, r9 aa3dfcce CLI, trible 1394c026, 2026-12-08, after Astra's re-review cba08259/b65bd065)

**Before: 8 of 8 PASS.** The legacy streams hold 13 records across A, B and C, every log line parsed (kinds: commit=13), with signers exactly the three old keys, all verifying. C's single collections listing shows 37 team roots readable and no `personal` root.

**Upgrade: all 10 hook steps FAIL** (the placeholder exits 3).

**After: 37 of 39 FAIL**, each because no successor exists yet ("no successor collections", "new handle none", "no successor roots", absent `peers` or `migration`). The same 2 invariants pass on real data: `C-cannot-read-legacy-personal` and `legacy-records-unchanged` (kinds after: commit=26). B's unswitched /36 edit was pinned to its goal and its exact legacy commit, and seen by goal id on A and B. The check still fails, because no successor record carries that commit and nothing is pending. Seeing the edit alone can't pass.

**Discrimination: `selftest.sh`, 28 of 28 as expected** (`receipts-36/selftest.txt`). For each changed check the legitimate case is green and every planted break is red:
- an unrelated pending recipient;
- a successor carrying only another commit;
- a `/38/` substring expectation, a negotiated `/36`, a longer ALPN containing `/38`, `ml-dsa-65`, `ed25519`, and an unauthenticated connection;
- a carried, old-key, invalid or other-goal record, and a goal id only in a value position. This includes the case the old count check passed: two fresh records by the writer, neither holding the goal;
- B's commit attributed to A, an uncarried commit, and unpaired sources/authors (while A and B independently signing the same content passes); pairs only on an INVALID keyed commit or on an attach line, for both provenance and carried;
- a truncated log listing and an empty grant listing.

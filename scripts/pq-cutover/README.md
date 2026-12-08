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
- `lib.py` holds JSON helpers over `erlkonig call --output json` results.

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

## Steps

Before, on the /36 release (each node with its own HOME, data dir and Ed25519 key):

1. A, B and C start one at a time, first on 41773 inside the namespace. Each is then moved to 47101, 47102 or 47103 with `config_set_settings` and restarted.
2. A creates workspaces `team` and `personal`, and adds a goal to each.
3. A shares `team` read-write with B and C, and `personal` read-write with B. A's config collection stays private to A.
4. B and C wait for the pending shares (sync over mDNS on `d0`) and enroll.
5. B adds a goal to `team` and to `personal`; C adds one to `team`. So both A and B hold records they received by sync.
6. Before checks: every holder sees all titles. C has no workspace over `personal` and no READ admission to any of its roots.
7. All nodes stop. The record signers of every legacy root are read from each pile with `trible pile collection log --long`.

Upgrade, the employee path through the hook:

1. All three nodes run /36 again. `HOOK prepare` runs on each, while the old key can still attest the binding.
2. The nodes stop. Then A runs `switch` and `regrant` and starts on the after build, while B stays offline. C follows the same way, and B comes back last.

After: the checks below run against the after build.

## Checks

| id | brief's "after" check |
|---|---|
| `identity-N` | each node runs under the identity it prepared, not its old one |
| `old-key-retained-N` | the old key is kept byte-identical as `self.ed25519.key` |
| `no-manual-step-N` | services run after a start with stdin closed and nothing answered; every hook call also had `</dev/null` |
| `successor-routes-{team,personal}` | A's workspace routes all moved to successor collections |
| `{A,B,C}-*-history` | A and B see their whole history under the successor routes; C sees the team history |
| `C-no-personal`, `C-cannot-read-personal`, `C-cannot-read-legacy-personal` | C sees no private data of A's, successor or legacy |
| `legacy-authors-unchanged` | old records keep their original authors (each legacy record stream verifies with the same signers as before) |
| `edit-signed-by-new-handle`, `no-ed25519-in-successors` | new records carry new-handle signatures |
| `edit-A-to-B`, `edit-B-to-A` | a fresh edit from A reaches B; B, which was offline while A upgraded, gets an edit to A |
| `build-differs` | the after build is not /36. This is the only, inferential evidence that the edits travelled over /38 |

## The hook

The hook is one executable, `PQEMP_HOOK`, called with a verb. It always gets
stdin `/dev/null`; a hook that needs a password or answer fails the scenario.
Exit 0 means done; anything else is recorded as FAIL with the hook's stderr.

```
HOOK prepare --home H --data-dir D --url URL --out BINDING
    The node is RUNNING on the before build at URL. Create the device's new
    typed identity locally, keeping the private key in H's custody and never on
    stdout. Write to BINDING the old->new binding, attested by the old key.
    Print the new handle as one line of 64 lowercase hex on stdout. That is
    what config_inspect.node_id must report after the switch.
HOOK switch --home H --data-dir D
    The node is STOPPED. Make the new identity the node's own. Keep the old key
    byte-identical as H/.local/share/triblespace/custody/self.ed25519.key. Give
    every workspace route a successor collection and carry the legacy content
    into it. The legacy collections are left as they are.
HOOK regrant --home H --data-dir D [--peer-map FILE]
    The node is STOPPED and has switched. As owner, reissue each share on the
    successor collections to the recipients whose binding has been verified
    against their old identity. Recipients without a binding, or with a
    conflicting one, stay pending. The others go ahead. FILE (inject mode only)
    has lines "old_node_id new_handle binding_path" and is a TEST INPUT.
    In app mode the hook gets no map and must use what the app obtained.
```

The after build must then start with `erlkonig serve --data-dir D` (HOME=H) and
carry on without any further step.

## Result on /36 (`receipts-36/`, r9 aa3dfcce CLI, trible 1394c026, 2026-12-08)

All 8 before checks pass. A and B each hold team and personal records written on
the other device and received by sync; C holds team only. Every signer in the
legacy streams is one of the three old keys, and every signature verifies.
Sharing reached its recipients over mDNS on `d0` within seconds.

The placeholder hook refuses all 9 steps (exit code 3), and 23 of the 25 after
checks fail, as they should without a cutover. Two pass on /36 because they
are properties the cutover must keep:

- `C-cannot-read-legacy-personal` passes.
- `legacy-authors-unchanged` passes.

The history, privacy and edit checks still run and record what they saw. On
/36 they observe only the legacy routes, so they are failed with "no successor
collections".

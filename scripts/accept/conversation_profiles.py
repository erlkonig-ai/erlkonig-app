"""Ordinary one-node acceptance for two privately provisioned Claude children."""
import contextlib
import fcntl
import json
import time
import urllib.error
import urllib.request


def verify(exe, fixture, env, root, seed, invoke, child, lines, read_until, send):
    from pathlib import Path

    def settled(owner, count):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            found = [row for path in owner.rglob("*.json")
                     if (row := json.loads(path.read_bytes())).get("state") == "settled"]
            if len(found) == count:
                return found
            time.sleep(.05)
        raise AssertionError(f"expected {count} settled claims in {owner.name}")

    def lock_held(owner):
        path, = owner.glob("*.owner")
        with path.open("rb") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            return False

    app = Path(seed["app_data"])
    app.mkdir(mode=0o700, parents=True, exist_ok=True)
    profiles = app / "delivery-profiles"
    profiles.mkdir(mode=0o700)
    peer = profiles / "peer"
    peer.mkdir(mode=0o700)
    data = ["--data-dir", str(app)]
    infos = [seed["delivery"], seed["peer"]]
    owners = [root / "orient-first", root / "orient-second"]
    credentials = [root / "first-child", root / "second-child"]
    bindings = []
    labels = ["NEW SYNTHETIC IDLE DELIVERY", "NEW SYNTHETIC PEER DELIVERY"]
    for i, directory in enumerate([app, peer]):
        info, owner = infos[i], owners[i]
        owner.mkdir(mode=0o700)
        policy = {"provider": "claude-channel", "expected_signer": seed["node_id"],
                  "workspace": info["workspace"], "persona": info["persona"],
                  "receipt_root": info["receipt_root"], "owner_dir": str(owner),
                  "pause_files": [str(root / f"pause-{i}")]}
        path = directory / "delivery-policy.json"
        path.write_text(json.dumps(policy))
        path.chmod(0o600)
        profile_args = ["--profile", "peer"] if i else []
        bindings.append(invoke(exe, "delivery-bind", *data, *profile_args,
                               "--conversation", f"scratch-{i}",
                               "--credential-file", str(credentials[i])).strip())
    assert infos[0]["receipt_root"] != infos[1]["receipt_root"]
    assert len(set(bindings)) == 2
    with child([exe, "serve", *data], env) as node:
        url = read_until(lines(node.stderr), lambda s: s.split("Local endpoint: ", 1)[1].strip()
                         if "Local endpoint: " in s else None)
        with contextlib.ExitStack() as stack:
            bridges, incoming, deliveries = [], [], []
            for i, credential in enumerate(credentials):
                proc = stack.enter_context(child([exe, "mcp-stdio", *data, "--url", url,
                                                   "--delivery-credential-file", str(credential)], env))
                frames = lines(proc.stdout)
                send(proc, {"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
                     "capabilities": {}, "clientInfo": {"name": "scratch-provider", "version": "1"}}})
                opened = json.loads(frames.get(timeout=15))
                assert opened["result"]["capabilities"]["experimental"]["claude/channel"] == {}
                send(proc, {"method": "notifications/initialized"})
                report = json.loads(frames.get(timeout=30))["params"]
                assert labels[i] in report["content"] and labels[1-i] not in report["content"]
                claim, = settled(owners[i], 1)
                assert claim["collection"] == infos[i]["receipt_root"]
                assert claim["events"] == [infos[i]["event"]]
                assert claim["binding"]["id"] == bindings[i]
                assert report["meta"] == {"source": "erlkonig", "delivery": claim["delivery"]}
                deliveries.append(claim["delivery"])
                bridges.append(proc)
                incoming.append(frames)
            assert all(lock_held(owner) for owner in owners)
            # A separately negotiated peer credential cannot confirm the first
            # recipient's delivery, even with its real opaque delivery id.
            hdr = {"Authorization": "Bearer " + (app / "mcp.token").read_text().strip(),
                   "erlkonig-delivery-credential": credentials[1].read_text().strip(),
                   "Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
            def post(method, params, msgid):
                payload = {"jsonrpc": "2.0", "method": method, "params": params}
                if msgid is not None:
                    payload["id"] = msgid
                return urllib.request.urlopen(urllib.request.Request(url, data=json.dumps(payload).encode(),
                                               headers=hdr), timeout=10)
            with post("initialize", {"protocolVersion": "2025-06-18", "capabilities":
                      {"experimental": {"erlkonig/delivery": {}}}, "clientInfo":
                      {"name": "peer-check", "version": "1"}}, 1) as response:
                hdr["mcp-session-id"] = response.headers["mcp-session-id"]
                hdr["mcp-protocol-version"] = json.load(response)["result"]["protocolVersion"]
            with post("notifications/initialized", {}, None):
                pass
            try:
                with post("erlkonig/delivery/confirm", {"delivery": deliveries[0]}, 2) as response:
                    assert "error" in json.load(response), "peer confirmed foreign delivery"
            except urllib.error.HTTPError as error:
                assert error.code in (403, 404), error.code
            # External issuer process rotates while both providers are idle.
            invoke(exe, "delivery-bind", *data, "--conversation", "successor", "--replaces", bindings[0],
                   "--credential-file", str(root / "successor-child"))
            assert bridges[0].wait(timeout=10) != 0
            deadline = time.monotonic() + 5
            while lock_held(owners[0]) and time.monotonic() < deadline:
                time.sleep(.05)
            assert not lock_held(owners[0]) and lock_held(owners[1])
            listed = json.loads(invoke(exe, "workspaces", "list", *data, "--url", url, "--output", "json"))
            selector = next(w["workspace"] for w in listed["workspaces"] if w["workspace"].lower() == infos[1]["workspace"])
            late = "SYNTHETIC PEER AFTER OTHER GRANT ROTATED"
            invoke(exe, "call", "message_send", *data, "--url", url, "--workspace", selector,
                   "--json", json.dumps({"from": "scratch sender", "to": "scratch recipient", "text": late}))
            report = json.loads(incoming[1].get(timeout=30))["params"]
            assert late in report["content"]
            claims = settled(owners[1], 2)
            assert any(r["delivery"] == report["meta"]["delivery"] for r in claims)
            # An independently created pause file quiets the remaining owner.
            (root / "pause-1").touch()
            assert bridges[1].wait(timeout=10) != 0
        node.terminate()
        assert node.wait(timeout=25) == 0
    for i, info in enumerate(infos):
        raw = json.loads(invoke(fixture, "--read-delivery-receipts", seed["pile"], info["receipt_root"], info["persona"]))
        assert len(raw["events"]) == 2+i and info["event"] in raw["events"]
        assert infos[1-i]["event"] not in raw["events"]
    print(json.dumps({"profiles": 2, "nodes": 1, "settled_claims": [1, 2],
                      "external_rotation_freed_idle_owner": True, "peer_continued": True,
                      "external_pause_ended_peer": True, "cross_confirmation_refused": True}))

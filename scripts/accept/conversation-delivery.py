#!/usr/bin/env python3
"""Exercise the production headless owner and idle Claude stdio bridge on a new private pile."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time


def lines(pipe):
    received = queue.Queue()
    def collect():
        for line in pipe:
            received.put(line)
        received.put(None)
    threading.Thread(target=collect, daemon=True).start()
    return received


def read_until(received, predicate):
    deadline = time.monotonic() + 30
    while True:
        line = received.get(timeout=max(0.01, deadline - time.monotonic()))
        if line is None:
            raise RuntimeError("child ended before expected response")
        value = predicate(line)
        if value is not None:
            return value


@contextlib.contextmanager
def child(command, env):
    proc = subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, bufsize=1)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.terminate()
        try:
            proc.wait(timeout=25)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise AssertionError("scratch child failed to drain")


def send(proc, body):
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", **body}) + "\n")
    proc.stdin.flush()


def codex_case(exe, env, app, orient, policy, info, mode):
    adapter = app / "fixture-provider.py"
    adapter.write_text("""
import json, pathlib, sys, time
action, flag, directory = sys.argv[1:]
assert flag == "--data-dir" and action in ("deliver", "lookup")
directory = pathlib.Path(directory)
req = json.load(sys.stdin)
grant = json.loads((directory / "delivery-grant.json").read_bytes())
assert all(req[k] == grant[k] for k in ("binding","workspace","persona","run","conversation"))
assert req["run"] is None
record = directory / "fixture-accepted.json"
if action == "deliver":
    assert "NEW SYNTHETIC IDLE DELIVERY" in req["report"]
    assert "ALREADY PRESENTED SYNTHETIC" not in req["report"]
    with record.open("x") as f: json.dump(req["delivery"], f)
else:
    assert "report" not in req
    assert json.loads(record.read_text()) == req["delivery"]
with (directory/"fixture-calls.jsonl").open("a") as f:
    print(json.dumps([action, req["delivery"]]), file=f)
if action=="deliver" and (directory/"interrupt-before-ack").exists():
    time.sleep(120)
print(json.dumps({"delivery":req["delivery"],"binding":req["binding"],"status":"accepted","turn":"scratch-native-turn"}))
""")
    adapter.chmod(0o600)
    policy.update(provider="codex-app-server", adapter=str(adapter))
    policy_path = app / "delivery-policy.json"
    policy_path.write_text(json.dumps(policy))
    policy_path.chmod(0o600)
    interrupted = mode == "codex-held"
    if interrupted:
        (app/"interrupt-before-ack").touch()
    def wait_for(operation):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            result = operation()
            if result:
                return result
            time.sleep(.05)
        raise AssertionError("scratch provider timed out")
    def ledger(state):
        return [v for p in orient.rglob("*.json") if (v := json.loads(p.read_bytes())).get("state") == state]
    def calls():
        path = app / "fixture-calls.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []
    def owner():
        return child([exe, "serve", "--data-dir", str(app)], env)
    def endpoint(node):
        return read_until(lines(node.stderr), lambda s: s.split("Local endpoint: ",1)[1].strip()
                          if "Local endpoint: " in s else None)
    def stop(node):
        node.terminate()
        assert node.wait(timeout=25) == 0
    with owner() as node:
        url = endpoint(node)
        binding = subprocess.check_output([exe,"delivery-bind","--data-dir",str(app),"--conversation",
                "41deb4a6-437a-44a7-a889-82e56ac9936b"],env=env,text=True,timeout=10).strip()
        tool_catalog = json.loads(subprocess.check_output([exe,"tools","list","--data-dir",str(app),
                "--url",url,"--output","json"],env=env,text=True,timeout=15))
        assert len(tool_catalog)>1
        action, delivery = wait_for(calls)[0]
        assert action == "deliver"
        if interrupted:
            assert len(ledger("offered")) == 1 and not ledger("settled")
        else:
            wait_for(lambda: ledger("settled"))
        stop(node)
    if interrupted:
        assert len(ledger("offered")) == 1 and not ledger("settled")
        with owner() as node:
            endpoint(node)
            wait_for(lambda: ledger("settled"))
            stop(node)
    settled = ledger("settled")
    assert len(settled)==1 and settled[0]["events"]==[info["event"]]
    assert settled[0]["collection"]==info["receipt_root"] and settled[0]["binding"]["id"]==binding
    expected = [["deliver",delivery]] + ([["lookup",delivery]] if interrupted else [])
    assert calls()==expected
    print(json.dumps({"provider":mode,"dispatches":1,"lookups":int(interrupted),"settlements":1,
                      "normal_tools":len(tool_catalog),"receipt_root":info["receipt_root"],"owner_stop":0}))


def run(exe, fixture, mode):
    with tempfile.TemporaryDirectory(prefix="erlkonig-delivery-") as directory:
        root = Path(directory)
        env = {"PATH": os.defpath, "LANG": "C.UTF-8"}
        for key, name in {"HOME":"home", "CODEX_HOME":"codex","CLAUDE_CONFIG_DIR":"claude","TMPDIR":"tmp"}.items():
            path = root / name
            path.mkdir(mode=0o700)
            env[key] = str(path)
        def invoke(*args):
            return subprocess.check_output(args, env=env, text=True, timeout=30)
        habits = mode == "claude-habits"
        flag = {"claude-profiles": "--conversation-profiles", "claude-habit-routes": "--conversation-profiles",
                "claude-habits": "--conversation-habits"}.get(mode, "--conversation-delivery")
        seed = json.loads(invoke(fixture, str(root), flag))
        if mode in ("claude-profiles", "claude-habit-routes"):
            from conversation_profiles import verify
            return verify(exe, fixture, env, root, seed, invoke, child, lines, read_until, send,
                          habit_routes=mode == "claude-habit-routes")
        app = Path(seed["app_data"])
        app.mkdir(mode=0o700, parents=True, exist_ok=True)
        data = ["--data-dir", str(app)]
        orient = root / "orient"
        orient.mkdir(mode=0o700)
        child_dir = root / "child"
        child_dir.mkdir(mode=0o700)
        grant = child_dir / "credential"
        info = seed["delivery"]
        policy = {"provider":"claude-channel","expected_signer":seed["node_id"],
                  "workspace":info["workspace"],"persona":info["persona"],
                  "receipt_root":info["receipt_root"],"owner_dir":str(orient),
                  "pause_files":[str(root/"pause")]}
        if mode.startswith("codex-"):
            return codex_case(exe, env, app, orient, policy, info, mode)
        if habits:
            policy["trusted_habit_root"] = info["habit_root"]
        policy_path = app / "delivery-policy.json"
        policy_path.write_text(json.dumps(policy))
        policy_path.chmod(0o600)
        with child([exe, "serve", *data], env) as node:
            url = read_until(lines(node.stderr), lambda s: s.split("Local endpoint: ",1)[1].strip()
                             if "Local endpoint: " in s else None)
            ordinary = json.loads(invoke(exe,"tools","list",*data,"--url",url,"--output","json"))
            binding = invoke(exe, "delivery-bind", *data, "--conversation","scratch-hosted-conversation",
                             "--credential-file", str(grant)).strip()
            assert len(binding) == 32
            with child([exe, "mcp-stdio", *data, "--url", url,
                        "--delivery-credential-file", str(grant)], env) as bridge:
                incoming = lines(bridge.stdout)
                send(bridge, {"id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18",
                      "capabilities":{},"clientInfo":{"name":"scratch-provider","version":"1"}}})
                opened = json.loads(incoming.get(timeout=15))
                assert opened["result"]["capabilities"]["experimental"]["claude/channel"] == {}
                send(bridge, {"method":"notifications/initialized"})
                # The provider sends no request while waiting for the report.
                report = json.loads(incoming.get(timeout=30))
                assert report["method"] == "notifications/claude/channel", report
                label = "SYNTHETIC TWO-OCCURRENCE STRETCH" if habits else "NEW SYNTHETIC IDLE DELIVERY"
                assert label in report["params"]["content"]
                assert "ALREADY PRESENTED SYNTHETIC" not in report["params"]["content"]
                send(bridge, {"id":2,"method":"tools/list","params":{}})
                catalog = json.loads(incoming.get(timeout=15))["result"]["tools"]
                assert {t["name"] for t in catalog} == {t["name"] for t in ordinary}
                deadline = time.monotonic() + 12
                while True:
                    claims = [json.loads(p.read_bytes()) for p in orient.rglob("*.json")]
                    settled = [e for e in claims if e.get("state") == "settled"]
                    if settled:
                        break
                    if time.monotonic() > deadline:
                        raise AssertionError("flushed delivery failed to settle")
                    time.sleep(.05)
                assert len(settled)==1 and settled[0]["events"] == ([] if habits else [info["event"]])
                assert report["params"]["meta"] == {"source":"erlkonig","delivery":settled[0]["delivery"]}
                assert settled[0]["binding"] == {"id":binding,"persona":info["persona"],
                    "workspace":info["workspace"],"run":None,"conversation":"scratch-hosted-conversation"}
                assert settled[0]["collection"] == info["receipt_root"]
                if habits:
                    first = settled[0]
                    assert first["habits"][0]["habit"] == info["habit"]
                    listed = json.loads(invoke(exe, "workspaces", "list", *data, "--url", url, "--output", "json"))
                    selector = next(w["workspace"] for w in listed["workspaces"] if w["workspace"].lower()==info["workspace"])
                    invoke(exe, "call", "habit_done", *data, "--url", url, "--workspace",selector,
                           "--json", json.dumps({"habit":info["habit"]}))
                    following = json.loads(incoming.get(timeout=70))
                    assert label in following["params"]["content"]
                    next_id = following["params"]["meta"]["delivery"]
                    assert next_id != first["delivery"]
                    until = time.monotonic() + 15
                    while time.monotonic() < until:
                        settled = [e for p in orient.rglob("*.json")
                                   if (e := json.loads(p.read_bytes())).get("state")=="settled"]
                        if len(settled)==2: break
                        time.sleep(.05)
                    second = next(e for e in settled if e["delivery"]==next_id)
                    assert second["events"] == [] and second["habits"][0]["habit"] == info["habit"]
                    assert second["habits"][0]["due_at"] > first["habits"][0]["due_at"]
                bridge.stdin.close()
                assert bridge.wait(timeout=10) == 0, bridge.stderr.read()
            node.terminate()
            assert node.wait(timeout=25)==0
        raw = json.loads(invoke(fixture,"--read-delivery-receipts",seed["pile"],info["receipt_root"],info["persona"]))
        if habits:
            assert len(raw["habits"]) == len(set(r["due_interval"] for r in raw["habits"])) == 2
        else:
            assert raw["events"].count(info["event"]) == 1
        print(json.dumps({"idle_delivery":True,"normal_tools":len(catalog),
              "settled_claims":len(settled),"raw_habit_receipts":len(raw["habits"]),"legacy_suppressed":True,"hosted_run":None,
              "receipt_root":info["receipt_root"],"bridge_stop":0,"owner_stop":0}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("erlkonig", type=Path)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--case", choices=["claude-channel","claude-habits","claude-profiles","claude-habit-routes","codex-fresh","codex-held"],default="claude-channel")
    args = parser.parse_args()
    run(str(args.erlkonig.resolve(strict=True)), str(args.fixture.resolve(strict=True)), args.case)

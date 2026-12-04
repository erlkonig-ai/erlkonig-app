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


def run(exe, fixture):
    with tempfile.TemporaryDirectory(prefix="erlkonig-delivery-") as directory:
        root = Path(directory)
        env = {"PATH": os.defpath, "LANG": "C.UTF-8"}
        for key, name in {"HOME":"home", "CODEX_HOME":"codex","CLAUDE_CONFIG_DIR":"claude","TMPDIR":"tmp"}.items():
            path = root / name
            path.mkdir(mode=0o700)
            env[key] = str(path)
        def invoke(*args):
            return subprocess.check_output(args, env=env, text=True, timeout=30)
        seed = json.loads(invoke(fixture, str(root), "--conversation-delivery"))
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
                assert "NEW SYNTHETIC IDLE DELIVERY" in report["params"]["content"]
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
                assert len(settled)==1 and settled[0]["events"] == [info["event"]]
                assert settled[0]["binding"] == {"id":binding,"persona":info["persona"],
                    "workspace":info["workspace"],"run":None,"conversation":"scratch-hosted-conversation"}
                assert settled[0]["collection"] == info["receipt_root"]
                bridge.stdin.close()
                assert bridge.wait(timeout=10) == 0, bridge.stderr.read()
            node.terminate()
            assert node.wait(timeout=25)==0
        print(json.dumps({"idle_delivery":True,"normal_tools":len(catalog),
              "settled_claims":1,"legacy_suppressed":True,"hosted_run":None,
              "receipt_root":info["receipt_root"],"bridge_stop":0,"owner_stop":0}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("erlkonig", type=Path)
    parser.add_argument("fixture", type=Path)
    args = parser.parse_args()
    run(str(args.erlkonig.resolve(strict=True)), str(args.fixture.resolve(strict=True)))

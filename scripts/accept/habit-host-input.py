#!/usr/bin/env python3
"""Use ordinary HTTP with two authenticated sessions on a disposable node."""
import concurrent.futures
import http.client
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

exe, fixture, interposer, mode = sys.argv[1:]
def wait(predicate, seconds=8):
    deadline = time.monotonic() + seconds
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("scratch condition did not become true in time")
        time.sleep(.02)

def verify(root):
    env = {"PATH": os.defpath, "LANG": "C", "HOME": str(root/"home"), "TMPDIR": str(root/"tmp"),
           "CODEX_HOME": str(root/"codex"), "CLAUDE_CONFIG_DIR": str(root/"claude")}
    for name in ("home", "tmp", "codex", "claude"):
        (root/name).mkdir(mode=0o700)
    seed = json.loads(subprocess.check_output([fixture, str(root), "--conversation-profiles"], env=env))
    data = Path(seed["app_data"])
    data.mkdir(mode=0o700, exist_ok=True, parents=True)
    workspace = seed["delivery"]["workspace"].upper()
    peer_workspace = seed["peer"]["workspace"].upper()
    gate = root/"hold"
    entered = root/"entered"
    script = root/"input-script"
    script.write_bytes(b"#!/bin/sh\n# carried bytes: \xff\nexit 0\n")
    node_env = dict(env, ERLKONIG_SCRATCH_OPEN_DIR=str(root))
    node_env["DYLD_INSERT_LIBRARIES" if sys.platform=="darwin" else "LD_PRELOAD"] = interposer
    node = subprocess.Popen([exe,"serve","--data-dir",str(data)],env=node_env,
                            stdout=subprocess.DEVNULL,stderr=subprocess.PIPE,text=True)
    messages = queue.Queue()
    def consume():
        for line in node.stderr:
            if "Local endpoint: " in line: messages.put(line.split("Local endpoint: ",1)[1].strip())
        messages.put(None)
    logs=threading.Thread(target=consume,daemon=True)
    logs.start()
    workers = concurrent.futures.ThreadPoolExecutor(max_workers=4)
    try:
        address = urllib.parse.urlsplit(messages.get(timeout=30))
        token = (data/"mcp.token").read_text().strip()
        def post(headers, method, params, msgid=None, *, abandon=False, delete=False):
            payload = {"jsonrpc":"2.0","method":method,"params":params}
            if msgid is not None: payload["id"] = msgid
            c = http.client.HTTPConnection(address.hostname,address.port,timeout=12)
            try:
                c.request("DELETE" if delete else "POST", "/", None if delete else json.dumps(payload),headers)
                if abandon:
                    wait(entered.exists)
                    return
                r = c.getresponse()
                body = r.read()
                return r.status, dict((k.lower(),v) for k,v in r.getheaders()), json.loads(body) if body else {}
            finally: c.close()
        def session():
            h={"Authorization":"Bearer "+token,"Content-Type":"application/json","Accept":"application/json, text/event-stream"}
            code,rh,answer=post(h,"initialize",{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"scratch","version":"1"}},1)
            assert code==200,answer
            h["mcp-session-id"]=rh["mcp-session-id"]; h["mcp-protocol-version"]=answer["result"]["protocolVersion"]
            assert post(h,"notifications/initialized",{})[0] == 202
            return h
        one,two=session(),session()
        def call(h,id,name,arguments,**kwargs): return post(h,"tools/call",{"name":name,"arguments":arguments},id,**kwargs)
        def add(h,id,label,**sources):
            return call(h,id,"habit_add",dict(workspace=workspace,label=label,when="when @script --due",nudge="fixture",**sources))
        def listed(h,id,ws=workspace):
            code,_,a=call(h,id,"habit_list",dict(workspace=ws))
            assert code==200 and not a["result"]["isError"],a
            return json.dumps(a)
        def ok(r):
            assert r[0]==200 and not r[2]["result"]["isError"],r
            return json.dumps(r[2]["result"])
        def block():
            entered.unlink(missing_ok=True); gate.touch()
        block()
        pending=workers.submit(add,one,11,"never-after-cancel",script_path=str(script))
        wait(entered.exists)
        peer=workers.submit(listed,two,12)
        if mode=="red":
            try: peer.result(1)
            except concurrent.futures.TimeoutError: pass
            else: raise AssertionError("ordinary peer unexpectedly progressed in baseline")
            gate.unlink()
            ok(pending.result(8)); peer.result(8)
            print(json.dumps({"baseline_peer_completed_while_blocked":False,"post_release_completed":True}))
            return
        assert "never-after-cancel" not in peer.result(3)
        assert "never-after-cancel" not in workers.submit(listed,one,13).result(3)
        assert call(one,11,"habit_list",{"workspace":workspace})[0]==409
        assert post(two,"notifications/cancelled",{"requestId":11})[0]==202
        assert not pending.done()
        for _ in range(2):
            assert post(one,"notifications/cancelled",{"requestId":11})[0]==202
        first=pending.result(4)
        assert first[2]["error"]["code"]==-32800,first
        for i in range(4):
            assert add(two,30+i,"busy-script",script_path=str(script))[0]==503
        if sys.platform=="linux":
            def input_threads():
                names=[]
                for task in (Path("/proc")/str(node.pid)/"task").glob("*/comm"):
                    try: names.append(task.read_text().strip())
                    except FileNotFoundError: pass
                return names.count("mcp-host-input")
            assert input_threads()==1
        ok(add(two,35,"literal-peer",script="echo literal"))
        assert "literal-peer" in listed(two,36)
        assert "literal-peer" not in listed(two,37,peer_workspace)
        gate.unlink()
        def path_ready():
            result=add(two,38,"normal-host-input",script_path=str(script))
            if result[0]==503: return False
            ok(result); return True
        wait(path_ready)
        if sys.platform=="linux": wait(lambda: input_threads()==0)
        assert "never-after-cancel" not in listed(two,39)
        stored = ok(call(two,51,"files_add",dict(workspace=workspace,path=str(script))))
        imported = re.search(r"Import: ([a-fA-F0-9]{32})", stored)
        assert imported,stored
        by_id=ok(add(two,52,"stored-script",script_file_id=imported.group(1)))
        assert f"{len(script.read_bytes())} bytes" in by_id,by_id
        # A caller that closes its HTTP request without a cancellation signal
        # has not revoked the native intent. The other session remains useful.
        block()
        post(one,"tools/call",{"name":"habit_add","arguments":dict(workspace=workspace,label="abandoned-only",
                   when="when @script --due",nudge="fixture",script_path=str(script))},40,abandon=True)
        wait(entered.exists)
        assert "abandoned-only" not in listed(two,41)
        gate.unlink()
        wait(lambda: "abandoned-only" in listed(two,42))
        # Explicit session termination retires pending input even if it never returns.
        block()
        waiting=workers.submit(add,one,43,"closed-input",script_path=str(script))
        wait(entered.exists)
        assert post(one,"",{},delete=True)[0]==204
        assert waiting.result(4)[2]["error"]["code"]==-32800
        gate.unlink()
        wait(path_ready)
        assert "closed-input" not in listed(two,45)
        # Revise a separate workspace while its read is away from the owner.
        block()
        changed=workers.submit(call,two,53,"habit_add",dict(workspace=peer_workspace,label="stale-revision",
                    when="when @script --due",nudge="fixture",script_path=str(script)))
        wait(entered.exists)
        def object_reply(r):
            ok(r)
            return json.loads(r[2]["result"]["content"][0]["text"])
        obs=object_reply(call(two,54,"config_inspect",{}))["observation"]
        revision=object_reply(call(two,55,"config_edit_workspace",
                     dict(observation=obs,workspace=peer_workspace,label="changed scratch route")))["workspace"]
        assert revision.upper()!=peer_workspace
        gate.unlink()
        refusal=changed.result(5)
        assert refusal[0]==200 and ("error" in refusal[2] or refusal[2]["result"]["isError"]),refusal
        assert "stale-revision" not in listed(two,56,revision)
        block()
        stopping=workers.submit(add,two,46,"stopped-input",script_path=str(script))
        wait(entered.exists)
        started=time.monotonic(); node.terminate(); assert node.wait(timeout=8)==0
        stop_time=time.monotonic()-started
        logs.join(timeout=3)
        assert not logs.is_alive()
        # Inspect the original scratch store after an ordinary cold restart.
        node = subprocess.Popen([exe,"serve","--data-dir",str(data)],env=node_env,
                                stdout=subprocess.DEVNULL,stderr=subprocess.PIPE,text=True)
        messages=queue.Queue()
        threading.Thread(target=consume,daemon=True).start()
        address=urllib.parse.urlsplit(messages.get(timeout=30))
        recovered=listed(session(),60)
        assert "stopped-input" not in recovered and "never-after-cancel" not in recovered
        assert "abandoned-only" in recovered and "stored-script" in recovered
        print(json.dumps({"peer_while_blocked":True,"same_session_while_blocked":True,"wrong_session_cancel_ignored":True,"cancel_code":-32800,
                          "busy_after_cancel":4,"cancelled_habit_absent":True,"abandon_published":True,
                          "literal_binary_path_and_files_id_work":True,"workspace_isolation":True,"session_close_refused_write":True,
                          "duplicate_pending_id_refused":True,"workspace_revised_during_read_refused":True,
                          "restart_cancelled_and_stopped_absent":True,"shutdown_blocked_seconds":round(stop_time,3)}))
    finally:
        gate.unlink(missing_ok=True)
        if node.poll() is None: node.terminate()
        try: node.wait(timeout=10)
        except subprocess.TimeoutExpired: node.kill(); node.wait()
        workers.shutdown(wait=True)

with tempfile.TemporaryDirectory(prefix="erlkonig-input-") as directory:
    verify(Path(directory))

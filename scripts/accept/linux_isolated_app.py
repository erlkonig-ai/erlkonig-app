"""Synthetic X11/software-rendering smoke, NOT KDE/Wayland acceptance."""
import argparse, hashlib, importlib.util, json, os, re, signal, socket, subprocess, sys, time, shutil
from pathlib import Path

# The checks below are asserts, some with side effects (process.wait()); -O would strip them.
if not __debug__: raise SystemExit('linux_isolated_app.py refuses optimized Python (-O): its checks are asserts')

def is_appimage(path):
    with open(path,'rb') as f: head=f.read(11)
    return head[:4]==b'\x7fELF' and head[8:11]==b'AI\x02'

def under(path, root):
    return path==root or path.startswith(root+'/')

def mounts_under(root):
    """Mount points at or below root, decoding mountinfo's octal escapes."""
    root=str(Path(root).resolve())
    points={re.sub(r'\\([0-7]{3})',lambda m:chr(int(m[1],8)),line.split()[4]) for line in Path('/proc/self/mountinfo').read_text().splitlines()}
    return {p for p in points if under(p,root)}

def identity(pid):
    """(pid, start time): a PID alone may be reused by an unrelated process."""
    return pid, int(Path(f'/proc/{pid}/stat').read_text().rsplit(')',1)[1].split()[19])

def scan(predicate):
    found=set()
    for entry in Path('/proc').iterdir():
        try:
            if entry.name.isdigit() and predicate(int(entry.name)): found.add(identity(int(entry.name)))
        except OSError: pass
    return found

def from_mounts(mounts):
    return lambda pid: any(under(os.readlink(f'/proc/{pid}/exe'),m) for m in mounts)

def helper_of(package, root):
    """The type2 runtime daemonizes its FUSE server with the image itself as exe.
    The fork keeps its launch's original environment, whose TMPDIR names the
    case, so a concurrent launch of the same image elsewhere is never ours."""
    root=str(Path(root).resolve())
    def ours(pid):
        if os.readlink(f'/proc/{pid}/exe')!=str(package): return False
        environ=Path(f'/proc/{pid}/environ').read_bytes().split(b'\0')
        return any(under(item[7:].decode(errors='replace'),root) for item in environ if item.startswith(b'TMPDIR='))
    return ours

def helpers(package, root):
    return scan(helper_of(package,root))

def signal_owned(process, still_ours, sig):
    """Signal only the recorded process, and only while it is still ours. The
    pidfd pins one process; a reused PID fails the identity check instead."""
    pid=process[0]
    try: fd=os.pidfd_open(pid)
    except OSError: return
    try:
        if identity(pid)==process and still_ours(pid): signal.pidfd_send_signal(fd,sig)
    except OSError: pass
    finally: os.close(fd)

def payload(pid, package, root):
    """The launched PID must be the packaged payload (runtime and AppRun exec),
    not its launcher, running from this case's private mount of the exact image."""
    exe=os.readlink(f'/proc/{pid}/exe')
    if is_appimage(package):
        assert exe in {m+'/usr/bin/erlkonig' for m in mounts_under(root)}, f'launched PID {pid} runs {exe}, not the payload from its private package mount'
        environ=dict(item.split('=',1) for item in Path(f'/proc/{pid}/environ').read_text().split('\0') if '=' in item)
        assert environ.get('APPIMAGE')==str(package), f'payload PID {pid} names another AppImage'
    else:
        assert exe==str(package), f'launched PID {pid} runs {exe}, not the candidate'
    return hashlib.sha256(Path(f'/proc/{pid}/exe').read_bytes()).hexdigest()

def wait_released(package, root, mounts=frozenset(), kept=frozenset(), timeout=15):
    """After its payload exits, a launch's mount and FUSE helper under root must
    go too; mounts and helper identities in kept belong to launches still running."""
    deadline=time.monotonic()+timeout
    while True:
        left=mounts_under(root)-mounts, helpers(package,root)-kept
        if not any(left): return
        if time.monotonic()>deadline:
            raise AssertionError(f'package mount/helper survived payload exit: mounts {sorted(left[0])}, helpers {sorted(left[1])}')
        time.sleep(.1)

def settle(package, root):
    """Failure cleanup, scoped to this run's own launch resources under root:
    processes executing from its mounts, then the mounts (lazily), then its FUSE
    helpers. Other launches of the same image are never signalled."""
    running=from_mounts(mounts_under(root))
    for process in scan(running): signal_owned(process,running,signal.SIGKILL)
    time.sleep(.5)
    for mount in sorted(mounts_under(root),reverse=True):
        subprocess.run(['fusermount3','-u','-z',mount],check=False)
    ours=helper_of(package,root)
    for process in scan(ours): signal_owned(process,ours,signal.SIGTERM)


def listener(pid):
    result = subprocess.run(['lsof','-nP','-a','-p',str(pid),'-iTCP','-sTCP:LISTEN','-Fn'], capture_output=True, text=True, timeout=5)
    assert result.returncode in (0, 1)
    return [line[1:] for line in result.stdout.splitlines() if line.startswith('n')]

def stop(process, url):
    process.send_signal(signal.SIGTERM)
    assert process.wait(timeout=20) == 0
    port = int(url.split(':')[-1].rstrip('/'))
    with socket.socket() as sock:
        assert sock.connect_ex(('127.0.0.1',port)) != 0

def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('candidate',type=Path)
    parser.add_argument('--fixture-binary',type=Path,required=True)
    parser.add_argument('--root',type=Path,required=True)
    args=parser.parse_args()
    assert sys.platform.startswith('linux'), 'Linux native probe required'
    assert args.root.is_absolute() and not args.root.exists(), 'new absolute fixture root required'
    assert all(os.environ.get(k) for k in ('DISPLAY','DBUS_SESSION_BUS_ADDRESS')), 'owned Xvfb and D-Bus session required'
    # Match the retained isolated Docker recipe: no real client CLIs in probe PATH.
    assert not any(shutil.which(name,path='/usr/bin:/bin') for name in ('codex','claude')), 'real client CLI in fixture PATH'
    os.umask(0o077)
    args.root.mkdir(mode=0o700)
    # Helper ownership compares the launches' TMPDIR with this resolved root.
    args.root=args.root.resolve(strict=True)
    source=Path(__file__).resolve().parents[2]
    spec = importlib.util.spec_from_file_location('protocol', source / 'scripts/accept/isolated_app.py')
    protocol = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(protocol)
    binary = args.candidate.resolve(strict=True)
    fixture_binary=args.fixture_binary.resolve(strict=True)
    assert os.access(binary,os.X_OK) and os.access(fixture_binary,os.X_OK)
    children = []
    checks = []
    payloads = set()
    appimage = is_appimage(binary)
    def exercise(name, configured):
        root = args.root / name
        root.mkdir(mode=0o700)
        for part in ['home','codex','claude','tmp']:
            (root / part).mkdir(mode=0o700)
        env = {key:os.environ[key] for key in ['DISPLAY','XAUTHORITY','DBUS_SESSION_BUS_ADDRESS'] if key in os.environ}
        env.update(HOME=str(root/'home'), CODEX_HOME=str(root/'codex'), CLAUDE_CONFIG_DIR=str(root/'claude'), TMPDIR=str(root/'tmp'), PATH='/usr/bin:/bin', LANG='C.UTF-8', LIBGL_ALWAYS_SOFTWARE='1')
        # No real client executables are installed/mounted; no client auto-install.
        data = root/'home/.local/share/erlkonig'
        if configured:
            prepared = subprocess.run([str(fixture_binary),str(root)], env=env, cwd=env["HOME"], capture_output=True, text=True, timeout=60, check=True)
            fixture = json.loads(prepared.stdout)
            # Existing fixture helper emits a Mac-only app-data label. Identity and
            # settings are in canonical HOME custody; use actual Linux app-data here.
            fixture['app_data'] = str(data)
        else:
            fixture = {'app_data':str(data)}
        log = (root/'stderr.log').open('wb')
        def launch():
            process = subprocess.Popen([str(binary)],env=env,cwd=env["HOME"],stdin=subprocess.DEVNULL,stdout=log,stderr=log)
            children.append(process)
            deadline = time.monotonic()+90
            while time.monotonic()<deadline:
                assert process.poll() is None, 'owner exited before readiness'
                addresses = listener(process.pid)
                if addresses and (data/'mcp.token').exists():
                    assert len(addresses)==1 and addresses[0].startswith('127.0.0.1:')
                    client = protocol.HttpMcp('http://'+addresses[0]+'/',(data/'mcp.token').read_text().strip())
                    client.initialize()
                    payloads.add(payload(process.pid,binary,root))
                    return process,client
                time.sleep(.1)
            raise AssertionError(f'readiness timeout; launched PID {process.pid} runs {os.readlink(f"/proc/{process.pid}/exe")}')
        first, client = launch()
        inspected = json.loads(protocol.text_result(client.call('config_inspect',{})))
        node = inspected['node_id']
        key = root/'home/.local/share/triblespace/custody/self.key'
        assert key.is_file() and key.stat().st_mode & 0o777 == 0o600
        if not configured:
            created = json.loads(protocol.text_result(client.call('config_create_workspace',{'observation':inspected['observation'],'label':'Fresh Linux smoke'})))
            assert 'workspace' in created
            protocol.text_result(client.call('goals_list',{'workspace':created['workspace']}))
        if configured:
            assert node == fixture['node_id']
            assert 'sync_enabled' not in inspected['settings'] and not inspected['settings']['maintenance_enabled']
            protocol.check_public_catalog(client,fixture['workspace'])
            listing = json.loads(protocol.text_result(client.call('list_workspaces',{})))
            assert any(row['workspace']==fixture['workspace'] for row in listing['workspaces'])
            selection = {'workspace':fixture['workspace']}
            protocol.text_result(client.call('goals_list',selection))
            forwarding = protocol.Forwarder(binary,fixture,client.url,env,log,children)
            forwarding.send(protocol.initialize())
            assert 'result' in forwarding.response(0)
            forwarding.send({'jsonrpc':'2.0','method':'notifications/initialized'})
            forwarding.send({'jsonrpc':'2.0','id':1,'method':'tools/call','params':{'name':'goals_list','arguments':selection}})
            protocol.text_result(forwarding.response(1))
            # Only meaningful once the PID is known to be the forwarding payload.
            payloads.add(payload(forwarding.process.pid,binary,root))
            assert not listener(forwarding.process.pid)
        before = mounts_under(root), helpers(binary,root) if appimage else set()
        duplicate = subprocess.Popen([str(binary)],env=env,cwd=env["HOME"],stdin=subprocess.DEVNULL,stdout=log,stderr=log)
        children.append(duplicate)
        assert duplicate.wait(timeout=15)==0, 'Linux second launch should activate owner and exit'
        if appimage: wait_released(binary,root,*before)
        token = client.token
        stop(first,client.url)
        if configured:
            forwarding.process.wait(timeout=10)
        if appimage: wait_released(binary,root)
        second,client = launch()
        assert json.loads(protocol.text_result(client.call('config_inspect',{})))['node_id']==node
        assert client.token==token
        stop(second,client.url)
        if appimage: wait_released(binary,root)
        log.close()
        checks.append({'case':name,'checks':['private fresh identity/token','authenticated HTTP','second launch exits','SIGTERM closes listener','stable identity/token after relaunch'] + (['explicit workspace tool','native stdio forwarding without listener'] if configured else ['create workspace over HTTP','explicit workspace tool']) + (['launched PID is the packaged payload, not its launcher','private package mount and FUSE helper released after every exit'] if appimage else [])})

    try:
        exercise('first-run',False)
        exercise('configured',True)
        assert len(payloads)==1, 'launches ran different payload bytes'
        (args.root/'result.json').write_text(json.dumps({'status':'passed','checks':checks,'payload_sha256':payloads.pop(),'limits':['Xvfb X11/software Mesa only','no KDE/Wayland/manual GUI validation','no real Codex/Claude plugin lifecycle','no native Secrets UI','no claim that wiki window/file opening was exercised']},indent=2)+'\n')
    finally:
        for child in reversed(children):
            if child.poll() is None:
                child.terminate()
                try: child.wait(timeout=20)
                except subprocess.TimeoutExpired: child.kill(); child.wait()
        if appimage: settle(binary,args.root)
        for child in children:
            if child.stdin: child.stdin.close()
            if child.stdout: child.stdout.close()

if __name__=='__main__':
    main()

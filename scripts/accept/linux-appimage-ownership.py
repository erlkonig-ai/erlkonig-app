#!/usr/bin/env python3
"""Check the Linux package probe's process and mount ownership on the pinned
type2 runtime with synthetic payloads, offline and without Erlkonig itself.

Usage: linux-appimage-ownership.py --runtime PATH

PATH is an already retained `runtime-<arch>` whose size and sha256 must match
scripts/linux/appimage/evidence/type2-runtime-release-metadata.json; nothing is
downloaded. Each image is the retained runtime followed by a SquashFS of the
packaged AppRun, the selected notices and a small C payload. This checks the
probe's launcher/payload/mount assumptions, not the app, X11 or a real package.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
APPIMAGE = REPO / "scripts/linux/appimage"
ARCH = platform.machine()


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


probe = load("linux_isolated_app", REPO / "scripts/accept/linux_isolated_app.py")
package = load("probe_package", REPO / "scripts/ci/probe_package.py")
protocol = load("isolated_app", REPO / "scripts/accept/isolated_app.py")

PAYLOAD = r"""
#include <arpa/inet.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
static volatile sig_atomic_t stop;
static void term(int s) { (void)s; stop = 1; }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    if (!strcmp(mode, "exit-now")) return 0;
    struct sigaction action = {0};
    action.sa_handler = term;
    sigaction(SIGTERM, &action, 0);
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = {0};
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    socklen_t len = sizeof a;
    if (bind(s, (void *)&a, len) || listen(s, 1) || getsockname(s, (void *)&a, &len)) return 3;
    if (!strcmp(mode, "leak") && fork() == 0) {
        /* A descendant that outlives the owner keeps the package mounted. */
        close(s);
        signal(SIGTERM, SIG_IGN);
        for (;;) pause();
    }
    FILE *f = fopen(getenv("SYNTH_REPORT"), "w");
    fprintf(f, "%d %d\n", getpid(), ntohs(a.sin_port));
    fclose(f);
    while (!stop) pause();
    close(s);
    return 0;
}
"""


def retained_runtime(path):
    metadata = json.loads((APPIMAGE / "evidence/type2-runtime-release-metadata.json").read_text())
    asset = next(a for a in metadata["assets"] if a["name"] == "runtime-" + ARCH)
    data = path.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    if len(data) != asset["size"] or "sha256:" + digest != asset["digest"]:
        raise SystemExit(f"{path} is not the pinned runtime-{ARCH} ({len(data)} bytes, sha256 {digest})")
    return data


class Images:
    """Synthetic packages built once into a private scratch directory."""

    def __init__(self, runtime, scratch):
        self.scratch = scratch
        self.payload = scratch / "payload"
        subprocess.run(["cc", "-O2", "-o", str(self.payload), "-x", "c", "-"],
                       input=PAYLOAD.encode(), check=True)
        self.good = self.image(runtime, "good", (APPIMAGE / "packaging/AppRun").read_text())
        # The same launcher without exec: its shell stays the launched PID.
        forking = (APPIMAGE / "packaging/AppRun").read_text().replace('exec "$appdir/usr/bin/erlkonig"', '"$appdir/usr/bin/erlkonig"')
        assert forking != (APPIMAGE / "packaging/AppRun").read_text()
        self.forking = self.image(runtime, "forking", forking)
        self.altered = self.image(runtime, "altered", (APPIMAGE / "packaging/AppRun").read_text(), altered=True)

    def image(self, runtime, name, apprun, altered=False):
        appdir = self.scratch / (name + ".AppDir")
        (appdir / "usr/bin").mkdir(parents=True)
        (appdir / "AppRun").write_text(apprun)
        (appdir / "AppRun").chmod(0o755)
        shutil.copy2(self.payload, appdir / "usr/bin/erlkonig")
        notices = appdir / "usr/share/licenses/ai.erlkonig.app/notices"
        shutil.copytree(REPO / "notices", notices)
        if altered:
            with (notices / "README.txt").open("a") as f:
                f.write("one unselected line\n")
        squash = self.scratch / (name + ".squashfs")
        subprocess.run(["mksquashfs", str(appdir), str(squash), "-root-owned", "-noappend", "-quiet", "-comp", "gzip"],
                       check=True, stdout=subprocess.DEVNULL)
        image = self.scratch / (name + ".AppImage")
        image.write_bytes(runtime + squash.read_bytes())
        image.chmod(0o755)
        return image


class Ownership(unittest.TestCase):
    images = None

    def case(self, prefix):
        root = Path(tempfile.mkdtemp(prefix=prefix, dir=self.images.scratch)).resolve()
        for part in ("home", "tmp"):
            (root / part).mkdir()
        self.roots.append(root)
        return root, {"HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
                      "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "SYNTH_REPORT": str(root / "report")}

    def setUp(self):
        self.roots = []
        self.children = []
        # A space in the case root exercises mountinfo's octal escapes.
        self.root, self.env = self.case("case root ")

    def tearDown(self):
        for child in self.children:
            if child.poll() is None:
                child.kill()
                child.wait()
        for root in self.roots:
            for image in (self.images.good, self.images.forking, self.images.altered):
                probe.settle(image, root)
            self.assertEqual(probe.mounts_under(root), set(), "settle left a mount")

    def launch(self, image, *args, env=None):
        env = env or self.env
        report = Path(env["SYNTH_REPORT"])
        report.unlink(missing_ok=True)
        process = subprocess.Popen([str(image), *args], env=env, cwd=env["HOME"],
                                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.children.append(process)
        return process, *self.ready(process, report)

    def ready(self, process, report):
        deadline = time.monotonic() + 20
        while not (report.exists() and report.read_text().endswith("\n")):
            self.assertIsNone(process.poll(), "launch exited before its payload listened")
            self.assertLess(time.monotonic(), deadline, "payload readiness timeout")
            time.sleep(0.05)
        return tuple(map(int, report.read_text().split()))

    def test_payload_owns_pid_listener_and_releases_its_mount(self):
        image = self.images.good
        self.assertTrue(probe.is_appimage(image))
        process, pid, port = self.launch(image)
        self.assertEqual(pid, process.pid, "runtime and AppRun must exec into the payload")
        digest = probe.payload(process.pid, image, self.root)
        self.assertEqual(digest, hashlib.sha256(self.images.payload.read_bytes()).hexdigest())
        self.assertEqual(probe.listener(process.pid), [f"127.0.0.1:{port}"])
        mounts = probe.mounts_under(self.root)
        self.assertEqual(len(mounts), 1)
        self.assertTrue(next(iter(mounts)).startswith(str(self.root / "tmp") + "/.mount_"), mounts)
        self.assertEqual(len(probe.helpers(image, self.root)), 1, "one daemonized FUSE helper per launch")
        before = probe.mounts_under(self.root), probe.helpers(image, self.root)
        duplicate = subprocess.run([str(image), "exit-now"], env=self.env, cwd=self.env["HOME"], timeout=20)
        self.assertEqual(duplicate.returncode, 0)
        probe.wait_released(image, self.root, *before)
        probe.stop(process, f"http://127.0.0.1:{port}/")
        probe.wait_released(image, self.root)

    def test_concurrent_same_image_in_another_root_is_not_ours(self):
        image = self.images.good
        process, _, port = self.launch(image)
        mine = probe.helpers(image, self.root)
        # A launch of the same image outside our case starts while ours runs.
        other_root, other_env = self.case("other root ")
        other, _, other_port = self.launch(image, env=other_env)
        theirs = probe.helpers(image, other_root)
        self.assertEqual((len(mine), len(theirs)), (1, 1))
        self.assertEqual(probe.helpers(image, self.root), mine, "the other root's helper counted as ours")

        def untouched():
            self.assertIsNone(other.poll(), "the other root's payload was signalled")
            self.assertEqual(probe.helpers(image, other_root), theirs, "the other root's helper was signalled")
            self.assertEqual(len(probe.mounts_under(other_root)), 1)
            self.assertEqual(probe.listener(other.pid), [f"127.0.0.1:{other_port}"])

        # Success path: ours releases while theirs runs; the final cleanup finds nothing of ours.
        probe.stop(process, f"http://127.0.0.1:{port}/")
        probe.wait_released(image, self.root, timeout=5)
        probe.settle(image, self.root)
        untouched()
        # Failure path: cleanup with our launch still up kills only ours.
        process, _, _ = self.launch(image)
        probe.settle(image, self.root)
        self.assertEqual(process.wait(timeout=10), -signal.SIGKILL)
        probe.wait_released(image, self.root, timeout=5)
        untouched()
        # Theirs then releases on its own.
        probe.stop(other, f"http://127.0.0.1:{other_port}/")
        probe.wait_released(image, other_root)

    def test_signal_refuses_a_reused_pid(self):
        sleeper = subprocess.Popen(["sleep", "30"])
        self.children.append(sleeper)
        pid, start = probe.identity(sleeper.pid)
        # Same PID, another start time: what a reused PID looks like to a stale record.
        probe.signal_owned((pid, start - 1), lambda _: True, signal.SIGKILL)
        probe.signal_owned((pid, start), lambda _: False, signal.SIGKILL)
        time.sleep(0.2)
        self.assertIsNone(sleeper.poll(), "signalled a process that was not the recorded one")
        probe.signal_owned((pid, start), lambda _: True, signal.SIGKILL)
        self.assertEqual(sleeper.wait(timeout=5), -signal.SIGKILL)

    def test_forwarder_mounts_under_its_case_tmpdir(self):
        image = self.images.good
        with (self.root / "forwarder.log").open("wb") as log:
            forwarding = protocol.Forwarder(image, {"app_data": str(self.root / "home/data")},
                                            "http://127.0.0.1:9/", self.env, log, self.children)
            self.addCleanup(forwarding.process.stdin.close)
            self.addCleanup(forwarding.process.stdout.close)
            self.ready(forwarding.process, Path(self.env["SYNTH_REPORT"]))
            probe.payload(forwarding.process.pid, image, self.root)
            (mount,) = probe.mounts_under(self.root)
            self.assertTrue(mount.startswith(str(self.root / "tmp") + "/.mount_"), mount)
            self.assertEqual(len(probe.helpers(image, self.root)), 1)
            forwarding.process.terminate()
            self.assertEqual(forwarding.process.wait(timeout=10), 0)
            probe.wait_released(image, self.root)

    def test_probe_package_binds_notices_apprun_and_payload_bytes(self):
        destination = self.root / "payload"
        package.inspect_appimage(self.images.good, ARCH + "-unknown-linux-gnu", REPO, destination)
        extracted = hashlib.sha256((destination / "usr/bin/erlkonig").read_bytes()).hexdigest()
        process, _, _ = self.launch(self.images.good)
        self.assertEqual(probe.payload(process.pid, self.images.good, self.root), extracted)
        # Negative controls: a launcher or notice differing from the selected source.
        with self.assertRaisesRegex(ValueError, "AppRun differs"):
            package.inspect_appimage(self.images.forking, ARCH + "-unknown-linux-gnu", REPO, self.root / "forking")
        with self.assertRaisesRegex(ValueError, "notices differ"):
            package.inspect_appimage(self.images.altered, ARCH + "-unknown-linux-gnu", REPO, self.root / "altered")

    def test_negative_leaked_descendant_keeps_mount_and_fails(self):
        image = self.images.good
        process, _, port = self.launch(image, "leak")
        # The pre-repair checks pass: exit 0 on SIGTERM and the listener closes.
        probe.stop(process, f"http://127.0.0.1:{port}/")
        with self.assertRaisesRegex(AssertionError, "survived payload exit"):
            probe.wait_released(image, self.root, timeout=3)
        probe.settle(image, self.root)
        self.assertEqual(probe.mounts_under(self.root), set())
        deadline = time.monotonic() + 10
        while probe.helpers(image, self.root) and time.monotonic() < deadline:
            time.sleep(0.1)
        self.assertEqual(probe.helpers(image, self.root), set(), "settle left a helper")

    def test_negative_non_exec_launcher_is_not_the_payload(self):
        process, pid, port = self.launch(self.images.forking)
        self.assertNotEqual(pid, process.pid)
        # Pre-repair forwarder check would pass vacuously on the launcher PID.
        self.assertEqual(probe.listener(process.pid), [])
        self.assertEqual(probe.listener(pid), [f"127.0.0.1:{port}"])
        with self.assertRaisesRegex(AssertionError, "not the payload from its private package mount"):
            probe.payload(process.pid, self.images.forking, self.root)

    def test_plain_candidate_keeps_plain_identity(self):
        self.assertFalse(probe.is_appimage(self.images.payload))
        process, pid, _ = self.launch(self.images.payload)
        self.assertEqual(pid, process.pid)
        self.assertEqual(probe.payload(pid, self.images.payload.resolve(), self.root),
                         hashlib.sha256(self.images.payload.read_bytes()).hexdigest())


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--runtime", type=Path, required=True)
    args, rest = parser.parse_known_args()
    if sys.platform != "linux" or not os.access("/dev/fuse", os.R_OK | os.W_OK) or not shutil.which("fusermount3"):
        raise SystemExit("needs native Linux with accessible /dev/fuse and fusermount3")
    runtime = retained_runtime(args.runtime)
    with tempfile.TemporaryDirectory(prefix="erlkonig-appimage-ownership-") as scratch:
        Ownership.images = Images(runtime, Path(scratch))
        result = unittest.main(argv=[sys.argv[0], *rest], exit=False, verbosity=2).result
    sys.exit(0 if result.wasSuccessful() else 1)


if __name__ == "__main__":
    main()

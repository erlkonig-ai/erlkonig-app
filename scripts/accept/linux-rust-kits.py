#!/usr/bin/env python3
"""Verify Linux user-install and AppImage rust-kits staging without network or live hosts."""

import json
import os
import shutil
import stat
import subprocess
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
INSTALL_USER = REPO / "scripts/linux/install-user.sh"
STAGE_APPDIR = REPO / "scripts/linux/appimage/scripts/stage-appdir.sh"

STUB_ERLKONIG = """#!/usr/bin/env python3
import json, pathlib, sys

args = sys.argv[1:]
assert len(args) >= 2 and args[0] == "rust-kit", args
sub = args[1]
if sub == "stage":
    opts = {}
    i = 2
    while i < len(args):
        opts[args[i]] = args[i + 1]
        i += 2
    for key in ("--guests-dir", "--out-dir", "--target-dir"):
        val = pathlib.Path(opts[key])
        assert val.is_absolute(), f"{key} must be absolute: {val}"
    out_dir = pathlib.Path(opts["--out-dir"])
    kit_dir = out_dir / "erlkonig-guest"
    kit_dir.mkdir(parents=True, exist_ok=True)
    (kit_dir / "kit.json").write_text(json.dumps({
        "name": "erlkonig-guest",
        "guests_dir": opts["--guests-dir"],
        "target_dir": opts["--target-dir"],
    }))
    (kit_dir / "liberlkonig_guest.rlib").write_bytes(b"stub-rlib")
    print(json.dumps({"name": "erlkonig-guest", "file_count": 1}))
elif sub == "verify":
    assert args[2] == "--dir", args
    kit_root = pathlib.Path(args[3])
    assert kit_root.is_absolute(), f"--dir must be absolute: {kit_root}"
    manifest = kit_root / "erlkonig-guest" / "kit.json"
    data = json.loads(manifest.read_text())
    if data.get("tampered"):
        print("KitDigestMismatch", file=sys.stderr)
        sys.exit(1)
    print(json.dumps([data]))
else:
    raise AssertionError(f"unexpected subcommand: {args}")
"""

STUB_ICONS = """#!/usr/bin/env python3
import pathlib, sys
out = pathlib.Path(sys.argv[1]) / "256x256" / "apps"
out.mkdir(parents=True, exist_ok=True)
(out / "ai.erlkonig.app.png").write_bytes(b"PNG")
"""


def write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)
    path.chmod(0o755)


def test_install_user() -> None:
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        home = tmp / "home"
        home.mkdir()
        xdg_data = home / ".local/share"
        # Seed sibling staged dir and data dir that --uninstall must NEVER touch.
        keep_staged = home / ".local/lib/erlkonig/staged/keep.txt"
        keep_staged.parent.mkdir(parents=True)
        keep_staged.write_text("keep")
        keep_pile = xdg_data / "erlkonig/self.pile"
        keep_pile.parent.mkdir(parents=True)
        keep_pile.write_text("pile")

        bundle = tmp / "unpacked"
        write_exec(bundle / "erlkonig", STUB_ERLKONIG)
        shutil.copy2(INSTALL_USER, bundle / "install-user.sh")
        shutil.copy2(REPO / "scripts/linux/ai.erlkonig.app.desktop.in", bundle / "ai.erlkonig.app.desktop.in")
        (bundle / "notices").mkdir()
        (bundle / "notices/manifest.json").write_text("{}")
        (bundle / "notices/README.txt").write_text("ok")
        (bundle / "icons/256x256/apps").mkdir(parents=True)
        (bundle / "icons/256x256/apps/ai.erlkonig.app.png").write_bytes(b"PNG")
        (bundle / "rust-kits/erlkonig-guest").mkdir(parents=True)
        (bundle / "rust-kits/erlkonig-guest/kit.json").write_text(json.dumps({"name": "erlkonig-guest"}))

        env = {"HOME": str(home), "PATH": os.environ["PATH"]}
        subprocess.run([str(bundle / "install-user.sh")], env=env, check=True, capture_output=True)

        installed_kit = home / ".local/lib/erlkonig/rust-kits/erlkonig-guest/kit.json"
        assert installed_kit.is_file(), "rust-kits not installed under ~/.local/lib/erlkonig/rust-kits"
        assert (home / ".local/bin/erlkonig").is_file()

        # Tampered update must fail before replacing existing installed rust-kits.
        (bundle / "rust-kits/erlkonig-guest/kit.json").write_text(
            json.dumps({"name": "erlkonig-guest", "tampered": True})
        )
        bad = subprocess.run([str(bundle / "install-user.sh")], env=env, capture_output=True, text=True)
        assert bad.returncode != 0 and "KitDigestMismatch" in bad.stderr, bad.stderr
        assert not json.loads(installed_kit.read_text()).get("tampered"), "tampered kit overwrote good kit"

        # --uninstall removes rust-kits and bin while preserving sibling staged/ and data dir.
        subprocess.run([str(bundle / "install-user.sh"), "--uninstall"], env=env, check=True, capture_output=True)
        assert not (home / ".local/lib/erlkonig/rust-kits").exists()
        assert not (home / ".local/bin/erlkonig").exists()
        assert keep_staged.read_text() == "keep", "uninstall removed sibling staged directory"
        assert keep_pile.read_text() == "pile", "uninstall removed data directory"


def test_stage_appdir() -> None:
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        work = tmp / "work"
        work.mkdir()
        target = tmp / "target"
        write_exec(target / "release/erlkonig-linux", STUB_ERLKONIG)
        write_exec(target / "release/examples/linux-icons", STUB_ICONS)

        app_root = tmp / "app"
        (app_root / "guests").mkdir(parents=True)
        (app_root / "notices").mkdir(parents=True)
        (app_root / "notices/README.txt").write_text("ok")

        env = {
            "PATH": os.environ["PATH"],
            "APPIMAGE_WORK_ROOT": str(work),
            "ERLKONIG_APP_ROOT": str(app_root),
            "CARGO_TARGET_DIR": str(target),
        }
        subprocess.run(["sh", str(STAGE_APPDIR)], env=env, check=True, capture_output=True)

        kit_json = work / "AppDir/usr/lib/erlkonig/rust-kits/erlkonig-guest/kit.json"
        rlib = work / "AppDir/usr/lib/erlkonig/rust-kits/erlkonig-guest/liberlkonig_guest.rlib"
        assert kit_json.is_file() and rlib.is_file()
        meta = json.loads(kit_json.read_text())
        assert meta["guests_dir"] == str(app_root.resolve() / "guests")
        assert meta["target_dir"] == str(target.resolve() / "rust-kit")
        assert bool(kit_json.stat().st_mode & stat.S_IROTH), "AppDir kit files must be world-readable"


if __name__ == "__main__":
    test_install_user()
    test_stage_appdir()
    print("PASS: linux-rust-kits acceptance checks (install-user + stage-appdir)")

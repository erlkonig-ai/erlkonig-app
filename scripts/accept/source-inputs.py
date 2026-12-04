#!/usr/bin/env python3
"""Exercise the development source fetch and the public release boundary."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

APP = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(APP / "scripts/ci"))
import release_inputs


class SourceInputs(unittest.TestCase):
    def test_checked_in_graph(self):
        manifest = json.loads((APP / "ci/source-inputs.json").read_text())
        release_inputs.validate_sources(manifest)
        self.assertTrue(manifest["activation_requirements"]["all_source_inputs_public"])
        self.assertEqual(hashlib.sha256((APP / "Cargo.lock").read_bytes()).hexdigest(),
                         manifest["app"]["retained_lock_sha256"])
        embedded = json.loads((APP / "ci/embedded-mini/source-inputs.json").read_text())
        release_inputs.validate_sources(embedded, embedded_mini=True)
        with self.assertRaisesRegex(ValueError, "unresolved public sibling"):
            release_inputs.validate_sources(embedded)
        self.assertEqual(hashlib.sha256((APP / "ci/embedded-mini/Cargo.lock").read_bytes()).hexdigest(),
                         embedded["app"]["retained_lock_sha256"])

    def test_verified_fetch_and_retry_after_wrong_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source"
            source.mkdir()
            def git(*args):
                return subprocess.check_output(["git", "-C", str(source), *args], text=True).strip()
            git("init", "--quiet")
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "--allow-empty", "--quiet", "-m", "fixture")
            commit, tree = git("rev-parse", "HEAD"), git("rev-parse", "HEAD^{tree}")
            app = root / "checkout/app"
            (app / "ci").mkdir(parents=True)
            shutil.copytree(APP / "ci/embedded-mini", app / "ci/embedded-mini")
            for name in ("Cargo.toml", "Cargo.lock", "crates/erlkonig-cli/Cargo.toml",
                         "crates/erlkonig-core/Cargo.toml", "crates/erlkonig-core/src/lib.rs"):
                (app / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(APP / name, app / name)
            subprocess.run(["git", "init", "--quiet", str(app)], check=True)
            subprocess.run(["git", "-C", str(app), "add", "."], check=True)
            def fixture_manifest(name):
                result = json.loads((APP / name).read_text())
                for entry in result["siblings"]:
                    if "crate" in entry:
                        entry.clear()
                        entry.update(path="soma", public_ref_verified=True)
                    entry.update(url="https://github.com/fixture/input.git", commit=commit, tree=tree)
                    entry.pop("overlay", None)
                return result
            manifest = fixture_manifest("ci/source-inputs.json")
            embedded = fixture_manifest("ci/embedded-mini/source-inputs.json")
            (app / "ci/embedded-mini/source-inputs.json").write_text(json.dumps(embedded))
            (source / "asset.txt").write_text("desktop fixture\n")
            git("add", "asset.txt")
            desktop_tree = git("write-tree")
            patch = subprocess.check_output(["git", "-C", str(source), "diff", "--cached", "--binary"])
            overlay = {"path": "ci/overlays/test.patch", "sha256": hashlib.sha256(patch).hexdigest(),
                       "tree": desktop_tree}
            (source / "asset.txt").write_text("desktop fixture\nshared delivery fixture\n")
            second_patch = subprocess.check_output(["git", "-C", str(source), "diff", "--binary"])
            git("add", "asset.txt")
            final_tree = git("write-tree")
            second = {"path": "ci/overlays/test-delivery.patch", "sha256": hashlib.sha256(second_patch).hexdigest(),
                      "tree": final_tree}
            manifest["siblings"][0]["overlay"] = [overlay, second]
            env = {**os.environ, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
                   "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": f"url.{source.as_uri()}.insteadOf",
                   "GIT_CONFIG_VALUE_0": "https://github.com/fixture/input.git"}
            def fetch(*options):
                (app / "ci/overlays").mkdir(exist_ok=True)
                (app / overlay["path"]).write_bytes(patch)
                (app / second["path"]).write_bytes(second_patch)
                (app / "ci/source-inputs.json").write_text(json.dumps(manifest))
                return subprocess.run([sys.executable, release_inputs.__file__, "--app", str(app),
                                       "--fetch-development-sources", *options], env=env, capture_output=True, text=True)
            manifest["siblings"][-1]["tree"] = "0" * 40
            result = fetch()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("fetched source identity mismatch", result.stderr)
            self.assertEqual(list(app.parent.iterdir()), [app])
            manifest["siblings"][-1]["tree"] = tree
            result = fetch()
            self.assertEqual(result.returncode, 0, result.stderr)
            for entry in manifest["siblings"]:
                checked_out = subprocess.check_output(
                    ["git", "-C", str(app.parent / entry["path"]), "write-tree"], text=True).strip()
                self.assertEqual(checked_out, final_tree if "overlay" in entry else tree)
            self.assertIn("sibling output already exists", fetch().stderr)
            result = fetch("--embedded-mini")
            self.assertEqual(result.returncode, 0, result.stderr)
            alternate = app.parent / "erlkonig-embedded-mini"
            self.assertFalse((alternate / manifest["siblings"][0]["path"] / "asset.txt").exists())
            self.assertFalse((app.parent / "drive").exists())
            self.assertTrue((alternate / "drive/.git").is_dir())
            self.assertTrue((alternate / "erlkonig-app/crates/erlkonig-core/src/lib.rs").samefile(
                app / "crates/erlkonig-core/src/lib.rs"))


if __name__ == "__main__":
    unittest.main()

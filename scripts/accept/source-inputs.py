#!/usr/bin/env python3
"""Exercise the development source fetch and the public release boundary.

CheckedInGraph reads the checked-in profiles and reports each drift on its
own. The other tests use synthetic fixtures only, so a drift in the checked-in
graph cannot hide a broken mechanism, and the reverse.
"""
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


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class CheckedInGraph(unittest.TestCase):
    # A retained lock digest may only be refreshed together with sibling pins
    # whose development fetch reproduces that lock under `cargo --locked`.
    # Refreshing the digest alone makes this test pass while the fetched
    # sources no longer build the checkout.

    def test_ordinary_profile(self):
        manifest = json.loads((APP / "ci/source-inputs.json").read_text())
        release_inputs.validate_sources(manifest)
        self.assertTrue(manifest["activation_requirements"]["all_source_inputs_public"])
        with self.subTest("lock Git sources are verified pins"):
            release_inputs.validate_git_sources(manifest, (APP / "Cargo.lock").read_text())
        with self.subTest("retained lock"):
            self.assertEqual(sha256(APP / "Cargo.lock"), manifest["app"]["retained_lock_sha256"])

    def test_embedded_profile(self):
        config = APP / "ci/embedded-mini"
        embedded = json.loads((config / "source-inputs.json").read_text())
        release_inputs.validate_sources(embedded, embedded_mini=True)
        with self.assertRaisesRegex(ValueError, "unresolved public sibling"):
            release_inputs.validate_sources(embedded)
        with self.subTest("lock Git sources are verified pins"):
            release_inputs.validate_git_sources(embedded, (config / "Cargo.lock").read_text())
        with self.subTest("retained lock"):
            self.assertEqual(sha256(config / "Cargo.lock"), embedded["app"]["retained_lock_sha256"])
        with self.subTest("retained workspace patch"):
            self.assertEqual(sha256(config / "workspace.patch"), embedded["app"]["workspace_patch_sha256"])
        with self.subTest("workspace patch applies to the checked-in manifests"):
            tracked = subprocess.check_output(["git", "-C", str(APP), "ls-files", "-z"]).decode().split("\0")
            with tempfile.TemporaryDirectory() as tmp:
                for name in tracked:
                    if Path(name).name == "Cargo.toml":
                        (Path(tmp) / name).parent.mkdir(parents=True, exist_ok=True)
                        shutil.copyfile(APP / name, Path(tmp) / name)
                result = subprocess.run(["git", "apply", "--no-index", "--check", str(config / "workspace.patch")],
                                        cwd=tmp, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)


GIT_A = "a" * 40
GIT_B = "b" * 40


def synthetic_lock(*sources):
    packages = ['[[package]]\nname = "registry-dep"\nversion = "1.0.0"\n'
                'source = "registry+https://github.com/rust-lang/crates.io-index"\n']
    for index, source in enumerate(sources):
        packages.append(f'[[package]]\nname = "git-dep-{index}"\nversion = "0.1.0"\nsource = "git+{source}"\n')
    return "version = 4\n\n" + "\n".join(packages)


def pin(package, url, commit):
    return {"package": package, "url": url, "commit": commit, "public_ref_verified": True}


class GitSources(unittest.TestCase):
    def test_pins_match_lock_exactly(self):
        lock = synthetic_lock(f"https://github.com/fixture/a.git?rev={GIT_A[:10]}#{GIT_A}",
                              f"https://github.com/fixture/b?rev={GIT_B}#{GIT_B}")
        pins = [pin("a", "https://github.com/fixture/a.git", GIT_A), pin("b", "https://github.com/fixture/b", GIT_B)]
        release_inputs.validate_git_sources({"git_patches": pins}, lock)
        with self.assertRaisesRegex(ValueError, "without a verified source pin: https://github.com/fixture/b " + GIT_B):
            release_inputs.validate_git_sources({"git_patches": pins[:1]}, lock)
        with self.assertRaisesRegex(ValueError, "absent from Cargo.lock: https://github.com/fixture/c " + GIT_A):
            release_inputs.validate_git_sources(
                {"git_patches": pins + [pin("c", "https://github.com/fixture/c", GIT_A)]}, lock)
        moved = [pins[0], pin("b", "https://github.com/fixture/b", GIT_A)]
        with self.assertRaisesRegex(ValueError, "without a verified source pin: https://github.com/fixture/b " + GIT_B):
            release_inputs.validate_git_sources({"git_patches": moved}, lock)
        with self.assertRaisesRegex(ValueError, "not a revision pin"):
            release_inputs.validate_git_sources(
                {"git_patches": pins}, synthetic_lock(f"https://github.com/fixture/a?branch=main#{GIT_A}"))
        for suffix in ("", "?rev=" + GIT_B):
            with self.subTest(suffix=suffix), self.assertRaisesRegex(ValueError, "not a revision pin"):
                release_inputs.validate_git_sources(
                    {"git_patches": pins[:1]}, synthetic_lock(f"https://github.com/fixture/a{suffix}#{GIT_A}"))

    def test_release_validation_refuses_unpinned_lock_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "ci/toolchains").mkdir(parents=True)
            (root / "scripts/app-icon").mkdir(parents=True)
            for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"):
                (root / "ci/toolchains" / f"{target}.json").write_text("{}")
            lock = synthetic_lock(f"https://github.com/fixture/a?rev={GIT_A}#{GIT_A}",
                                  f"https://github.com/fixture/b?rev={GIT_B}#{GIT_B}")
            (root / "Cargo.lock").write_text(lock)
            (root / "scripts/app-icon/Cargo.lock").write_text("icon\n")
            manifest = json.loads((APP / "ci/source-inputs.json").read_text())
            manifest["activation_requirements"] = {key: True for key in manifest["activation_requirements"]}
            manifest["app"]["retained_lock_sha256"] = sha256(root / "Cargo.lock")
            manifest["app"]["icon_lock_sha256"] = sha256(root / "scripts/app-icon/Cargo.lock")
            manifest["git_patches"] = [pin("a", "https://github.com/fixture/a", GIT_A)]
            (root / "ci/source-inputs.json").write_text(json.dumps(manifest))
            with self.assertRaisesRegex(ValueError, "without a verified source pin: https://github.com/fixture/b"):
                release_inputs.validate(root, None)
            manifest["git_patches"].append(pin("b", "https://github.com/fixture/b", GIT_B))
            (root / "ci/source-inputs.json").write_text(json.dumps(manifest))
            release_inputs.validate(root, None)


class Fixture:
    """A local Git source with a base commit and two stacked overlays."""

    def __init__(self, root):
        self.source = root / "source"
        self.source.mkdir()
        self.git("init", "--quiet")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "commit", "--allow-empty", "--quiet", "-m", "fixture")
        self.commit, self.tree = self.git("rev-parse", "HEAD"), self.git("rev-parse", "HEAD^{tree}")
        (self.source / "asset.txt").write_text("desktop fixture\n")
        self.git("add", "asset.txt")
        desktop_tree = self.git("write-tree")
        self.patch = subprocess.check_output(["git", "-C", str(self.source), "diff", "--cached", "--binary"])
        self.overlay = {"path": "ci/overlays/test.patch", "sha256": hashlib.sha256(self.patch).hexdigest(),
                        "tree": desktop_tree}
        (self.source / "asset.txt").write_text("desktop fixture\nshared delivery fixture\n")
        self.second_patch = subprocess.check_output(["git", "-C", str(self.source), "diff", "--binary"])
        self.git("add", "asset.txt")
        self.final_tree = self.git("write-tree")
        self.second = {"path": "ci/overlays/test-delivery.patch",
                       "sha256": hashlib.sha256(self.second_patch).hexdigest(), "tree": self.final_tree}
        self.env = {**os.environ, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": f"url.{self.source.as_uri()}.insteadOf",
                    "GIT_CONFIG_VALUE_0": "https://github.com/fixture/input.git"}

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.source), *args], text=True).strip()

    def manifest(self, name):
        """The checked-in source closure, every input pointed at the fixture."""
        result = json.loads((APP / name).read_text())
        for entry in result["siblings"]:
            if "crate" in entry:
                entry.clear()
                entry.update(path="soma", public_ref_verified=True)
            entry.update(url="https://github.com/fixture/input.git", commit=self.commit, tree=self.tree)
            entry.pop("overlay", None)
        result["git_patches"] = [pin("fixture", "https://github.com/fixture/input.git", self.commit)]
        return result

    def run(self, app, *options):
        return subprocess.run([sys.executable, release_inputs.__file__, "--app", str(app),
                               "--fetch-development-sources", *options],
                              env=self.env, capture_output=True, text=True)


class DevelopmentFetch(unittest.TestCase):
    def test_verified_fetch_and_retry_after_wrong_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Fixture(Path(tmp))
            app = Path(tmp) / "checkout/app"
            (app / "ci/overlays").mkdir(parents=True)
            (app / fixture.overlay["path"]).write_bytes(fixture.patch)
            (app / fixture.second["path"]).write_bytes(fixture.second_patch)
            manifest = fixture.manifest("ci/source-inputs.json")
            manifest["siblings"][0]["overlay"] = [fixture.overlay, fixture.second]
            def fetch():
                (app / "ci/source-inputs.json").write_text(json.dumps(manifest))
                return fixture.run(app)
            locked = f"https://github.com/fixture/input.git?rev={fixture.commit}#{fixture.commit}"
            extra = f"https://github.com/fixture/other?rev={GIT_B}#{GIT_B}"
            (app / "Cargo.lock").write_text(synthetic_lock(locked, extra).replace("source = ", "source="))
            self.assertIn("without a verified source pin", fetch().stderr)
            self.assertEqual(list(app.parent.iterdir()), [app])
            (app / "Cargo.lock").write_text(synthetic_lock(locked))
            manifest["siblings"][-1]["tree"] = "0" * 40
            result = fetch()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("fetched source identity mismatch", result.stderr)
            self.assertEqual(list(app.parent.iterdir()), [app])
            manifest["siblings"][-1]["tree"] = fixture.tree
            result = fetch()
            self.assertEqual(result.returncode, 0, result.stderr)
            for entry in manifest["siblings"]:
                checked_out = subprocess.check_output(
                    ["git", "-C", str(app.parent / entry["path"]), "write-tree"], text=True).strip()
                self.assertEqual(checked_out, fixture.final_tree if "overlay" in entry else fixture.tree)
            self.assertIn("sibling output already exists", fetch().stderr)

    def test_embedded_workspace_preparation(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Fixture(Path(tmp))
            app = Path(tmp) / "checkout/app"
            config = app / "ci/embedded-mini"
            config.mkdir(parents=True)
            (app / "crates/erlkonig-core/src").mkdir(parents=True)
            (app / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/erlkonig-core"]\n')
            (app / "Cargo.lock").write_text("version = 4\n# ordinary lock, replaced in the alternate workspace\n")
            (app / "crates/erlkonig-core/Cargo.toml").write_text('[package]\nname = "erlkonig-core"\n')
            (app / "crates/erlkonig-core/src/lib.rs").write_text("")
            (config / "workspace.patch").write_text(
                "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1,2 +1,3 @@\n [workspace]\n"
                ' members = ["crates/erlkonig-core"]\n+exclude = ["embedded"]\n')
            subprocess.run(["git", "init", "--quiet", str(app)], check=True)
            subprocess.run(["git", "-C", str(app), "add", "."], check=True)
            embedded = fixture.manifest("ci/embedded-mini/source-inputs.json")
            locked = f"https://github.com/fixture/input.git?rev={fixture.commit}#{fixture.commit}"
            def prepare(lock):
                (config / "Cargo.lock").write_text(lock)
                embedded["app"] = {"retained_lock_sha256": sha256(config / "Cargo.lock"),
                                   "workspace_patch_sha256": sha256(config / "workspace.patch")}
                (config / "source-inputs.json").write_text(json.dumps(embedded))
                return fixture.run(app, "--embedded-mini")
            alternate = app.parent / "erlkonig-embedded-mini"
            result = prepare(synthetic_lock(locked, f"https://github.com/fixture/other?rev={GIT_B}#{GIT_B}"))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("without a verified source pin: https://github.com/fixture/other", result.stderr)
            self.assertEqual(list(app.parent.iterdir()), [app])
            (config / "source-inputs.json").write_text(json.dumps(
                {**embedded, "app": {**embedded["app"], "workspace_patch_sha256": "0" * 64}}))
            result = fixture.run(app, "--embedded-mini")
            self.assertIn("embedded workspace input mismatch: workspace.patch", result.stderr)
            self.assertEqual(list(app.parent.iterdir()), [app])
            result = prepare(synthetic_lock(locked))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(sorted(p.name for p in app.parent.iterdir()), ["app", "erlkonig-embedded-mini"])
            self.assertTrue((alternate / "drive/.git").is_dir())
            self.assertFalse((alternate / "faculties/asset.txt").exists())
            self.assertIn('exclude = ["embedded"]', (alternate / "erlkonig-app/Cargo.toml").read_text())
            self.assertEqual((alternate / "erlkonig-app/Cargo.lock").read_text(), synthetic_lock(locked))
            self.assertTrue((alternate / "erlkonig-app/crates/erlkonig-core/src/lib.rs").samefile(
                app / "crates/erlkonig-core/src/lib.rs"))


if __name__ == "__main__":
    unittest.main()

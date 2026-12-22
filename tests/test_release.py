"""static checks on .github/workflows/release.yml and release build hygiene."""

import os
import pathlib
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/release.yml"
NOTES = ROOT / ".github/release-notes.md"
MAKEFILE = ROOT / "Makefile"
SHA_USES = re.compile(r"^\s*-?\s*uses:\s*([^\s#]+)")
FULL_SHA = re.compile(r"^[^@]+@[0-9a-f]{40}$")
BAD_TAG_GLOB = re.compile(r"v\[0-9\]\+")
LOCAL_PATH = re.compile(r"(/home/|/Users/)")
PRIVATE_LAN = re.compile(r"\b10\.1\.\d+\.\d+\b")


class ReleaseWorkflowTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text(encoding="utf-8") if WORKFLOW.is_file() else ""
        cls.makefile = MAKEFILE.read_text(encoding="utf-8")

    def test_exists_and_ascii(self):
        self.assertTrue(WORKFLOW.is_file(), "missing .github/workflows/release.yml")
        self.assertTrue(self.text.isascii(), "workflow must be ASCII only")

    def test_tag_glob_has_no_regex_plus(self):
        top = self.text.split("\njobs:", 1)[0]
        self.assertIsNone(
            BAD_TAG_GLOB.search(top),
            "github actions tag filters use glob syntax, not regex '+'",
        )
        self.assertIn("v[0-9]*.[0-9]*.[0-9]*", top)
        self.assertIn(r"^v[0-9]+\.[0-9]+\.[0-9]+$", self.text)

    def test_actions_pinned_to_full_sha(self):
        uses = [
            m.group(1)
            for line in self.text.splitlines()
            if (m := SHA_USES.match(line))
        ]
        self.assertTrue(uses, "expected at least one uses: step")
        for ref in uses:
            self.assertRegex(ref, FULL_SHA, f"action not pinned to 40-char sha: {ref}")

    def test_concurrency_and_least_privilege(self):
        self.assertIn("cancel-in-progress: false", self.text)
        top = self.text.split("\njobs:", 1)[0]
        self.assertIn("contents: read", top)
        self.assertNotIn("contents: write", top)

    def test_no_workflow_level_secrets(self):
        top = self.text.split("\njobs:", 1)[0]
        self.assertNotIn("secrets.", top, "scope secrets to individual steps, not workflow env")

    def test_deterministic_mise_and_gh_release(self):
        self.assertIn('MISE_AUTO_INSTALL: "0"', self.text)
        self.assertNotIn("softprops/action-gh-release", self.text)
        self.assertIn("gh release create", self.text)
        self.assertIn("SHA256SUMS", self.text)

    def test_release_builds_locked_remapped_and_clean(self):
        combined = self.text + "\n" + self.makefile
        self.assertIn("--locked", combined)
        self.assertIn("--remap-path-prefix", combined)
        self.assertIn("release-firmware", self.text)
        self.assertIn("release-server", self.text)
        # firmware release target must scrub local nanodrip.env credentials
        for var in ("NANODRIP_WIFI_SSID", "NANODRIP_WIFI_PASS", "NANODRIP_MQTT_PASS", "NANODRIP_NIGHTSCOUT_SECRET"):
            self.assertIn(f"-u {var}", self.makefile)

    def test_no_leaked_paths_or_private_lan_refs(self):
        self.assertIsNone(LOCAL_PATH.search(self.text), "workflow contains local home path")
        self.assertIsNone(PRIVATE_LAN.search(self.text), "workflow contains private LAN IP")
        for rel in ("tools/import_keys.py", "nanodrip.env.example", "README.md"):
            content = (ROOT / rel).read_text(encoding="utf-8")
            self.assertIsNone(LOCAL_PATH.search(content), f"{rel} contains local home path")
            self.assertIsNone(PRIVATE_LAN.search(content), f"{rel} contains private LAN IP")

    def test_manifest_version_matches_tag_and_no_build_rs_override(self):
        self.assertIn("GITHUB_REF_NAME#v", self.text, "check job must verify manifest version == tag")
        self.assertIn("firmware/Cargo.toml", self.text, "check job must verify firmware/Cargo.toml version")
        ws = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        fw = tomllib.loads((ROOT / "firmware/Cargo.toml").read_text(encoding="utf-8"))
        ws_ver = ws["workspace"]["package"]["version"]
        fw_ver = fw["package"]["version"]
        self.assertEqual(ws_ver, fw_ver, "workspace and firmware Cargo.toml versions must match")
        self.assertFalse(
            (ROOT / "crates/nanodrip-server/build.rs").exists(),
            "nanodrip-server must use CARGO_PKG_VERSION instead of a build.rs tag override",
        )
        fw_build = (ROOT / "firmware/build.rs").read_text(encoding="utf-8")
        self.assertNotIn("APP_VERSION", fw_build, "firmware/build.rs must not override version")
        self.assertNotIn("git", fw_build, "firmware/build.rs must not invoke git")

    def test_bump_script_and_makefile_target(self):
        self.assertIn("bump:", self.makefile)
        self.assertIn("tools/bump.py", self.makefile)
        script = ROOT / "tools/bump.py"
        self.assertTrue(script.is_file(), "missing tools/bump.py")
        self.assertNotIn(
            "subprocess",
            script.read_text(encoding="utf-8"),
            "tools/bump.py must patch Cargo.lock directly without spawning cargo or git",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            empty_cargo_home = root / "empty-cargo-home"
            empty_cargo_home.mkdir()
            (root / "crates/nanodrip-app").mkdir(parents=True)
            (root / "firmware").mkdir()
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/nanodrip-app"]\n\n'
                '[workspace.package]\nversion = "0.1.3"\n',
                encoding="utf-8",
            )
            (root / "crates/nanodrip-app/Cargo.toml").write_text(
                '[package]\nname = "nanodrip-app"\nversion.workspace = true\n',
                encoding="utf-8",
            )
            (root / "firmware/Cargo.toml").write_text(
                '[package]\nname = "nanodrip-firmware"\nversion = "0.1.3"\n',
                encoding="utf-8",
            )
            sample_lock = (
                'version = 4\n\n'
                '[[package]]\nname = "thirdparty"\nversion = "0.1.3"\n'
                'source = "registry+https://github.com/rust-lang/crates.io-index"\n\n'
                '[[package]]\nname = "nanodrip-app"\nversion = "0.1.3"\n'
            )
            fw_lock = (
                sample_lock
                + '\n[[package]]\nname = "nanodrip-firmware"\nversion = "0.1.3"\n'
            )
            (root / "Cargo.lock").write_text(sample_lock, encoding="utf-8")
            (root / "firmware/Cargo.lock").write_text(fw_lock, encoding="utf-8")
            env = {**os.environ, "CARGO_HOME": str(empty_cargo_home)}

            # default minor bump resets patch to 0 and patches both lockfiles with empty CARGO_HOME
            out = subprocess.run(
                [sys.executable, str(script), "--root", str(root)],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            ).stdout
            self.assertIn("0.1.3 -> 0.2.0", out)
            self.assertIn("git tag v0.2.0", out)
            self.assertIn('version = "0.2.0"', (root / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertIn('version = "0.2.0"', (root / "firmware/Cargo.toml").read_text(encoding="utf-8"))
            root_lock_after = (root / "Cargo.lock").read_text(encoding="utf-8")
            fw_lock_after = (root / "firmware/Cargo.lock").read_text(encoding="utf-8")
            self.assertIn('name = "thirdparty"\nversion = "0.1.3"', root_lock_after)
            self.assertIn('name = "nanodrip-app"\nversion = "0.2.0"', root_lock_after)
            self.assertIn('name = "thirdparty"\nversion = "0.1.3"', fw_lock_after)
            self.assertIn('name = "nanodrip-app"\nversion = "0.2.0"', fw_lock_after)
            self.assertIn('name = "nanodrip-firmware"\nversion = "0.2.0"', fw_lock_after)

            # patch bump
            subprocess.run(
                [sys.executable, str(script), "--root", str(root), "--level", "patch"],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertIn('version = "0.2.1"', (root / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertIn('version = "0.2.1"', (root / "firmware/Cargo.toml").read_text(encoding="utf-8"))

            # explicit version
            subprocess.run(
                [sys.executable, str(script), "--root", str(root), "--version", "1.0.0"],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertIn('version = "1.0.0"', (root / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertIn('version = "1.0.0"', (root / "firmware/Cargo.toml").read_text(encoding="utf-8"))

    def test_wasm_build_preserves_host_toolchain_and_espup_valid(self):
        app_build = (ROOT / "crates/nanodrip-app/build.rs").read_text(encoding="utf-8")
        self.assertIn('== Ok("esp")', app_build, "build.rs must preserve non-esp RUSTUP_TOOLCHAIN")
        self.assertIn("HOST_RUSTUP_TOOLCHAIN", app_build)
        self.assertIn("HOST_RUSTUP_TOOLCHAIN", self.makefile)
        mise = (ROOT / "mise.toml").read_text(encoding="utf-8")
        self.assertNotIn('"github:esp-rs/espup" = "0.18.0"', mise, "espup 0.18.0 was removed upstream")

    def test_release_notes_and_publish_prepend(self):
        self.assertTrue(NOTES.is_file(), "missing .github/release-notes.md")
        notes = NOTES.read_text(encoding="utf-8")
        self.assertTrue(notes.isascii(), "release-notes.md must be ASCII only")
        self.assertIn("## install", notes)
        self.assertIn("## quick start", notes)
        self.assertIn(
            "reap install -a 'nanodrip-server-*linux-musl*.tar.gz' github.com/khimaros/nanodrip",
            notes,
        )
        self.assertIn("espflash", notes)
        self.assertIn("SHA256SUMS", notes)
        self.assertIsNone(LOCAL_PATH.search(notes), "release-notes.md contains local home path")
        self.assertIsNone(PRIVATE_LAN.search(notes), "release-notes.md contains private LAN IP")

        publish = self.text.split("\n  publish:", 1)[1]
        self.assertIn("actions/checkout@", publish, "publish job must checkout .github/release-notes.md")
        self.assertIn('--notes "$(cat .github/release-notes.md)"', publish)
        self.assertIn("--generate-notes", publish)

    def test_makefile_standard_targets_and_prerequisites(self):
        for target in (
            "build:",
            "lint:",
            "test:",
            "test-e2e:",
            "precommit:",
            "bump:",
            "release:",
            "clean:",
            "clean-intermediates:",
        ):
            self.assertIn(target, self.makefile, f"missing standard Makefile target {target}")
        self.assertIn("precommit: lint build test", self.makefile)
        self.assertIn("firmware: $(ESP_EXPORT)", self.makefile)
        self.assertIn("release-firmware: $(ESP_EXPORT)", self.makefile)
        self.assertIn("release: release-checksums", self.makefile)
        self.assertIn("release-checksums: release-firmware release-server-x86_64 release-server-aarch64", self.makefile)
        mise = (ROOT / "mise.toml").read_text(encoding="utf-8")
        self.assertIn("ruff =", mise, "ruff must be pinned in mise.toml")
        self.assertNotIn("uv run --with ruff", self.makefile, "use mise-pinned ruff instead of unpinned uv --with")


if __name__ == "__main__":
    unittest.main()

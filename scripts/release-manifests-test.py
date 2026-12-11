#!/usr/bin/env python3
"""Tests of scripts/release-manifests.py. No network, no GitHub: only temporary files.

    python scripts/release-manifests-test.py

The repository names are not repeated here. They are read from where the release really takes
them: the legacy name from LEGACY_RELEASES_REPO in .github/workflows/release.yml, the current
one from the updater endpoint in app/src-tauri/tauri.conf.json. The tests in
app/src-tauri/src/updater.rs check the same two values against what installed versions accept.
"""
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SCRIPT = os.path.join(HERE, "release-manifests.py")

spec = importlib.util.spec_from_file_location("release_manifests", SCRIPT)
manifests = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manifests)


def workflow_text():
    with open(os.path.join(ROOT, ".github", "workflows", "release.yml"), encoding="utf-8") as file:
        return file.read()


def legacy_repo():
    match = re.search(r"^  LEGACY_RELEASES_REPO:[ \t]*(\S+)[ \t]*$", workflow_text(), re.MULTILINE)
    assert match, "release.yml must set LEGACY_RELEASES_REPO"
    return match.group(1)


def current_repo():
    with open(os.path.join(ROOT, "app", "src-tauri", "tauri.conf.json"), encoding="utf-8") as file:
        endpoint = json.load(file)["plugins"]["updater"]["endpoints"][0]
    match = re.fullmatch(
        r"https://github\.com/([^/]+/[^/]+)/releases/latest/download/" + re.escape(manifests.MANIFEST),
        endpoint,
    )
    assert match, f"unexpected updater endpoint {endpoint}"
    return match.group(1)


def fake_dist(directory, version, skip=()):
    names = manifests.artifact_names(version)
    files = {
        names["windows"]: "exe",
        names["windows"] + ".sig": "V0lOLXNpZ25hdHVyZQ==\r\n",
        names["mac_archive"]: "tar",
        names["mac_archive"] + ".sig": "TUFDLXNpZ25h\ndHVyZQ==\n",
        names["mac_image"]: "dmg",
    }
    for name, content in files.items():
        if name not in skip:
            with open(os.path.join(directory, name), "w", encoding="utf-8", newline="") as file:
                file.write(content)


class TwoGenerations(unittest.TestCase):
    def check_release(self, version):
        tag = f"v{version}"
        new, old = current_repo(), legacy_repo()
        self.assertNotEqual(new.lower(), old.lower())
        with tempfile.TemporaryDirectory() as dist:
            fake_dist(dist, version)
            written = manifests.generate(
                dist, version, tag, new, old, "• Fixed: something.\n\nWorks with 0.8.0.", "2026-01-01T00:00:00Z"
            )
            on_disk = {}
            for name in ("latest.json", "latest-v2.json"):
                with open(os.path.join(dist, name), encoding="utf-8") as file:
                    on_disk[name] = json.load(file)
        self.assertEqual(on_disk, written)

        legacy, current = on_disk["latest.json"], on_disk["latest-v2.json"]
        old_prefix = f"https://github.com/{old}/releases/download/{tag}/"
        new_prefix = f"https://github.com/{new}/releases/download/{tag}/"
        windows = f"Seam_{version}_x64-setup.exe"
        mac = f"Seam_{version}_universal.app.tar.gz"
        platforms = ["windows-x86_64", "darwin-aarch64", "darwin-x86_64", "darwin-universal"]

        for manifest, prefix, other in ((legacy, old_prefix, new), (current, new_prefix, old)):
            self.assertEqual(sorted(manifest["platforms"]), sorted(platforms))
            self.assertEqual(manifest["platforms"]["windows-x86_64"]["url"], prefix + windows)
            for name in platforms[1:]:
                self.assertEqual(manifest["platforms"][name]["url"], prefix + mac)
            # Not one link of a generation points at the other generation's address.
            self.assertNotIn(f"/{other}/", json.dumps(manifest))

        # Apart from the links the two files are the same release: version, notes, date and
        # signatures (carriage returns and line breaks removed from the .sig files).
        for key in ("version", "notes", "pub_date"):
            self.assertEqual(legacy[key], current[key])
        self.assertEqual(legacy["version"], version)
        self.assertEqual(legacy["notes"], "• Fixed: something.\n\nWorks with 0.8.0.")
        for name in platforms:
            self.assertEqual(legacy["platforms"][name]["signature"], current["platforms"][name]["signature"])
        self.assertEqual(legacy["platforms"]["windows-x86_64"]["signature"], "V0lOLXNpZ25hdHVyZQ==")
        self.assertEqual(legacy["platforms"]["darwin-aarch64"]["signature"], "TUFDLXNpZ25hdHVyZQ==")

    def test_stable_tag(self):
        self.check_release("0.8.5")

    def test_beta_tag(self):
        self.check_release("0.8.6-beta.1")

    def test_file_names_old_installs_read_are_kept(self):
        # 0.8.4 and older ask for exactly this name; 0.8.5 and newer for the other.
        self.assertEqual(manifests.LEGACY_MANIFEST, "latest.json")
        self.assertEqual(manifests.MANIFEST, "latest-v2.json")

    def test_workflow_publishes_both_generations(self):
        text = workflow_text()
        self.assertIn('--legacy-repo "$LEGACY_RELEASES_REPO"', text)
        self.assertIn('--repo "$RELEASES_REPO"', text)
        self.assertEqual(text.count("dist/latest.json dist/latest-v2.json"), 2)
        self.assertIn('"beta.json:latest.json" "beta-v2.json:latest-v2.json"', text)
        self.assertIn(
            'EXPECTED_ENDPOINT="https://github.com/${RELEASES_REPO}/releases/latest/download/latest-v2.json"',
            text,
        )


class Refusals(unittest.TestCase):
    def generate(self, dist, version="0.8.5", tag=None, repo=None, legacy=None):
        return manifests.generate(
            dist,
            version,
            tag or f"v{version}",
            current_repo() if repo is None else repo,
            legacy_repo() if legacy is None else legacy,
            "",
            "2026-01-01T00:00:00Z",
        )

    def test_missing_artifact(self):
        with tempfile.TemporaryDirectory() as dist:
            fake_dist(dist, "0.8.5", skip=("Seam_0.8.5_universal.dmg",))
            with self.assertRaises(manifests.ManifestError):
                self.generate(dist)
            self.assertFalse(os.path.exists(os.path.join(dist, "latest.json")))

    def test_empty_signature(self):
        with tempfile.TemporaryDirectory() as dist:
            fake_dist(dist, "0.8.5")
            with open(os.path.join(dist, "Seam_0.8.5_x64-setup.exe.sig"), "w") as file:
                file.write("\n")
            with self.assertRaises(manifests.ManifestError):
                self.generate(dist)

    def test_bad_arguments(self):
        with tempfile.TemporaryDirectory() as dist:
            fake_dist(dist, "0.8.5")
            for kwargs in (
                {"tag": "v0.8.6"},
                {"version": "0.8.5-rc1"},
                {"legacy": ""},
                {"legacy": "not a repository"},
                {"repo": "owner/repo/extra"},
                # The same repository twice would silently drop one generation.
                {"legacy": current_repo().upper()},
            ):
                with self.assertRaises(manifests.ManifestError, msg=str(kwargs)):
                    self.generate(dist, **kwargs)

    def test_command_line(self):
        with tempfile.TemporaryDirectory() as dist:
            fake_dist(dist, "0.8.5")
            env = dict(os.environ, RELEASE_NOTES="line one\nline two")
            command = [
                sys.executable, SCRIPT, "--dist", dist, "--version", "0.8.5", "--tag", "v0.8.5",
                "--repo", current_repo(), "--legacy-repo", legacy_repo(), "--notes-env", "RELEASE_NOTES",
            ]
            done = subprocess.run(command, env=env, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            with open(os.path.join(dist, "latest-v2.json"), encoding="utf-8") as file:
                manifest = json.load(file)
            self.assertEqual(manifest["notes"], "line one\nline two")
            self.assertRegex(manifest["pub_date"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")

            failed = subprocess.run(command[:-2] + ["--tag", "v9.9.9"], env=env, capture_output=True, text=True)
            self.assertEqual(failed.returncode, 1)
            self.assertIn("::error::", failed.stderr)


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Writes the update manifests of one Seam release, for the release workflow.

    release-manifests.py --dist DIR --version X.Y.Z --tag vX.Y.Z \\
        --repo OWNER/REPO --legacy-repo OLD_OWNER/REPO [--notes-env NOTES] [--pub-date ISO]

Two files are written into DIR. They announce the same version with the same signatures and
differ only in where the download links point:

    latest-v2.json   read by Seam 0.8.5 and newer. Links are under
                     https://github.com/<repo>/releases/download/<tag>/.
    latest.json      read by Seam 0.8.4 and older. Links are under
                     https://github.com/<legacy-repo>/releases/download/<tag>/, the address the
                     repository had when those versions were built. They accept no other address
                     on github.com, and GitHub redirects it to the repository's current one.

The same two files are copied to beta-v2.json and beta.json of the "update-channel" release.

DIR must already hold the signed artifacts:
    Seam_<version>_x64-setup.exe, .exe.sig, Seam_<version>_universal.app.tar.gz, .tar.gz.sig,
    Seam_<version>_universal.dmg

The update notes are read from the environment variable named by --notes-env (default NOTES).
"""
import argparse
import datetime
import json
import os
import re
import sys

MANIFEST = "latest-v2.json"
LEGACY_MANIFEST = "latest.json"

VERSION = re.compile(r"\d+\.\d+\.\d+(?:-beta\.[1-9]\d*)?")
REPO = re.compile(r"[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9._-]+")
PLATFORMS_WINDOWS = ("windows-x86_64",)
PLATFORMS_MAC = ("darwin-aarch64", "darwin-x86_64", "darwin-universal")


class ManifestError(Exception):
    pass


def artifact_names(version):
    """The file names of one release, as the build jobs produce them."""
    return {
        "windows": f"Seam_{version}_x64-setup.exe",
        "mac_archive": f"Seam_{version}_universal.app.tar.gz",
        "mac_image": f"Seam_{version}_universal.dmg",
    }


def download_prefix(repo, tag):
    return f"https://github.com/{repo}/releases/download/{tag}/"


def build_manifest(version, tag, repo, notes, pub_date, windows_signature, mac_signature):
    """One manifest in the format of the Tauri updater, with links into `repo`."""
    names = artifact_names(version)
    prefix = download_prefix(repo, tag)
    windows = {"signature": windows_signature, "url": prefix + names["windows"]}
    mac = {"signature": mac_signature, "url": prefix + names["mac_archive"]}
    platforms = {name: dict(windows) for name in PLATFORMS_WINDOWS}
    platforms.update({name: dict(mac) for name in PLATFORMS_MAC})
    return {"version": version, "notes": notes, "pub_date": pub_date, "platforms": platforms}


def check_manifest(manifest, repo, tag):
    """Refuses a manifest that an installed Seam would reject or that points anywhere else."""
    prefix = download_prefix(repo, tag)
    if not manifest.get("version"):
        raise ManifestError("manifest has no version")
    for name in PLATFORMS_WINDOWS + PLATFORMS_MAC:
        entry = manifest["platforms"].get(name) or {}
        url = entry.get("url", "")
        if not entry.get("signature"):
            raise ManifestError(f"{name}: empty signature")
        if not url.startswith(prefix) or len(url) == len(prefix) or "/" in url[len(prefix):]:
            raise ManifestError(f"{name}: download link {url!r} is not a file under {prefix}")


def read_signature(path):
    with open(path, encoding="utf-8") as file:
        signature = "".join(file.read().split())
    if not signature:
        raise ManifestError(f"empty signature file {path}")
    return signature


def generate(dist, version, tag, repo, legacy_repo, notes, pub_date):
    """Writes both manifests into `dist` and returns {file name: manifest}."""
    if not VERSION.fullmatch(version):
        raise ManifestError(f"version {version!r} must be X.Y.Z or X.Y.Z-beta.N")
    if tag != f"v{version}":
        raise ManifestError(f"tag {tag!r} does not match version {version!r}")
    for name, value in (("--repo", repo), ("--legacy-repo", legacy_repo)):
        if not REPO.fullmatch(value or ""):
            raise ManifestError(f"{name} must be OWNER/REPO, got {value!r}")
    if repo.lower() == legacy_repo.lower():
        # Then both files would be the same, and one generation of Seam would lose its updates
        # without anything else noticing.
        raise ManifestError("--repo and --legacy-repo are the same repository")

    names = artifact_names(version)
    required = [
        names["windows"],
        names["windows"] + ".sig",
        names["mac_archive"],
        names["mac_archive"] + ".sig",
        names["mac_image"],
    ]
    for name in required:
        if not os.path.isfile(os.path.join(dist, name)):
            raise ManifestError(f"missing expected release artifact {os.path.join(dist, name)}")

    windows_signature = read_signature(os.path.join(dist, names["windows"] + ".sig"))
    mac_signature = read_signature(os.path.join(dist, names["mac_archive"] + ".sig"))

    written = {}
    for file_name, target_repo in ((MANIFEST, repo), (LEGACY_MANIFEST, legacy_repo)):
        manifest = build_manifest(
            version, tag, target_repo, notes, pub_date, windows_signature, mac_signature
        )
        check_manifest(manifest, target_repo, tag)
        with open(os.path.join(dist, file_name), "w", encoding="utf-8", newline="\n") as file:
            json.dump(manifest, file, ensure_ascii=False, indent=2)
            file.write("\n")
        written[file_name] = manifest
    return written


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dist", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--legacy-repo", required=True)
    parser.add_argument("--notes-env", default="NOTES")
    parser.add_argument("--pub-date")
    args = parser.parse_args(argv[1:])

    pub_date = args.pub_date or datetime.datetime.now(datetime.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )
    try:
        written = generate(
            args.dist,
            args.version,
            args.tag,
            args.repo,
            args.legacy_repo,
            os.environ.get(args.notes_env, ""),
            pub_date,
        )
    except ManifestError as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    for file_name, manifest in written.items():
        link = manifest["platforms"]["windows-x86_64"]["url"]
        print(f"{file_name}: {manifest['version']} -> {link}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

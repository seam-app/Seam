#!/usr/bin/env python3
"""Writes the update manifests of one Seam release, for the release workflow.

    release-manifests.py --dist DIR --version X.Y.Z --tag vX.Y.Z \\
        --repo OWNER/REPO --legacy-repo OLD_OWNER/REPO [--linux required|auto]
        [--notes-env NOTES] [--pub-date ISO]

Two files are written into DIR. They announce the same version with the same signatures and
differ in where the download links point, and in that only the newer one knows Linux:

    latest-v2.json   read by Seam 0.8.5 and newer. Links are under
                     https://github.com/<repo>/releases/download/<tag>/. Holds Windows, macOS
                     and Linux.
    latest.json      read by Seam 0.8.4 and older. Links are under
                     https://github.com/<legacy-repo>/releases/download/<tag>/, the address the
                     repository had when those versions were built. They accept no other address
                     on github.com, and GitHub redirects it to the repository's current one.
                     Holds Windows and macOS only: there is no Linux build of those versions,
                     so nothing on Linux ever reads this file.

The same two files are copied to beta-v2.json and beta.json of the "update-channel" release.

DIR must already hold the signed artifacts:
    Seam_<version>_x64-setup.exe, .exe.sig, Seam_<version>_universal.app.tar.gz, .tar.gz.sig,
    Seam_<version>_universal.dmg,
    Seam_<version>_amd64.AppImage, Seam_<version>_amd64.deb, Seam_<version>_x86_64.rpm, a
    .sig next to each of the three, and Seam_<version>_linux.sha256 (read by the install
    script, not by the updater)

On Linux the updater asks first for the entry of the way Seam was installed
(linux-x86_64-appimage, -deb or -rpm) and then for plain linux-x86_64, which is the AppImage.

--linux required (the default) refuses to write anything unless all seven Linux files are there.
--linux auto is what the release uses: a release whose Linux build failed is still published for
Windows and macOS. Then latest-v2.json has no Linux entries at all, never a part of them, and
Seam on Linux says that there is no update for this computer.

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
# Updater platform -> which Linux artifact it installs.
PLATFORMS_LINUX = {
    "linux-x86_64": "linux_appimage",
    "linux-x86_64-appimage": "linux_appimage",
    "linux-x86_64-deb": "linux_deb",
    "linux-x86_64-rpm": "linux_rpm",
}
LINUX_ARTIFACTS = ("linux_appimage", "linux_deb", "linux_rpm")


class ManifestError(Exception):
    pass


def artifact_names(version):
    """The file names of one release, as the build jobs produce them."""
    return {
        "windows": f"Seam_{version}_x64-setup.exe",
        "mac_archive": f"Seam_{version}_universal.app.tar.gz",
        "mac_image": f"Seam_{version}_universal.dmg",
        "linux_appimage": f"Seam_{version}_amd64.AppImage",
        "linux_deb": f"Seam_{version}_amd64.deb",
        "linux_rpm": f"Seam_{version}_x86_64.rpm",
        "linux_checksums": f"Seam_{version}_linux.sha256",
    }


def download_prefix(repo, tag):
    return f"https://github.com/{repo}/releases/download/{tag}/"


def build_manifest(
    version, tag, repo, notes, pub_date, windows_signature, mac_signature, linux_signatures=None
):
    """One manifest in the format of the Tauri updater, with links into `repo`.

    `linux_signatures` maps each of LINUX_ARTIFACTS to its signature; without it the manifest
    has no Linux entries.
    """
    names = artifact_names(version)
    prefix = download_prefix(repo, tag)
    windows = {"signature": windows_signature, "url": prefix + names["windows"]}
    mac = {"signature": mac_signature, "url": prefix + names["mac_archive"]}
    platforms = {name: dict(windows) for name in PLATFORMS_WINDOWS}
    platforms.update({name: dict(mac) for name in PLATFORMS_MAC})
    if linux_signatures is not None:
        for name, artifact in PLATFORMS_LINUX.items():
            platforms[name] = {"signature": linux_signatures[artifact], "url": prefix + names[artifact]}
    return {"version": version, "notes": notes, "pub_date": pub_date, "platforms": platforms}


def check_manifest(manifest, repo, tag, linux):
    """Refuses a manifest that an installed Seam would reject or that points anywhere else."""
    prefix = download_prefix(repo, tag)
    if not manifest.get("version"):
        raise ManifestError("manifest has no version")
    expected = PLATFORMS_WINDOWS + PLATFORMS_MAC + (tuple(PLATFORMS_LINUX) if linux else ())
    if sorted(manifest["platforms"]) != sorted(expected):
        raise ManifestError(f"manifest platforms are {sorted(manifest['platforms'])}, expected {sorted(expected)}")
    for name in expected:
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


def linux_files_missing(dist, version):
    """The Linux files of a release that are not in `dist`."""
    names = artifact_names(version)
    wanted = [name for artifact in LINUX_ARTIFACTS for name in (names[artifact], names[artifact] + ".sig")]
    wanted.append(names["linux_checksums"])
    return [name for name in wanted if not os.path.isfile(os.path.join(dist, name))]


def generate(dist, version, tag, repo, legacy_repo, notes, pub_date, linux="required"):
    """Writes both manifests into `dist` and returns {file name: manifest}.

    `linux` is "required" (all Linux files must be there) or "auto" (Linux entries are written
    when all of its files are there and left out otherwise).
    """
    if linux not in ("required", "auto"):
        raise ManifestError(f"--linux must be required or auto, got {linux!r}")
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
    missing_linux = linux_files_missing(dist, version)
    with_linux = not missing_linux
    if missing_linux and linux == "required":
        required += missing_linux
    for name in required:
        if not os.path.isfile(os.path.join(dist, name)):
            raise ManifestError(f"missing expected release artifact {os.path.join(dist, name)}")

    windows_signature = read_signature(os.path.join(dist, names["windows"] + ".sig"))
    mac_signature = read_signature(os.path.join(dist, names["mac_archive"] + ".sig"))
    linux_signatures = None
    if with_linux:
        linux_signatures = {
            artifact: read_signature(os.path.join(dist, names[artifact] + ".sig"))
            for artifact in LINUX_ARTIFACTS
        }

    written = {}
    # Linux goes into the new manifest only: Seam 0.8.4 and older, the readers of the legacy
    # one, were never built for Linux.
    for file_name, target_repo, knows_linux in ((MANIFEST, repo, with_linux), (LEGACY_MANIFEST, legacy_repo, False)):
        manifest = build_manifest(
            version, tag, target_repo, notes, pub_date, windows_signature, mac_signature,
            linux_signatures if knows_linux else None,
        )
        check_manifest(manifest, target_repo, tag, knows_linux)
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
    parser.add_argument("--linux", choices=("required", "auto"), default="required")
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
            args.linux,
        )
    except ManifestError as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    for file_name, manifest in written.items():
        link = manifest["platforms"]["windows-x86_64"]["url"]
        print(f"{file_name}: {manifest['version']} -> {link}")
    if not any(name.startswith("linux-") for name in written[MANIFEST]["platforms"]):
        missing = ", ".join(linux_files_missing(args.dist, args.version))
        print(f"::warning::This release has no Linux entries in {MANIFEST}. Missing: {missing}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

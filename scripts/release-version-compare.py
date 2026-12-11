#!/usr/bin/env python3
"""Compares two Seam versions for the release workflow.

    release-version-compare.py <candidate> <current>

Prints one word: "newer", "same" or "older", which is what <candidate> is next to <current>.
Versions are X.Y.Z or X.Y.Z-beta.N, with an optional leading "v". A release is newer than
all of its betas (0.8.4-beta.2 < 0.8.4), and beta numbers compare as numbers
(beta.9 < beta.10), which is the SemVer order the app itself uses.

A <current> that cannot be read counts as older than anything, so a damaged manifest gets
replaced. A <candidate> that cannot be read is an error (exit status 2).
"""
import re
import sys

PATTERN = re.compile(r"v?(\d+)\.(\d+)\.(\d+)(?:-beta\.(\d+))?")


def key(version):
    match = PATTERN.fullmatch(version.strip())
    if not match:
        return None
    major, minor, patch, beta = match.groups()
    return (int(major), int(minor), int(patch), 1 if beta is None else 0, int(beta or 0))


def main(argv):
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    candidate, current = key(argv[1]), key(argv[2])
    if candidate is None:
        print(f"not a Seam version: {argv[1]!r}", file=sys.stderr)
        return 2
    if current is None or candidate > current:
        print("newer")
    elif candidate == current:
        print("same")
    else:
        print("older")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Resolve a verified Studio executable. Only its path goes to stdout."""
import argparse
import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
CACHE = HERE.parent / "out/studio"
ARCH = platform.machine()
NAME = "taichu-studio-linux-" + ARCH
REPO = "simonFelix-Ai/taichu-vmm"
API = f"https://api.github.com/repos/{REPO}/releases"
DOWNLOAD = f"https://github.com/{REPO}/releases/download"
TAG = re.compile(r"studio-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
ERRORS = (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError)


def version(tag):
    match = TAG.fullmatch(tag)
    if not match:
        raise ValueError("Invalid Studio release tag")
    return tuple(map(int, match.groups()))


def fetch(url, target, timeout):
    if shutil.which("curl"):
        cmd = ["curl", "-q", "--proto", "=https", "--proto-redir", "=https",
               "-fsSL", "--connect-timeout", "10", "-o", target, url]
    elif shutil.which("wget"):
        cmd = ["wget", "--https-only", "--tries=1", "-q", "-O", target, url]
    else:
        raise OSError("Install curl or wget to download Studio")
    subprocess.run(cmd, timeout=timeout, check=True, stdout=subprocess.DEVNULL)


def latest(work, timeout):
    # VMM and Studio share a repository. GitHub's /latest can refer to a VMM release.
    tags = []
    page = 1
    deadline = time.monotonic() + timeout
    while True:
        path = work / "releases"
        fetch(f"{API}?per_page=100&page={page}", path, max(0.1, deadline - time.monotonic()))
        releases = json.loads(path.read_bytes())
        if not isinstance(releases, list):
            raise ValueError("Invalid GitHub releases response")
        for release in releases:
            tag = release["tag_name"]
            if not release["draft"] and not release["prerelease"] and TAG.fullmatch(tag):
                tags.append(tag)
        if len(releases) < 100:
            return max(tags, key=version)
        if time.monotonic() >= deadline:
            raise ValueError("Studio version check timed out")
        page += 1


def digest(manifest, tag, work):
    version(tag)
    envelope = json.loads(manifest.read_bytes())
    payload = envelope["payload"]
    if not isinstance(payload, str):
        raise ValueError("Invalid Studio update payload")
    signature = work / "signature"
    signature.write_bytes(base64.b64decode(envelope["signature"], validate=True))
    result = subprocess.run(["openssl", "dgst", "-sha256", "-verify", HERE / "studio-public.pem",
                             "-signature", signature], input=payload.encode(), capture_output=True)
    if result.returncode:
        raise ValueError("Studio signature rejected")
    data = json.loads(payload)
    expected = data["sha256"][ARCH]
    if data["tag"] != tag or not re.fullmatch("[0-9a-f]{64}", expected):
        raise ValueError("Studio signature does not cover this version and architecture")
    return expected


BOOTSTRAP = HERE / "studio-bootstrap.json"
BASE = json.loads(json.loads(BOOTSTRAP.read_bytes())["payload"])["tag"]


def verify(path, expected):
    if hashlib.sha256(path.read_bytes()).hexdigest() != expected:
        raise ValueError("Studio SHA-256 mismatch")


def cached(tag, work):
    if not tag:
        return None
    try:
        version(tag)
        folder = CACHE / tag
        binary = folder / NAME
        if not binary.is_file() or not os.access(binary, os.X_OK):
            return None
        manifest = BOOTSTRAP if tag == BASE else folder / "studio-update.json"
        verify(binary, digest(manifest, tag, work))
        return binary
    except ERRORS as error:
        print(f"Invalid Studio cache: {error}", file=sys.stderr)
        return None


def install(tag, work):
    version(tag)
    folder = CACHE / tag
    base = f"{DOWNLOAD}/{tag}"
    manifest = BOOTSTRAP
    if tag != BASE:
        manifest = work / "studio-update.json"
        fetch(base + "/studio-update.json", manifest, 30)
    expected = digest(manifest, tag, work)
    print(f"Downloading {tag} from {base}/{NAME}", file=sys.stderr)
    binary = work / NAME
    fetch(f"{base}/{NAME}", binary, 900)
    verify(binary, expected)
    binary.chmod(0o755)
    folder.mkdir(exist_ok=True)
    if tag != BASE:
        manifest.replace(folder / manifest.name)
    binary.replace(folder / NAME)
    return folder / NAME


def resolve(work, rollback):
    state_file = CACHE / f"{ARCH}.json"
    try:
        state = json.loads(state_file.read_bytes())
        if not isinstance(state, dict) or ("current" in state and not state["current"]):
            raise ValueError("Invalid state")
        for key in ("current", "previous", "blocked"):
            if state.get(key) is not None:
                version(state[key])
        last = int(state.get("checked", 0))
    except ERRORS:
        state, last = {}, 0

    original = state.copy()
    current = state.setdefault("current", BASE)
    previous = state.get("previous")
    binary = cached(current, work)
    if rollback or not binary:
        fallback = cached(previous, work)
        if rollback and not fallback:
            raise ValueError("No verified previous Studio version available")
        if fallback:
            state = dict(current=previous, previous=None, blocked=current, checked=last)
            current, previous, binary = previous, None, fallback
            print(f"Restored {current}. Skipping {state['blocked']}.", file=sys.stderr)

    offline = os.environ.get("TAICHU_OFFLINE") == "1"
    if offline and not binary:
        raise ValueError("No verified Studio cache offline. Set TAICHU_STUDIO_BIN "
                         "or install an executable at out/bin/taichu-studio.")
    now = int(time.time())
    if not offline and not rollback and (not binary or not 0 <= now - last < 86400):
        state["checked"] = now
        try:
            tag = latest(work, 6 if binary else 30)
            floor = max(version(BASE), version(current), version(state.get("blocked") or BASE))
            if version(tag) > floor:
                candidate = install(tag, work)
                state = dict(current=tag, previous=current if binary else None, checked=now)
                binary = candidate
        except ERRORS as error:
            print(f"Studio update unavailable: {error}", file=sys.stderr)
        if not binary:
            # Recover an existing installation, or bootstrap when the API is unavailable.
            binary = install(current, work)
            state["current"] = current

    if not binary:
        raise ValueError("No usable Studio version")
    if state != original:
        pending = work / "state"
        pending.write_text(json.dumps(state) + "\n")
        pending.replace(state_file)
        # Remove only superseded managed binaries, never manual installs or other architectures.
        old = original.get("previous")
        if old and old not in (state.get("current"), state.get("previous")):
            try:
                (CACHE / old / NAME).unlink()
            except OSError:
                pass
    return binary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rollback", action="store_true")
    args = parser.parse_args()
    if platform.system() != "Linux" or ARCH not in ("x86_64", "aarch64"):
        raise ValueError("Set TAICHU_STUDIO_BIN to a compatible Studio executable")
    CACHE.mkdir(parents=True, exist_ok=True)
    with (CACHE / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        with tempfile.TemporaryDirectory(dir=CACHE) as work:
            print(resolve(Path(work), args.rollback))


if __name__ == "__main__":
    try:
        main()
    except ERRORS as exc:
        sys.exit(f"Studio: {exc}")

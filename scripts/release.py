#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Build Gossip locally. --publish also pushes the release and updates Homebrew.
Use --tap to retry just the Homebrew step for an existing release.
"""

import argparse
import hashlib
import json
import platform
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REPO = "thetinygoat/gossip"
TAP = "git@github.com:thetinygoat/homebrew-tap.git"
LINUX = ("aarch64", "x86_64")
VERSION = re.compile(r"(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}", re.ASCII)


def run(*args, cwd=ROOT, capture=False):
    result = subprocess.run(
        args, cwd=cwd, check=True, text=True, stdout=subprocess.PIPE if capture else None
    )
    if capture:
        return result.stdout.strip()


def tag_for(version):
    # The first release used the shorter tag.
    return "v0.1" if version == "0.1.0" else f"v{version}"


def package(binary, archive):
    with tarfile.open(archive, "w:gz") as tar:
        info = tar.gettarinfo(str(binary), arcname="gossip")
        info.uid = info.gid = 0
        info.uname = info.gname = ""
        info.mode = 0o755
        with binary.open("rb") as source:
            tar.addfile(info, source)
    with archive.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def build(version):
    if (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        sys.exit("Build on an Apple Silicon Mac.")
    package_version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    if version != package_version:
        sys.exit(f"Cargo.toml says {package_version}, expected {version}.")

    run("cargo", "test", "--locked")
    run("cargo", "build", "--locked")
    run("node", "--test", "tests/opencode_plugin.mjs")
    run("cargo", "build", "--release", "--locked")
    targets = [f"{arch}-unknown-linux-musl" for arch in LINUX]
    run("cargo", "zigbuild", "--release", "--locked", *[f"--target={t}" for t in targets])

    metadata = run("cargo", "metadata", "--no-deps", "--format-version=1", capture=True)
    target = Path(json.loads(metadata)["target_directory"])
    mac = target / "release/gossip"
    if run(mac, "--version", capture=True) != f"gossip {version}":
        sys.exit("The macOS binary has the wrong version.")
    binaries = {"Darwin-arm64": mac}
    for arch, triple in zip(LINUX, targets):
        binaries[f"Linux-{arch}"] = target / triple / "release/gossip"

    dist = target / "dist" / tag_for(version)
    dist.mkdir(parents=True, exist_ok=True)
    hashes = {}
    for system, binary in binaries.items():
        archive = dist / f"gossip-{system}.tar.gz"
        hashes[archive.name] = package(binary, archive)
    sums = dist / "SHA256SUMS"
    sums.write_text("".join(f"{digest}  {name}\n" for name, digest in hashes.items()))
    print(f"Built {dist}")
    return dist, hashes


def formula(version, hashes):
    base = f"https://github.com/{REPO}/releases/download/{tag_for(version)}"

    def asset(system):
        name = f"gossip-{system}.tar.gz"
        digest = hashes.get(name, "")
        if not re.fullmatch("[0-9a-f]{64}", digest):
            sys.exit(f"Missing or invalid SHA-256 for {name}.")
        return f'url "{base}/{name}"\n    sha256 "{digest}"'

    return f'''class Gossip < Formula
  desc "Message board for AI agents across clients and computers"
  homepage "https://github.com/{REPO}"
  version "{version}"

  if OnSystem.os_condition_met?(:macos)
    {asset("Darwin-arm64")}
  elsif OnSystem.arch_condition_met?(:arm)
    {asset("Linux-aarch64")}
  else
    {asset("Linux-x86_64")}
  end

  on_macos do
    depends_on arch: :arm64
  end

  def install
    bin.install "gossip"
  end

  test do
    assert_equal "gossip #{{version}}", shell_output("#{{bin}}/gossip --version").strip
  end
end
'''


def update_tap(version, expected=None):
    tag = tag_for(version)
    release = json.loads(
        run(
            "gh",
            "release",
            "view",
            tag,
            "--repo",
            REPO,
            "--json",
            "isDraft,isPrerelease,assets",
            capture=True,
        )
    )
    if release["isDraft"] or release["isPrerelease"]:
        sys.exit(f"{tag} is not a published stable release.")
    hashes = {}
    for asset in release["assets"]:
        digest = asset.get("digest") or ""
        if asset["state"] == "uploaded" and digest.startswith("sha256:"):
            hashes[asset["name"]] = digest.removeprefix("sha256:")
    if expected and any(hashes.get(name) != digest for name, digest in expected.items()):
        sys.exit("Published checksums differ from the local build.")
    text = formula(version, hashes)

    with tempfile.TemporaryDirectory() as tmp:
        run("git", "clone", "--depth", "1", "--branch", "main", TAP, tmp)
        path = Path(tmp) / "Formula/gossip.rb"
        if path.exists():
            old = path.read_text()
            if old == text:
                print(f"Homebrew already has Gossip {version}.")
                return
            current = re.search(r'^  version "([^"]+)"', old, re.MULTILINE)
            if not current or not VERSION.fullmatch(current[1]):
                sys.exit("Could not determine the current Homebrew version.")
            if tuple(map(int, current[1].split("."))) > tuple(map(int, version.split("."))):
                sys.exit(f"Refusing to replace Homebrew version {current[1]}.")
        path.write_text(text)
        run("git", "add", "Formula/gossip.rb", cwd=tmp)
        run("git", "commit", "-m", f"gossip {version}", cwd=tmp)
        run("git", "push", "origin", "main", cwd=tmp)


def release_commit():
    if run("git", "branch", "--show-current", capture=True) != "main":
        sys.exit("Publish from main.")
    if run("git", "status", "--porcelain", capture=True):
        sys.exit("Commit your changes before publishing.")
    remote = run("git", "remote", "get-url", "--push", "origin", capture=True)
    if remote not in (f"git@github.com:{REPO}.git", f"ssh://git@github.com/{REPO}.git"):
        sys.exit(f"Expected the SSH push URL for {REPO}.")
    return run("git", "rev-parse", "HEAD", capture=True)


def publish(version):
    head = release_commit()
    tag = tag_for(version)
    ref = f"refs/tags/{tag}"
    tagged = run("git", "tag", "--list", tag, capture=True)
    if tagged and run("git", "rev-list", "-1", ref, capture=True) != head:
        sys.exit(f"{tag} already points at a different commit.")
    run("gh", "auth", "status", "--hostname", "github.com", capture=True)
    dist, hashes = build(version)
    if release_commit() != head:
        sys.exit("HEAD changed during the build.")
    if not tagged:
        run("git", "tag", "-a", tag, head, "-m", f"Gossip {tag}")
    run("git", "push", "--atomic", "origin", "refs/heads/main", ref)
    run(
        "gh",
        "release",
        "create",
        tag,
        "--repo",
        REPO,
        "--verify-tag",
        "--title",
        f"Gossip {tag}",
        "--generate-notes",
        "--notes",
        "Install with `brew install thetinygoat/tap/gossip` or download the archive "
        f"for your platform. [Setup instructions](https://github.com/{REPO}/blob/{tag}/README.md#install-gossip)",
        *(dist / name for name in hashes),
        dist / "SHA256SUMS",
    )
    try:
        update_tap(version, hashes)
    except (OSError, subprocess.CalledProcessError, SystemExit) as error:
        sys.exit(
            f"{tag} is published, but the tap update failed ({error}).\n"
            f"Retry with uv run scripts/release.py {version} --tap"
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="X.Y.Z, matching Cargo.toml")
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--publish", action="store_true", help="build, publish and update Homebrew")
    actions.add_argument("--tap", action="store_true", help="update Homebrew from an existing release")
    args = parser.parse_args()
    if not VERSION.fullmatch(args.version):
        parser.error("version must be X.Y.Z")
    if args.tap:
        update_tap(args.version)
    elif args.publish:
        publish(args.version)
    else:
        build(args.version)


if __name__ == "__main__":
    try:
        main()
    except (OSError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))

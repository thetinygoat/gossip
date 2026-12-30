# Releases

These steps are for maintainers.

Build all three archives locally on an Apple Silicon Mac. You'll need
[uv](https://docs.astral.sh/uv/), Rust, Node.js, Zig and `cargo-zigbuild`.
`rust-toolchain.toml` sets the Rust version, and rustup installs it with the Linux
targets when you first run `cargo`.

Set the new version in `Cargo.toml`, run `cargo check` to update `Cargo.lock` and
commit both files on `main`. For example, to test and build 0.1.1 locally, run

```sh
uv run scripts/release.py 0.1.1
```

The archives and `SHA256SUMS` are in `target/dist/v0.1.1/`. To build and publish
in one go, use `--publish`. You'll need an authenticated GitHub CLI and SSH push
access to Gossip and the Homebrew tap.

```sh
uv run scripts/release.py 0.1.1 --publish
```

This pushes `main` and the version tag, creates a GitHub release and updates the tap
with GitHub's checksums. If only the tap update failed, retry it with
`uv run scripts/release.py 0.1.1 --tap`.

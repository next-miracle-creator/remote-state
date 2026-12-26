# Releasing and publishing

The repository is prepared for a public GitHub release. Nothing is pushed by
the tooling; these are the manual steps.

## One-time repository setup

1. Create the GitHub repository and push `main`.
2. Keep `repository = "https://github.com/next-miracle-creator/remote-state"` in `Cargo.toml`.
3. Optionally add CI/release badges to `README.md` (the workflow names are
   `CI` and `Release`).
4. Enable **Private vulnerability reporting** under Settings → Code security.
5. Optionally protect `main` and require the `CI` workflow.

## Privacy audit before the first public push

Run these checks from a clean checkout. They are intentionally generic; add
site-specific patterns locally, never to the repository.

```sh
git ls-files | xargs grep -nE '([0-9]{1,3}\.){3}[0-9]{1,3}'      # IPs
git ls-files | xargs grep -nE '/home/[A-Za-z0-9._-]+'           # user homes
git ls-files | xargs grep -nE '@[A-Za-z0-9.-]+\.[A-Za-z]{2,}'   # emails
git ls-files | xargs grep -nEi 'password|token|secret|api[_-]?key|BEGIN [A-Z ]*PRIVATE KEY'
```

Confirm that:

- examples use placeholder aliases and RFC 5737 IPs;
- no `ssh_config` excerpt, real `HostName`, username, or internal path remains;
- `--pin`/`REMOTE_STATE_PIN` carries any site-specific ordering, not a source
  constant;
- screenshots and demo output use generic hosts.

Also scan the Git history, not just the working tree, if the repository has
ever contained private data. Rotate anything that was exposed.

## Version and release

1. Update `version` in `Cargo.toml` (SemVer), run `cargo check` so
   `Cargo.lock` follows, and move `CHANGELOG.md` entries from `Unreleased` into
   the new version with the date.
2. `make check` must pass.
3. Commit, tag `vX.Y.Z`, and push the tag. The `Release` workflow builds:

   - `x86_64-unknown-linux-musl` (static Linux)
   - `aarch64-unknown-linux-gnu` (ARM Linux)
   - `x86_64-apple-darwin` and `aarch64-apple-darwin` (macOS)

   It uploads `.tar.gz` archives and SHA-256 files, and creates the GitHub
   release from `CHANGELOG.md`.
4. Verify the release assets by downloading one archive on each platform and
   running `remote-state --version`.

## Install channels

- Source: `cargo install --path .` or `cargo install --git <url>`.
- Release archive: unpack and copy the binary to `~/.local/bin`; create the
  `gpu-state`, `data-state`, `free-state`, `net-state` and `agent-state`
  symlinks if wanted.
- Homebrew/cargo-binstall can be added later once the repository URL and asset
  naming are stable.

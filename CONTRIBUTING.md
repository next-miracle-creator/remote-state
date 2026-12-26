# Contributing

Thanks for improving `remote-state`. The tool is intentionally small: a
single binary, no remote agent, no private host list, read-only by default and
guarded writes only through explicit interactive confirmation or the explicit
`reconcile` command / opt-in Mac LaunchAgent. Changes that keep that shape are
easiest to accept.

## Development

Requirements: Rust 1.88 or newer, `ssh` in `PATH`, and a terminal for manual
TUI checks. Remote hosts are optional; the CLI test suite uses a fake `ssh`.

```sh
make check     # fmt --check, tests (unit + CLI), clippy -D warnings
make build
make install   # ~/.local/bin plus gpu-state/data-state/free-state/net-state/agent-state symlinks
```

Run `cargo fmt` before sending a patch. CI runs the same commands on Linux and
macOS, plus a `cargo check` with the declared MSRV.

## What to send

- Bug reports: a minimal invocation, client OS, version, and the relevant
  output. Use `--debug` for SSH diagnostics.
- Feature requests: describe the decision the feature helps you make. The
  project favours "which resource can take work now?" over historical
  dashboards or process management.
- Code: one logical change per pull request. Add a unit test for parsing or
  layout logic, and a CLI test in `tests/cli.rs` for a new flag or exit code.

## Privacy: no site-specific data

The repository is public and must not contain real infrastructure details.
Before committing, remove:

- host aliases, `HostName` values and SSH config excerpts;
- usernames, home directories, email addresses and IP addresses;
- internal mount paths or dataset names that identify an organisation;
- screenshots with a real prompt, hostname, or process command line.

Use `alpha`, `gpu-a`, `node-1`, `/data`, `/home/user`, `192.0.2.10`
(RFC 5737 TEST-NET-1) and similar placeholders. The fake SSH fixture in
`tests/cli.rs` is the model to follow. This applies to issues and pull
requests as well as code.

## Scope

In scope: new read-only facts the probe can collect in one round trip, better
availability ranking, layout/width handling, machine-readable output,
portability of the local binary, and guarded interactive actions that require
explicit confirmation and never use `sudo`, plus the explicit `reconcile`
convergence pass and its opt-in local Mac LaunchAgent.

Out of scope: agents or daemons installed on remote hosts, a bespoke config
file for host membership, unconfirmed or automatic remote writes, job
submission or scheduling, quota enforcement, `du` scans, and long-term metric
storage.

## Security

Please do not open a public issue for a vulnerability. See
[SECURITY.md](SECURITY.md).

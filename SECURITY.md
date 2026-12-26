# Security policy

## Supported versions

Security fixes land on the latest release. There are no maintained older
branches.

## Reporting a vulnerability

Use the repository's **Security** tab and choose **Report a vulnerability**
(GitHub Security Advisories). Do not open a public issue.

Please include the version, the affected code path, and a minimal reproducer
with all hostnames, usernames, IPs and credentials replaced by placeholders.
You can expect an acknowledgement within a few days.

## Security model

- `remote-state` is read-only by default. One-shot modes (`--once`, `--json`,
  `--check`) and every probe run only read-only commands over SSH and never
  write to a remote host.
- Writes happen only through explicit interactive actions in the TUI, each
  behind a confirmation dialog that names the host, files and steps
  (`Enter` confirms, `Esc` cancels): forwarding service ensure/stop/uninstall
  and managed proxy env/`.bashrc` blocks in the `net` view; agent install,
  Magpie update, provider/key changes and the harness proxy panel in the
  `agent` workspace. Every modified file is backed up first, and no action
  uses `sudo`. Proxy/Magpie stop, uninstall and repair clean up only a
  recorded K1 tunnel owner after re-verifying boot id, PID start time, UID and
  `sshd` command; stale records are removed without signalling, and unknown
  remote listeners are never killed.
- `reconcile` is an explicit command-line convergence pass over already
  installed services, with an opt-in local Mac LaunchAgent
  (`--install-agent`, default interval 60s, minimum 10s). It respects
  `launchctl disable`, backs off failed hosts in
  `~/.local/state/remote-state/reconcile-state.json`, and never installs a
  first remote service or acts when SSH fails.
- Every non-interactive SSH call sets `BatchMode=yes`, `ClearAllForwardings=yes`,
  `ForwardAgent=no`, `ForwardX11=no`, `RequestTTY=no` and
  `KbdInteractiveAuthentication=no`. Port-forwarding rules in the user's
  `ssh_config` are not activated. The explicit `magpie tui` and interactive
  installer handoffs are the only exceptions: they request a remote TTY for
  the interactive program inside a local pseudo-terminal modal while keeping
  forwarding isolation and passing no secrets.
- Gateway key secrets stay in memory/worker only, are masked on screen, sent
  to the remote over SSH stdin only, and are redacted from failures, reports
  and logs; remote-state never reads Magpie's internal secret files.
- LaunchAgent logs live in a private 0700 directory with 0600 files.
  Downloaded installer scripts are fetched over HTTPS with TLS 1.2+ into
  private temporary files, but vendor installers are executed as published
  (not reviewed or pinned by remote-state).
- One-shot probes set `ControlMaster=no` and `ControlPath=none`, so they never
  join a multiplexed session that may be carrying tunnels. Watch mode uses a
  private, mode-0700 socket directory under `/tmp/rs-<pid>-*` and closes its
  masters on exit.
- Host aliases that start with `-` are ignored, so a malicious `Host` line
  cannot inject an SSH option.
- Text received from a host is stripped of control characters before it reaches
  the terminal, clipboard or JSON, preventing escape-sequence injection. The
  framed remote terminal renders remote output through a VT100 parser into
  our own screen rather than writing remote bytes directly to the terminal.
- No telemetry or external network access exists beyond the `ssh` commands the
  user asked for and loopback checks of the configured local proxy and Magpie
  endpoints (with `--noproxy '*'`).

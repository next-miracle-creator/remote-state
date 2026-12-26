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
  uses `sudo`.
- Every SSH call sets `BatchMode=yes`, `ClearAllForwardings=yes`,
  `ForwardAgent=no`, `ForwardX11=no`, `RequestTTY=no` and
  `KbdInteractiveAuthentication=no`. Port-forwarding rules in the user's
  `ssh_config` are not activated.
- One-shot probes set `ControlMaster=no` and `ControlPath=none`, so they never
  join a multiplexed session that may be carrying tunnels. Watch mode uses a
  private, mode-0700 socket directory under `/tmp/rs-<pid>-*` and closes its
  masters on exit.
- Host aliases that start with `-` are ignored, so a malicious `Host` line
  cannot inject an SSH option.
- Text received from a host is stripped of control characters before it reaches
  the terminal, clipboard or JSON, preventing escape-sequence injection.
- No telemetry or external network access exists beyond the `ssh` commands the
  user asked for and loopback checks of the configured local proxy and Magpie
  endpoints (with `--noproxy '*'`).

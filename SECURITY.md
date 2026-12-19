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

- `remote-state` is read-only. It runs a self-contained POSIX `sh` probe over
  SSH and never writes to a remote host.
- Every SSH call sets `BatchMode=yes`, `ClearAllForwardings=yes`,
  `ForwardAgent=no`, `ForwardX11=no`, `RequestTTY=no` and
  `KbdInteractiveAuthentication=no`. Port-forwarding rules in the user's
  `ssh_config` are not activated.
- One-shot probes set `ControlMaster=no` and `ControlPath=none`, so they never
  join a multiplexed session that may be carrying tunnels. Watch mode uses a
  private, mode-0700 socket directory under `/tmp/rs-<pid>` and closes its
  masters on exit.
- Host aliases that start with `-` are ignored, so a malicious `Host` line
  cannot inject an SSH option.
- Text received from a host is stripped of control characters before it reaches
  the terminal, clipboard or JSON, preventing escape-sequence injection.
- No telemetry or network access exists beyond the `ssh` commands the user
  asked for.

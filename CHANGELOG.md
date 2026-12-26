# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Reusable library + extension interface: `src/lib.rs` exports the crate and
  `main(extension)`; `src/ext.rs` defines `Extension`, typed `ExtData`
  payloads, `ExtTuiRequest` and a process-wide registry covering probe
  records, CLI/local config, JSON fields, custom views, workspace sections
  and interactive modals. The public binary uses the no-op
  `DefaultExtension`; downstream crates can depend on the library and install
  their own extension without forking the core. See `docs/EXTENSIONS.md`.
- K1 tunnel ownership and opt-in Mac reconciler:
  - Proxy and Magpie LaunchAgents now run per-channel wrappers
    `ssh-proxy-<alias>` / `ssh-magpie-<alias>` (process name visible via
    `exec -a`), forwarding with `-T` instead of `-NT`, and append a remote K1
    owner helper that records the owning `sshd` PID, start time, boot id, UID,
    channel, alias and port under
    `~/.local/state/remote-state/tunnels/<channel>-<alias>.owner` (0700/0600).
    Legacy `ssh-<alias>` and direct-`ssh` services are upgraded.
  - Stop, uninstall and repair clean up only a re-verified recorded owner
    (boot id, start time, UID, `sshd` command) before choosing a port; stale
    records are removed without signalling, and unknown listeners are never
    killed. Proxy port selection rescans after release and reuses the old
    port when free, otherwise chooses a fresh one; Magpie keeps its fixed
    port and refuses an unknown holder with manual instructions.
  - `remote-state reconcile [--filter=PAT] [--exclude=PAT]` converges already
    installed services only: local gateway baseline first, one combined SSH
    probe per host, repairs legacy/stopped/broken services, respects explicit
    `launchctl disable` labels, skips SSH errors, backs off failed hosts
    exponentially (30s–300s) in `reconcile-state.json`, and never installs a
    first service. `reconcile --install-agent [--interval=SEC]` manages opt-in
    LaunchAgent `local.remote-state.reconcile` with private logs and persisted
    filter/exclude/config paths; `--uninstall-agent` removes it.
  - Proxy port changes now sync canonical managed harness files (Codex
    `~/.codex/.env`, Claude Code `~/.claude/settings.json`, including Codex
    `app-server` daemon restart when active), audit known config files still
    referencing the old port, and report that running sessions and Orca
    profiles need refresh/reconnect. Custom proxy/NO_PROXY values are left
    untouched; `agy` reads `proxy.env` dynamically.
- Framed embedded remote terminal for `magpie tui` and the official agent
  installers: SSH runs in a local pseudo-terminal with a remote TTY (`-t`)
  inside a bordered modal over remote-state's own screen; output is rendered
  through `vt100`, terminal queries (colour, cursor position, device
  attributes, window size) are answered locally, keys are forwarded, and
  terminal resize updates the PTY and parser. `Ctrl-C` copies the visible
  screen as plain text and `Ctrl-]` closes the modal. A non-zero exit keeps
  the final screen and error status visible until a key is pressed.
- Interactive installer retry: when an Apply step cannot install a CLI
  noninteractively (for example Pi's official installer asking to bootstrap
  Node.js/npm or start Pi), the failure report records the failed installer
  and offers `i` to run the official script in the framed embedded terminal.
  State refreshes on return, the satisfied retry disappears, and the Apply's
  checked agents/model choices are restored for the next `a`. The Agent
  workspace tab also has `i` for the selected core agent's official installer.
- Agent fleet comparison matrix: wide terminals show one aligned row per host
  (`HOST MAGPIE LINK GATEWAY AGENTS WARN CHECKED`) with the selected row
  expanded to full facts; narrow terminals use a compact card per host. The
  agent workspace table has a detected→model gutter, and the local gateway
  baseline appears only when unchecked or unhealthy (always in `net`).
- Host workspace overview is summary-first: a four-card
  `HOST`/`GPU`/`NETWORK`/`AGENT` dashboard, a derived readiness summary
  (`ready`/`degraded`/`checking`/`offline`, idle cards, disk alerts, proxy,
  Magpie, gateway, link, agents, `login ?`, sample age) with `! note`
  warnings, then labelled `STATUS`, `HOST` and `AGENT` sections. Shared keymap
  hints drive both the footer and `?` help.
- `reconcile` and its opt-in LaunchAgent documented in the README; new source
  modules `embedded_tui`, `tunnel_owner`, `reconcile`, `keys` and `status`.

### Changed

- Probe semantics refactor — one fact, one state, one derived judgment:
  - The remote probe now closes each domain explicitly (`S system|gpu|
    processes|storage <state>`) and emits structured warnings. The client stores
    a per-domain `ProbeStatus` instead of a global `probe_complete` flag plus
    string-prefixed warnings, so a storage or Docker failure no longer makes
    GPU completeness unknown, and no logic parses warning text.
  - "No NVIDIA GPU" is only claimed when the GPU domain answered completely
    with an empty list; `unsupported`, `skipped`, `partial` and `unknown` get
    their own wording. Capacity judgments require a known GPU domain.
  - "Idle" is the utilization signal only (util < 10%); a nearly-full card is
    still idle and its free VRAM is shown separately. The `full` card state was
    removed.
  - Offline hosts display no historical values. Missing domains on a partial
    online probe are unknown, never backfilled from the previous sample.
  - Per-card process attribution is rolled up by container, ranked by summed
    VRAM with longer runtime as the equal-memory tie-break, and shows at most
    two groups (`+N more` beyond that). Docker being unreadable only reduces
    detail, never capacity.
  - `--check` requires a single GPU-known host to satisfy every requested
    constraint together (`--need`/`--total`/`--min-free` are a same-host AND),
    excludes unknown-GPU hosts from a positive result, reports `N unknown`, and
    keeps the 0/1/2 exit contract. JSON keeps `schema_version` 1 and the legacy
    `probe_complete`/`probe_warnings` fields (derived) while adding a
    structured `probe` object; summary GPU counts include only known hosts.
- The `free`/`avail` view is merged into the GPU view's rank mode; `free`,
  `avail` and `free-state` remain compatibility aliases.
- Fleet and workspace presentation pass:
  - `all`/`gpu` now use one fleet-wide GPU table header instead of repeating
    the same header above every host.
  - data views list shared network exports once above local host mounts, and
    tables carry a consistent two-column gutter; the net view adds a
    right-aligned per-host proxy/magpie summary.
  - key hints come from the shared footer and contextual help only; the
    duplicate in-body action row is gone. Notices replace the legend line for
    their short lifetime so the body height no longer jumps.
- Harness proxy panel (`p` in the workspace `agent` tab): fresh read-only probe
  on open for Codex, `agy` and Claude Code, with green configured state,
  default set checks for Codex/`agy`, `Space` to set/update, `x` to remove/revert,
  `r` recheck and a confirmation summary showing exact files, old→new values,
  backups, caveats and conditional Codex daemon restart. Writes only managed
  entries in `~/.codex/.env`, the `~/.bashrc` `agy()` wrapper and
  `~/.claude/settings.json` `env`; uses the remote `proxy.env` port or local
  tunnel LaunchAgent fallback without a tunnel health check; never touches
  Magpie/providers/keys/routes and is not available in one-shot/JSON.
- Apply installer handling: official Claude/Codex/Pi install scripts over
  HTTPS only (TLS 1.2+, private 0600 temp files, noninteractive during Apply)
  with Pi's Node/npm bootstrap failure reported accurately and offered for
  interactive retry; Codex uses Homebrew cask on macOS when available with the
  vendor script fallback; interactive install is also available from the
  Agent tab (`i`).
- Apply/Update busy flows show per-step elapsed time, stop the remote script's
  whole process group on `Ctrl-X`, timeout or control-channel loss, and keep
  the failure report's manual guide and retry behavior secret-free.

### Fixed

- Probe judgment and latency:
  - The remote script takes one `nvidia-smi -q -x` snapshot, parsed remotely
    into card and compute-process records, instead of two sequential CSV
    queries; Docker/disk probes overlap with it instead of adding latency.
  - Disk mounts are probed in parallel with a bounded `df` each, and mount
    points are never stat()ed first (`[ -d "$mnt" ]` itself blocks on a hung
    NFS mount). A timed-out mount is omitted with a
    `disk: /mount probe timed out` warning instead of stalling the whole
    sample; the portable no-timeout path uses a `/proc`-polled runner that does
    not wait on an unkillable process.
  - A host that emitted its `H` record stays `online` with partial data when
    the probe times out or the SSH session drops mid-sample. The client resets
    its idle deadline while output is arriving, keeps already-received
    GPU/process/disk rows, marks `probe_complete: false`, and adds a warning;
    an empty GPU list is shown as `GPU probe incomplete` rather than `no NVIDIA
    GPU`. `--json` gains `probe_complete` and `probe_warnings`.
  - Pre-auth `banner exchange` timeouts are classified with `MaxStartups` and
    fast pre-auth disconnects as retryable, with four attempts and jittered
    backoff.
- Fixed installer error reporting: when the proxy download succeeded but the
  installer itself failed, the direct-download fallback no longer masks that
  error as "could not download the installer"; the underlying installer
  output is preserved in the failure detail.
- Tunnel failover ownership and consumer split-brain:
  - Ensure/repair now stops the old managed service and cleans its recorded
    owner before selecting a port, detects legacy/direct/owner-less running
    services as unmanaged rather than "healthy", and requires the managed
    wrapper file to match before treating a plist as current. A working tunnel
    backed by a stopped LaunchAgent is repaired by the reconciler.
  - Proxy port changes rewrite only canonical managed Codex/Claude proxy
    values tied to the old port and always report remaining stale references
    and running-session/Orca refresh needs instead of leaving consumers on a
    dead port silently.
  - Magpie repairs clean the alias's old owner record before reusing the
    fixed port and fail explicitly on an unknown holder instead of changing
    the port silently.
- Audit pass over modal, workspace and agent flows:
  - Live footer notices render on their own line above the key hints instead
    of being appended after long workspace hints and clipped out of view; long
    notices clip at the configured width.
  - Workspace screens consume unhandled keys instead of letting them fall
    through to root selection, target, sort, filter or action shortcuts; the
    active tab still scrolls with ↑/↓, `j`/`k`, PgUp/PgDn, Space, Home/End and
    `g`/`G`, and the net tab clamps its channel selection to the channel list.
  - The mouse wheel scrolls the topmost modal or help overlay (clamped to its
    measured maximum) instead of moving the hidden page behind it; root
    scrolling resumes when no modal is open.
  - Apply, TUI and Update actions explain when no agent probe has returned yet,
    when the probe failed with an SSH error, or when Magpie is not installed,
    instead of opening a dialog or silently doing nothing; net actions with
    no visible hosts explain the filter instead of ignoring the key.
  - Closing an embedded `magpie tui` or installer terminal re-arms the
    workspace probe/agent refresh for the inspected host.
- Long unbroken SSH errors, URLs and paths wrap inside notes instead of running
  past the panel; embedded newlines/tabs in backend messages are normalized to
  one terminal row. Below 70 columns the data view drops secondary TYPE/SIZE/
  USED columns to keep HOST/ROLE/MOUNT/FREE/USE readable, GPU process paths and
  multi-letter net health labels no longer overrun their row, root/net/agent
  titles use width-aware compact forms, and agent fleet warnings wrap instead
  of clipping.

## [2.9.0] - 2026-12-26

### Added

- Quiet footer background: the bottom hint/legend band now carries a subtle
  background derived from the terminal foreground/background (the same
  luminance ramp as row selection, at a quieter 1.16:1 step instead of 1.5:1),
  covering both footer rows so persistent chrome stays distinct from host
  content. Falls back to the plain terminal background when the palette query
  is unavailable.
- Host workspace is now reachable from the host-resource lists too: in `all`
  and `gpu`, ↑/↓ selects any visible host (including offline hosts, whose
  workspace shows the probe error) and `Enter` opens the same five-tab
  workspace (`overview`, `gpu`, `data`, `net`, `agent`) as the `agent` board.
  Outside the `agent` board the workspace runs a full single-host probe on
  demand, ignores partial collector results for the focused host, and fetches
  agent facts on demand so every tab works from every host-list view.

### Changed

- Harness proxy panel (`p` in the workspace `agent` tab, `agent`/`agent-state`
  only): fresh read-only probe on open for Codex, `agy` and Claude Code, with
  green configured state, default set checks for Codex/`agy`, `Space` to
  set/update, `x` to remove/revert, `r` recheck and a confirmation summary
  showing exact files, old→new values, backups, caveats and conditional Codex
  daemon restart. Writes only managed entries in `~/.codex/.env`, the
  `~/.bashrc` `agy()` wrapper and `~/.claude/settings.json` `env`; uses the
  remote `proxy.env` port or local tunnel LaunchAgent fallback without a
  tunnel health check; never touches Magpie/providers/keys/routes and is not
  available in one-shot/JSON. Apply's confirmation also asks (`p` toggle,
  default on) to configure the harness proxy for newly installed Codex/Claude
  agents and runs it after a successful verified install.
- `agent` view (aliases `agents`, binary name `agent-state`): read-only board
  with one host heading and three status lines per host — Magpie CLI/daemon
  (version, role, systemd user unit state, PATH, linger), tunnel/link
  (`/api/hello`, provider `mac` pointing at the tunnel, model count, gateway
  key set) and the four core agents (Claude Code, Pi, Codex, `agy`; current model
  read-only, detected / CLI missing / not installed) followed by any extra
  detected `magpie ls` harnesses (for example OpenCode), plus warnings and an
  optional one-shot/JSON form. Never runs the GPU/disk probe and never writes
  in `--once`/`--json`.
- Per-host `agent` workspace as a full host hub with `overview`, `gpu`,
  `data`, `net` and `agent` sections (`Tab`/arrows cycle, `1`-`5` jump,
  `Esc` back). `Enter` on a host (in `all`, `gpu` or the board) opens
  `overview` (system/load/RAM, GPU
  availability, storage paths, net channels and agent facts), while `a` and
  `n` jump to the agent and net sections; on `overview`, `g`/`d`/`n`/`a` jump
  to the matching section. Opening a workspace runs a single-host on-demand
  resource probe (GPU/memory/processes/disk), refreshed on `r` and while a
  resource section is open; the agent board itself still does not poll
  GPU/disk state. `gpu` shows the card table and top processes (`s` sort,
  `+`/`-` need, `[`/`]` total); `data` shows the mount table and layout
  labels; `net` reuses that host's channel cards and confirmed actions;
  `agent` provides transient unchecked checkboxes (`Space`), model picker
  (`m`: default first `mac/auto/...`, or any `mac/...` model), gateway key
  menu (`k`), Apply (`a`/`Enter`), Magpie TUI handoff (`t`), and Magpie
  update (`u`).
- Board title counts `provider ready` hosts. The `agy` display name is used
  consistently. Fact lines and warnings no longer duplicate the same state
  (`linger off` is a neutral fact); the agent section omits the board's
  duplicate `agents` summary while the overview keeps the compact one. The board and workspace show the local gateway
  baseline line. Long lines wrap and clip to the terminal width, and the
  legend adapts below 120 columns. A failed, cancelled or updated
  Apply/update report includes error detail, version comparison (before →
  after, unchanged, not-running, daemon drift notes) and a secret-free manual
  continuation guide; `Ctrl-C` in the report leaves the TUI. Working
  Apply/Update overlays accept `Ctrl-C` to cancel: the current SSH child is
  killed, later scripts are skipped, and the report explains where it
  stopped.
- Idempotent confirmed Apply through Magpie: installs terminal Magpie if
  absent, refreshes the daemon unit only when missing/inactive/PATH/proxy env
  differs (rebuilt via `env -i` with deliberate PATH and proxy vars only when
  a proxy is confirmed), adds/updates provider `mac` and refreshes models,
  then installs (official installers / package managers, no `sudo`; `agy`
  manual) and wires only checked agents with `magpie <agent> <model>`.
- Gateway key menu: create a key named after the SSH alias on this Mac
  (default; blocked with an explanation if that local key already exists),
  create a key with a custom name, or choose an existing local key
  and paste its secret (Magpie CLI cannot reveal existing secrets; internal
  secret files are never read). Secrets stay in memory/worker only, are
  masked on screen, sent to the remote over SSH stdin only, and are redacted
  from failures/reports/logs.
- Proxy-first network policy for all agent operations: uses the `net` view's
  confirmed remote proxy port (or a fresh read-only probe when unknown), tries
  the proxy first and falls back to direct with inherited proxy variables
  unset; when no proxy is usable everything runs direct with a clean env.
  Provider add is never blindly retried to avoid duplicate ids (`mac-2`);
  if `provider add` reports an error but a fresh probe shows the provider now
  exists, Apply recovers without re-adding and completes a missing key or
  refresh. Remote scripts and the daemon unit include common user
  package-manager dirs in `PATH` (bun, volta, pnpm, npm-global, nvm, fnm,
  asdf, mise, cargo).
- Magpie update confirmation (`magpie update [--proxy URL]`, proxy-first with
  direct retry, up to 10 minutes) and `magpie tui` interactive handoff that
  restores the terminal and re-probes on return (confirmation when the daemon
  is not active because the TUI may install/start it on exit).
- JSON `agent` object per host in the `agent` view (read-only state, daemon,
  tunnel, provider, warnings, four agent rows; no secrets) and
  `REMOTE_STATE_MAGPIE` to select the local Magpie CLI for key operations.
- `net` view (aliases `network`, `proxy`, binary name `net-state`): detailed
  reverse-SSH proxy table with local LaunchAgent service state, tunnel
  forward, remote proxy env, listening address, end-to-end HTTPS result
  through the declared proxy (`generate_204`, expecting 204) and check time,
  plus yellow configuration warnings and SSH-error notes (missing env, port
  mismatch, exposed listener, unexpected upstream/plist issue). State is read
  once at startup and reread/rechecked only on `r`; there is no periodic local
  or network polling, so transient launchd retry PIDs no longer make rows
  flap. Status is based on whether `proxy_on` actually works: installed
  services — including stopped ones — are probed, and a working end-to-end
  check with a usable remote env is `ok` even when the local LaunchAgent is
  stopped and an older tunnel is still serving. When the path is unusable,
  service state explains the cause: running service with a failed check or
  warning, stopped service with no working tunnel, or no service. Stopped
  services show the last meaningful LaunchAgent stderr line (e.g. a remote
  port-forwarding bind failure), also exposed as `service.last_error`. The
  title counts `ok`, `warn`, `fail` and any `unchecked`, `stopped`, `none`;
  the legend says `✓ usable` for the `ok` state.
- Interactive `net` actions, only in the watch TUI: select a host with
  `↑/↓` or `j/k` (highlighted row and notes with the theme-aware fill and `▸`
  marker), then `i`/`Enter` to install/repair (ensure `proxy_on` works), `s`
  to stop, or `u` to uninstall. Every action opens a confirmation dialog with
  current state, chosen port, exact steps and warnings (`Enter` confirm, `Esc`
  cancel). One operation runs at a time with a spinner overlay; keys,
  including quit and `r`, are locked until it finishes, and stale proxy
  results from before the action are ignored by sequence number.
- Install/repair is idempotent and verified by the real end-to-end probe:
  an already-usable host is only rechecked and left untouched (including a
  stopped LaunchAgent backed by a working older tunnel); otherwise it reuses
  a valid free port or assigns a fresh free port avoiding local LaunchAgents
  and remote listeners instead of killing remote sessions. Installed services
  use a per-host `~/.local/bin/ssh-<alias>` wrapper (`exec -a ssh-<alias>`) as
  the LaunchAgent program, matching existing forwarding-service naming; a
  running direct-`ssh` LaunchAgent is upgraded, and an unmanaged file at the
  wrapper path is never overwritten. It writes the LaunchAgent plist
  atomically (absolute `ssh_config`, isolated SSH options, keepalives, logs
  under `~/.local/state/remote-state/logs` with a 0700 directory and 0600
  files), drives
  `launchctl enable`/`bootout`/`bootstrap` (with `kickstart` fallback), and
  writes/updates managed marked blocks in the remote proxy env file and
  `.bashrc` (`proxy_on`, `proxy_off`, `proxy_status`; legacy proxy-helper
  markers are upgraded, unrelated lines and app configs are preserved, and
  nothing is auto-sourced).
- Stop disables and boots out the local LaunchAgent while keeping the plist
  and remote config for resume, then reports whether `proxy_on` still works.
  Uninstall stops the service, cleans the managed remote env/helper blocks
  first (keeping the plist for retry if SSH fails), removes the local plist
  and managed wrapper, and leaves unrelated content untouched. A passing check
  with an exposed non-loopback listener remains a warning, but its wording now
  says `proxy_on still works` and points at `sshd GatewayPorts`; install
  outcomes with warnings likewise say `proxy_on usable on :PORT with
  warning: ...`. One-shot and JSON views never run actions.
- Multi-channel `net` view: independent `proxy` and `magpie` channels, shown
  as two selectable cards under one host heading (proxy then magpie; the host
  name is not repeated, `proxy`/`magpie` are bold card titles with their
  status glyph, and hosts without a service still show a `none` card). A local gateway baseline line checks the proxy
  upstream TCP endpoint and Magpie `/api/hello` (identity + version) once per
  baseline. One combined read-only SSH probe per host covers both channels
  with `--noproxy '*'`; the title counts each channel separately. Magpie
  health combines the local LaunchAgent, tunnel end-to-end `/api/hello`
  (HTTP 200 with magpie identity), remote Magpie installed/running/version
  and whether the remote `mac` provider points at the tunnel: `ok` requires
  reachable tunnel + remote Magpie ready + provider pointing at the tunnel
  (unknown provider does not hard-fail); `warn` covers reachable tunnel with
  remote not ready, provider missing/mismatch, exposed listener or other
  configuration warnings; a failed tunnel is `fail`. Selection and actions
  are per `(host, channel)`, confirmation/busy UI names the channel, stale
  results are protected per channel, and the busy lock is global.
- Magpie actions in the interactive `net` view are local-only and never touch
  the proxy channel, remote Magpie, provider config or remote files.
  Install/repair writes `~/.local/bin/ssh-magpie-<alias>` (mode 755) and the
  LaunchAgent `<magpie label>.<alias>` forwarding
  `127.0.0.1:<port>:127.0.0.1:<upstream>` (default remote port 34250, logs
  `~/.local/state/remote-state/logs/magpie-<alias>.{out,err}.log` in a
  private 0700 directory with 0600 files, KeepAlive/RunAtLoad/Background/
  Throttle 10). Existing working session plists (including direct `ssh`) are
  verified without rewrite/restart; a running direct-ssh wrapper is upgraded.
  Port choice is a fixed policy: it is never changed silently; a read-only
  remote listener preflight detects conflicts and fails with instructions to
  stop the holder or set `magpie port <alias> <port>` and update the remote
  provider manually. A working tunnel with remote Magpie not ready yields a
  warning outcome. Stop disables and boots out the LaunchAgent while keeping
  plist/wrapper; uninstall removes the plist and managed wrapper only.
- Local config `magpie` directives: `magpie label <prefix>`, `magpie upstream
  <host:port>`, `magpie remote-port <port>`, and per-host `magpie port <alias>
  <port>`. Defaults are generic (`local.remote-state.magpie`,
  `127.0.0.1:3425`, `34250`).
- JSON keeps the existing `proxy` schema (`schema_version: 1`), adds a
  parallel `magpie` object per host (`health`, `service`, `tunnel_port`,
  `listeners`, `reach`, `remote` with installed/running/version/provider,
  `ssh_error`, `checked_at`, `checking`, `warnings`), and adds root `local`
  baseline gateway info for both channels.
- Compact host-heading badges in `all`/`gpu` now cover both
  channels as `· proxy <glyph> · magpie <glyph>`, using shared glyph semantics:
  `✓` green usable, `!` yellow warning/partial (for example an exposed
  listener, or a Magpie tunnel that works while remote Magpie is not ready),
  `✗` red failed, `…` dim checking, `–` dim no usable service (missing or
  stopped without a working tunnel). Stopped-while-still-working counts as
  usable, matching the detailed `net` view. Full diagnostics stay in `net`
  and `--json`.
- Local display config `proxy` directives: `proxy label <prefix>` (LaunchAgent
  label `<prefix>.<alias>`), `proxy upstream <host:port>`,
  `proxy port-base <port>` and `proxy remote-env <path>`. Defaults are generic
  (`local.remote-state.proxy`, `127.0.0.1:7897`, `27890`,
  `.config/proxy.env`).
- JSON output includes a `proxy` object per host (`health`, `service`, `env`,
  `listeners`, `reach`, `ssh_error`, `checked_at`, `checking`, `warnings`).
  `REMOTE_STATE_LAUNCH_AGENTS` and `REMOTE_STATE_LAUNCHCTL` override local
  discovery paths for tests or unusual setups.

### Fixed

- Local gateway key lifecycle: `d`/`Delete` on an existing key opens a
  confirmation and runs `magpie gateway-key remove <id>` locally (validated
  id, background call, list/error update, pending-selection invalidation,
  locked menu while running). A failed Apply now retains the chosen key
  (including a newly created key's one-time secret) in memory and reuses it on
  retry instead of leaving an unusable orphan local key; success, Update,
  closing the workspace, removing the key or exiting clears it. The manual
  guide explains retry/manual key creation and that Apply is not transactional.
- Remote proxy env updates are now symlink-safe like `.bashrc`: both configure
  and clean follow symlinks, preserve the link and atomically update the
  resolved target in mode 0600, skip identical content (still enforcing 0600),
  and clean a symlinked dotfiles target instead of deleting it (regular
  generated env files with only comments/proxy assignments are still removed).
- LaunchAgent logs moved from shared `/tmp` into
  `~/.local/state/remote-state/logs` with a 0700 directory and pre-created 0600
  log files; Watch mode creates a unique private ControlMaster directory under
  `/tmp` with exclusive create and mode 0700 (falling back to no multiplexing
  if it cannot).
- Remote installer downloads now use curl `--proto '=https' --tlsv1.2` and a
  private temporary file (`mktemp` with a umask-077 noclobber fallback),
  instead of a predictable `/tmp` fallback. Apply/Magpie confirmation and docs
  state that vendor installer scripts are downloaded and executed as published,
  not reviewed or pinned.
- Apply cancellation and partial-failure reporting are more accurate:
  Ctrl-C stops the local SSH client, later scripts are skipped, and a remote
  step already running may still finish. Proxy ensure failures after local
  writes/start or during remote config report that no rollback was attempted
  with retry guidance; Apply reports partial changes and does not claim
  rollback. The Apply confirmation now shows the exact tunnel action/target.
- Remote proxy `.bashrc` updates now follow symlinks, preserve the target
  file's mode, write atomically through a same-directory temporary file, skip
  identical content, and keep a one-time `<resolved .bashrc>.rs-backup` before
  the first change. Cleaning leaves `.bashrc` untouched when the managed helper
  block is absent. Repeated `configure` with the same config is now byte- and
  mtime-idempotent (no blank-line accumulation before the helper block); the
  backup itself is written atomically; an unmatched managed marker is preserved
  instead of truncating the rest of the file; transform failures abort before
  replacing either remote file. Proxy uninstall confirmation now also lists the
  managed local wrapper it removes.
- Read cadence no longer over-polls slow-changing data: the disk-only `data`
  view follows `--disk-interval` (default 60s) instead of the 5s GPU cadence,
  while `net` and `agent` remain baseline-plus-on-demand.

## [2.8.0] - 2026-12-14

### Changed

- Readability pass on the dense views. On wide terminals each host is now a
  small table with a column header (`GPU MODEL FREE UTIL VRAM TEMP PWR`);
  card rows drop the repeated `util`/`vram` labels, numeric columns are
  right-aligned, and the model column has a fixed width so values line up
  across models. Narrow terminals keep the inline-label fallback.
- The hierarchy is answer-first. Host alias, host `max free`, per-card `FREE`
  and fit headings are bold. Model names, percentages, process owners and disk amounts
  stay at body weight. Peripheral metadata (`top`/`container`/`pid` words,
  hostname, cores, load, fstype, configured path labels, units) is dim.
  Container names are no longer bold: the "who" line must not outrank the
  capacity answer.
- Card and host rows are reordered to match that hierarchy: `FREE` comes
  before `UTIL`/`VRAM`, and the host heading reads alias → `max free`/idle →
  hostname/load → disk. The idle tally is green when usable cards exist and
  yellow when none do; an offline marker is yellow.
- Disk summaries no longer colour both the amount and the percentage: the
  amount stays body text and only the threshold percentage takes yellow/red.
- The `all`/`gpu` rows no longer repeat a `STATE` word. Colour meaning moved to
  a second footer line (`legend util busy <10% 10-75% >75% · vram used <80%
  80-90% >90%`), which also appears after one-shot output. The `free`/`--need`
  ranking keeps its idle/warm/busy word because it is part of that view's
  ranking story.
- Empty bar cells are faint, and VRAM has its own green/yellow/red scale,
  separate from the util activity scale. A busy card with free memory now reads
  as a red activity bar beside a green memory bar instead of two alarms.
- Host blocks get a cyan `▌` gutter and a faint rule below the heading; disk
  totals are separated from the GPU summary with `│`. All structural chrome
  uses one accent colour (`Tone::Accent`, cyan) so green/yellow/red remain
  reserved for status.
- The watch-mode "stable card" highlight is now a theme-aware selection rather
  than a fixed tint. It queries the terminal's own foreground/background colours
  (OSC 10/11, 400 ms timeout) and steps the background toward the foreground to
  the first fill that reaches a 1.5:1 contrast, so the highlight is a luminance
  change that works on light and dark themes and never competes with the
  green/yellow/red thresholds. The row also gains a cyan `▸` marker as a
  non-colour cue; if the terminal cannot report its colours the row is
  underlined instead. The marker is stripped when a view is copied.
- The type scale is split into two muted levels so structure and data stop
  sharing one: peripheral text (labels, hostname, units) is dimmed with ANSI
  bright black, while pure structural chrome (rules, empty bar cells, the disk
  divider, separators) is one step further out with SGR 2. Cyan is now
  reserved for structural accents (`▌` gutters, column headers), and green/yellow/red are thresholds only.
- The title line colours the online count, idle count and disk alerts instead
  of printing the whole summary dim; the `free`/`--need` ranking and `data`
  view use the same accent-toned column headers.
- The top-process line is indented under the model column rather than under
  the card index. Its label and PID stay dim while the owner name and memory
  remain readable at body weight.

### Added

- VRAM bar thresholds now render green below 80% used (previously the default
  terminal foreground), yellow at 80–90%, red above 90%.
- Temperature is coloured only when it matters: yellow from 75 °C, red from
  85 °C.
- A compute-idle card with ≤10% VRAM free is now labelled `full` (red) rather
  than `idle` (green) in the free ranking, and such cards sort below usable
  ones. `all`/`gpu` rows show no state word at all; `--need` rows keep
  idle/warm/busy because the fit predicate has already checked the requested
  size.
- Idle counts in the title and host heading exclude `full` cards, so "2/8 idle"
  matches the cards that can actually take new work.
## [2.6.0] - 2026-12-13

### Changed

- `--top` is on by default in the `all` and `gpu` views (measured overhead is
  roughly 0.2–0.3 s per probe on a host with eight cards); `--no-top` hides it.

### Fixed

- A new SSH connection refused before authentication (`kex_exchange_identification`,
  `Exceeded MaxStartups`, or an immediate reset) is retried up to three times
  with a short jittered pause. This is the normal behavior of a busy shared
  login node and does not mean the host is down. In watch mode such a refusal
  now keeps the last good sample (aged by the `stale` marker) and retries in
  5 s instead of clearing every card and applying the 30 s offline backoff.

## [2.5.0] - 2026-12-13

### Added

- `--top` prints the largest compute process under each GPU card, so a busy
  card can be traced to a person or container without leaving the tool. The
  owner falls back from Docker container name to a short cgroup container id
  to the Unix user, and never needs `sudo`. The `gpu` view shows it by default;
  `all` enables it on request.
- `nvidia-smi` compute apps are now matched to their card by GPU UUID, and the
  probe reads the container id from `/proc/<pid>/cgroup`. When Docker is
  readable, one `docker ps` per probe maps the id to a container name.
- JSON `procs` entries gained `gpu`, `container` and `container_id`.
- The full `gpu` process list shows the container name instead of the
  misleading container-internal `root` user.

### Changed

- Process probing is still opt-in in the `all` view (`--top`); it adds one
  `docker ps` only when requested and remains read-only.

## [2.4.0] - 2026-12-13

### Added

- Local display config at `~/.config/remote-state/config` (or `--config=PATH`
  / `REMOTE_STATE_CONFIG`) with two directives: `pin` for the default host
  order, and `layout` for labeled paths on a host. An explicit `--pin` or
  `REMOTE_STATE_PIN` still wins over the file.
- Per-host path layouts: `layout gpu-a A100 projects=/work
  datasets=/datasets` prints each labeled path with its free space in the
  `all` view and adds the labels to the `data` view. A path resolves to its
  containing mount, and tight CODE/DATA mounts not covered by the layout are
  still reported. This makes the old machine-specific layout configurable
  instead of hardcoded.

### Changed

- The repository still contains no site-specific pin or path; the display
  config is entirely local and is never sent to a host.

### Fixed

- Mounts whose `df` source is empty are no longer collapsed into one another;
  the mount point is used as identity when no device is reported.

## [2.3.0] - 2026-12-13

### Added

- `--check` for scripts: exits 0 when `--need`, `--total` or `--min-free` can
  be met by a visible online host, 1 when not, and 2 on errors.
- `--filter=PAT` and interactive `/` search over alias, remote hostname, GPU
  model and mount path; `--exclude=PAT` hides matches.
- `--pin=ALIAS[,ALIAS]` / `REMOTE_STATE_PIN` replaces the hardcoded pinned
  host list, so the repository carries no site-specific aliases.
- Cluster summary in the title (GPU and idle counts, hosts with a disk at or
  above 90%) and an idle/pool summary in the free ranking.
- `probe_ms` per host in JSON and a slow-probe/stale-sample marker in watch
  mode.
- `schema_version` and a root `summary` object in JSON output.
- A "paths" line names the fullest CODE/DATA mount when it is at least 80%
  full, replacing the hardcoded A100 layout.
- End-to-end CLI tests with a fake `ssh`, plus GitHub Actions CI and release
  workflows, issue/PR templates, contribution and security guides.

### Changed

- `--ssh=CMD`, `--ssh-config=PATH` and `--roles=PATH` are now explicit
  options (the matching environment variables still work).
- Runtime errors exit 2; successful runs exit 0. Only `--check` uses exit 1.
- Host aliases that look like options and remote control characters are still
  sanitized; the project is prepared for public distribution without internal
  host names, usernames or paths.

### Fixed

- CSV probe output for `tegrastats`/`df` is cut off on hosts without GNU
  `timeout` (portable `run_limited` fallback).
- Long hostnames are truncated to 36 columns instead of pushing annotations
  off the line.

## [2.2.0] - 2026-12-13

### Added

- `--total=SIZE` pools each host's cards, splits the total evenly and reports
  `2×40G`, `4×20G` or `30+30+20G short XG`; `]` / `[` adjust it in watch.
- Per-host adaptive refresh: active 5s, 3× (capped 30s) after 90s idle,
  exponential offline backoff up to 5m, 50% duty cycle for slow hosts, at most
  six concurrent probes and staggered startup.
- Portable `run_limited` timeout fallback, 36-column hostname truncation and
  derived JSON availability fields.

## [2.1.0] - 2026-12-12

### Added

- Per-card rows, utilization/VRAM bars, job-fit ranking (`--need`), total-pool
  planning, per-card target (`+`/`-`), stability highlight, Ctrl-C panel copy
  and `--json`.
- Read-only POSIX `sh` probe, ssh_config-only host discovery, role-grouped
  storage and forwarding-isolated SSH options.

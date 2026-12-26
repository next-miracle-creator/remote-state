# remote-state

A fast look (read-only by default, with explicit confirmed actions) at every
host in your `~/.ssh/config`: which GPUs have
room, which cards are idle, and where the storage is tight. One SSH round trip
per host runs a self-contained POSIX `sh` probe; parsing, ranking, layout and
colours happen locally. The tool itself has no agent, daemon, database or
private host list.

```
shared  /nas0  nfs4  16T free / 43T  63%  · 3 hosts

▌ gpu-a  max free 47G · 2/2 idle  node-a1  96c  load 2.4  │  SYS 38G 61%  DATA 110G 72%
  ────────────────────────────────────────────────────────────────────────────────────────
  GPU   MODEL       FREE  UTIL             VRAM             TEMP   PWR
  GPU0  RTX 8000  47G/48G  ░░░░░░░░░░   0%  ░░░░░░░░░░   0%   31C   12W
  GPU1  RTX 8000  47G/48G  ░░░░░░░░░░   0%  ░░░░░░░░░░   0%   30C   11W
▌ gpu-b  max free 50G · 2/8 idle  node-b1  384c  load 113.9  │  SYS 555G 79%  CODE 184G 84%  DATA 669G 91%
  ────────────────────────────────────────────────────────────────────────────────────────
  paths  CODE /home 112G free 84%  ·  DATA /data 669G free 91%
  GPU   MODEL       FREE  UTIL             VRAM             TEMP   PWR
  GPU0  A100 80G  43G/80G  ██████████ 100%  ████░░░░░░  46%   84C  296W
  GPU1  A100 80G  50G/80G  ███████░░░  70%  ██████░░░░  37%   77C  294W

legend  util busy <10% 10-75% >75%   ·   vram used <80% 80-90% >90%
```


`remote-state` answers availability questions, not historical monitoring:

- **Which card can take a job right now?** `--need=40G` ranks cards by free
  VRAM and readiness; `--need=4x40G` asks for four same-model cards on one
  host.
- **Can one host pool enough VRAM?** `--total=80G` splits the requirement
  across the smallest set of cards and prints the concrete plan.
- **Is this scriptable?** `--check` exits 0 when the requirement can be met,
  1 when it cannot, and 2 on errors. `--json` carries the same facts.
- **Where is it full?** Role-grouped storage (`SYS`, `CODE`, `DATA`, shared
  network mounts) and a `paths` line for the fullest code/data mount.

## Install

Release archives for Linux (x86_64 static, aarch64) and macOS (Apple Silicon,
Intel) are produced by the release workflow; see
[RELEASING.md](RELEASING.md). From source:

```sh
cargo install --path .
# or
make install          # ~/.local/bin + per-view symlinks
```

`make install PREFIX=/somewhere` changes the destination. Requires only `ssh`
locally and `/proc`, `nvidia-smi` or `tegrastats` on the remote side — all
optional. The probe uses GNU `timeout` when available and a portable `sh`
fallback otherwise, so a slow `df` on a busy NFS mount is cut off after two
seconds instead of stalling the host's whole probe.

Remote host keys must already be trusted non-interactively (`BatchMode=yes`);
connect once with plain `ssh` first. See [Troubleshooting](#troubleshooting).

## Views

- `all` (default): every host with **every GPU card as its own row**, plus the
  host's `SYS` / `CODE` / `DATA` totals.
- `gpu`: the same per-card rows without disk totals, plus processes.
- `data`: every filtered mount with its role, size, used, free and use%.
- `free`: every discrete card across all hosts, **idle cards first**, then by
  free VRAM. This is the "which card can take a job now?" view; `--min-free=40G`
  keeps only cards with at least that much free, and `--max-util=25` adds a
  utilization ceiling. Alias: `avail`.
- `net`: detailed reverse-SSH service status per host for two independent
  channels, `proxy` and `magpie` (one host heading with two channel cards
  below it: local LaunchAgent, tunnel forward, remote readiness/config,
  listener, end-to-end check, warnings, and a local gateway baseline line).
  Aliases: `network`, `proxy`.
- `agent`: read-only agent/Magpie readiness board per host (Magpie install,
  daemon, tunnel, provider `mac`, gateway key and the four supported agent
  CLIs) plus an interactive per-host workspace to install/wire agents through
  Magpie. Aliases: `agents`; binary name `agent-state`. See
  [Agents through Magpie (`agent`)](#agents-through-magpie-agent).

`all` and `gpu` show the same card detail; they are sections of one report, not
an overview/detail pair. In their interactive views ↑/↓ selects a host
(highlighted with `▸`) and `Enter` opens that host's detailed workspace.

The binary name selects a view too: `gpu-state`, `data-state`, `free-state`,
`net-state` and `agent-state` behave like
`remote-state gpu|data|free|net|agent`.

## Who is using a card

By default one compact line under each card names the largest compute process
using it (`--no-top` hides it). This is for the common case where a card looks
occupied now but may free up later: you can see whose container is responsible
without leaving the tool.

```
  GPU1  A100 80G  ...  free 50G/80G
        top 41G  container train-vlm  ·  pid 1488643
```

The owner is resolved in this order, entirely without `sudo`:

1. Docker container name, when the remote user can read the Docker socket.
2. Short container id from `/proc/<pid>/cgroup`, when Docker is not readable.
3. Unix user, for a non-container process.

Inside a container `ps` usually reports `root`, which is why the container name
is preferred. When Docker is unavailable the line is less specific but still
truthful. Tiny entries such as Xorg are ignored. The line is on by default in
`all` and `gpu`; `--no-top` hides it, and `--procs` still prints the full process
list in the `gpu` view. It adds one `nvidia-smi` compute-apps query and, when
Docker is present, one `docker ps` per host probe; `--no-top` skips both. The
probe never writes to the host.

## Job fit

Free VRAM is the hard constraint; utilization is the soft signal for whether
the card is already contended. `--need` turns the free view into a fit
ranking and automatically selects it unless another view is named.

```
$ remote-state --once --need=40G
need 40G  4 candidates · 2 idle  · max free 50G  · 2 idle · 98G pool
  HOST  GPU   MODEL       FREE  VRAM             UTIL             STATE
  gpu-a GPU0  RTX 8000  47G/48G  ░░░░░░░░░░   0%  ░░░░░░░░░░   0%  idle
  gpu-a GPU1  RTX 8000  47G/48G  ░░░░░░░░░░   0%  ░░░░░░░░░░   0%  idle
  gpu-b GPU1  A100 80G  50G/80G  ████░░░░░░  37%  ███████░░░  70%  warm
  gpu-b GPU3  A100 80G  45G/80G  █████░░░░░  43%  ██████████ 100%  busy
```

`--need=4x40G` asks for four cards **of the same model on one host**;
`--any-model` drops the model constraint. Multi-card output groups candidates
per host and lists only the best N cards the job would use (idle first, then
most free); extras are summarised as `+N more candidates`.

Readiness labels:

- `FIT`: enough cards meet the VRAM size, and enough of them are **not busy**
  (idle or warm), or within an explicit `--max-util`.
- `MEM`: the VRAM fits, but not enough candidates are idle/warm; the suffix
  `2/4 idle/warm` says how many are not saturated.
- `2/4 ≥20G`: only two cards exist with that much free VRAM.

A card is `idle` below 10% utilization, `warm` up to 75%, and `busy` above.
With `--max-util=25`, candidates above 25% are removed entirely, so a `FIT`
under that flag means "within my ceiling", not necessarily idle.

In `all` and `gpu` views, the host line carries the same annotation:

```
gpu-b A100  ...  GPU max free 50G · 2/8 idle · MEM A100 80G 4×20G · 2/4 idle/warm
```

## Total fit: one job across several cards on one host

`--total=80G` asks whether a host can pool its cards for one job that needs
80G altogether. It uses the smallest set of cards that can cover the total
(idle/warm cards first) and splits it as evenly as their free VRAM allows, so
two roomy 48G cards become `2×40G`, not `48G+32G`:

```
TOTAL 80G  3/12 hosts fit  · split idle/warm first
gpu-a  2×40G
gpu-b  4×20G
gpu-c  30+30+20G
gpu-d  30+30+20G short 5G
```

A host is green when its free VRAM covers the total; a yellow line says how much
is short. `--max-util` removes saturated cards from the pool. The free view
puts this table above the per-card ranking; `all`/`gpu` add `TOTAL 80G: 2×40G`
to the host heading. The split is a capacity plan, not a scheduling guarantee: it ignores
NUMA/PCIe topology and interconnect, and it does not verify that the job can
actually span those cards.

## Check mode and exits

`--check` is the scriptable form of the same predicates. It runs one snapshot,
prints a verdict unless `--quiet`, and exits:

| exit | meaning |
|------|---------|
| 0 | every requested constraint is satisfiable |
| 1 | `--check` found no fit |
| 2 | usage or runtime error |

```sh
remote-state --check --need=40G --quiet || exit 1
remote-state --check --need=4x40G --total=160G --max-util=25
```

Multiple constraints are ANDed: each must be satisfiable by at least one
visible online host or card. `--check` needs at least one of `--need`,
`--total` or `--min-free`. `--check --json` prints the normal JSON document
and uses the same exit code.

## Filtering and host order

`--filter=PAT` is a case-insensitive substring match over the alias, remote
hostname, every GPU model and every mounted path. `--exclude=PAT` hides
matching hosts and may be repeated. In watch mode, press `/` to edit the filter
live; Enter applies, Esc cancels, and an empty pattern clears it. Mount paths
are only present in views that collect disk data (`all`, `data`); `gpu` and
`free` skip `df`, so a mount-only pattern will not match there.

```sh
remote-state --filter=a100
remote-state --filter=/scratch --exclude=spare
```

Host membership always comes from `~/.ssh/config`, including `Include` files.
Sorting is a rule, not a list: numeric aliases put `99xx` before `60xx`,
ascending within each series; other aliases sort by name. `--pin=ALIAS[,ALIAS]`
(or `REMOTE_STATE_PIN`) puts aliases first, in the order given. Explicit host
arguments keep the order you type.

Cards are ordered by model name by default. Press `s` in watch mode to sort
each host's cards by free VRAM, most free first; press it again for name order.
One-shot mode accepts `--sort-free` or `--sort=free|name`.

### Local display config

The optional file `~/.config/remote-state/config` (also `--config=PATH` or
`REMOTE_STATE_CONFIG`) supplies display preferences only. It never adds hosts
to the `ssh_config` list:

```text
# aliases to show first, in this order
pin gpu-a gpu-b

# layout <alias> [<profile>] <label>=<path> [<label>=<path> ...]
layout gpu-a A100 projects=/work datasets=/datasets/train

# reverse-SSH proxy conventions (local LaunchAgent label prefix <label>.<alias>)
proxy label com.example.remote_proxy
proxy upstream 127.0.0.1:7897
proxy port-base 27890
proxy remote-env .config/proxy.env

# Magpie tunnel conventions (independent channel, same label convention)
magpie label com.example.remote_magpie
magpie upstream 127.0.0.1:3425
magpie remote-port 34250
magpie port gpu-a 34251
```

`pin` sets the default order when `--pin` / `REMOTE_STATE_PIN` is absent. A
`layout` labels the paths that matter on one host: the `all` view prints each
path with its free space, and the `data` view adds the labels below that host's
mount rows. A path resolves to its containing mount, so `/datasets/train`
reports the free space of `/datasets`. A tight `CODE` or `DATA` mount that is
not already covered by a configured path is still reported. `proxy` sets the
local LaunchAgent label prefix (`<label>.<alias>`), the local upstream endpoint
a tunnel must point at, the base port for future service assignments, and the
remote proxy env file path relative to the remote home directory. Its defaults
are generic (`local.remote-state.proxy`, `127.0.0.1:7897`, `27890`,
`.config/proxy.env`). `magpie` configures the label prefix for the local
Magpie tunnel LaunchAgent, the local Magpie endpoint checked via `GET
/api/hello`, the default remote loopback port for new tunnels, and per-host
`magpie port <alias> <port>` overrides. Its defaults are generic
(`local.remote-state.magpie`, `127.0.0.1:3425`, `34250`). Unknown directives
are ignored, so an older binary can read a newer file.

## Reverse-SSH network services (`net`)

`remote-state net` (also `net-state`, `network`, `proxy`) covers a common
laptop-to-cluster setup in two independent channels: **proxy** (a local proxy
endpoint forwarded for `proxy_on`) and **magpie** (a local Magpie gateway
forwarded for the remote Magpie service). Each channel has its own local
LaunchAgent, tunnel, remote readiness and actions; acting on one never touches
the other. A local gateway baseline line at the top of the view checks the two
Mac-side endpoints once (`proxy` upstream TCP reachability and Magpie
`/api/hello` identity plus version). One combined read-only SSH probe per host
covers both channels when either service is installed, and uses `--noproxy
'*'` so ambient proxy settings are never inherited. The title counts `proxy`
and `magpie` separately.

### Proxy channel

A local LaunchAgent runs `ssh -R` so a local proxy endpoint (for example a
SOCKS/HTTP proxy on the laptop) is reachable at a loopback port on the remote
host. The remote env file merely describes that endpoint; helper functions or
applications opt in explicitly. The tunnel does not change the server's
default network path, so two questions are kept separate:

- **Is `proxy_on` actually usable?** This is the primary answer. A successful
  session needs a remote env file that declares a loopback proxy port, a
  listener on that port, and an HTTPS request to
  `https://www.google.com/generate_204` through the declared proxy returning
  HTTP 204. If all of that works, the host is `ok` — even if the local
  LaunchAgent is stopped or crash-looping because an older tunnel still serves
  the remote port. Local service state is shown as a diagnostic, not a veto.
- **If `proxy_on` is not usable, why?** A running service with a failed check,
  timeout, SSH failure or configuration warning means the forwarding service
  is up but the proxy path or its configuration needs attention. A stopped
  service (or a remote check showing no usable tunnel) means the forwarding
  service itself is not active. No plist at all is `none`/missing.

One read-only remote probe runs for every installed service (both running and
stopped) because a stopped LaunchAgent may still have a live tunnel; hosts with
no plist are not probed. The probe reads the configured env file and its
loopback port, checks which address the tunnel port listens on, and performs
the HTTPS check. Configuration problems (missing env, env/tunnel port
mismatch, exposed non-loopback listener, unexpected tunnel upstream, plist
error) are marked with a yellow warning and a note explaining why; a missing
env is not `ok` even if the tunnel port itself answers, because `proxy_on`
would have nothing to source. A non-loopback listener (`0.0.0.0:PORT` or
`[::]:PORT`) stays a warning even when the end-to-end check passes: `proxy_on`
works, but the remote `sshd` has bound the forwarded port on all interfaces
(for example `GatewayPorts yes`), so `127.0.0.1:PORT` is reachable from the
remote network. With `GatewayPorts yes` the server ignores the client's
`-R 127.0.0.1:...` bind address; making it loopback-only requires changing the
server's `sshd_config`. The warning note says so explicitly instead of looking
like a failed tunnel.

State is read once at startup: local LaunchAgent state once, then one baseline
remote check per installed service (asynchronously, so `net` columns fill in
as checks finish). Pressing `r` rereads local LaunchAgents and rechecks the
installed services once. Nothing is polled on a timer — neither local
LaunchAgent state nor the network — so launchd crash-loop retries do not make
the view flap; forwarding is stable once working. All of this inspection is
read-only. Active changes happen only through the explicit, confirmed actions
described below, and only in the interactive `net` view (never in `--once`,
`--json` or other views).

### Magpie channel

The `magpie` channel follows the same independent tunnel pattern, but its
readiness has three layers. A local LaunchAgent forwards a remote loopback
port to the local Magpie endpoint; the tunnel itself is checked with `GET
/api/hello` expecting HTTP 200 with a Magpie identity, and the remote side is
checked read-only for whether `magpie` is installed and running (with its
version) and whether the remote `mac` provider points at the tunnel loopback
port.

- `ok`: the tunnel is reachable, remote Magpie is running, and the `mac`
  provider points at the tunnel when detectable (an unknown provider does not
  hard-fail). A local LaunchAgent that is stopped or crash-looping is still
  diagnosed separately, and an older tunnel that still serves the tunnel port
  keeps the check passing.
- `warn`: the tunnel is reachable but remote Magpie is missing or not running,
  the `mac` provider is missing or points elsewhere, or a configuration warning
  exists (for example an exposed non-loopback listener, a local tunnel
  upstream/port mismatch, or a plist error). Working tunnel with remote Magpie
  not ready is a warning, never a red failure.
- `fail`: the tunnel check timed out, failed, or SSH failed while the local
  service is running.
- `none` / `unchecked`: no local LaunchAgent, or installed but not checked yet.

The `net` view groups each host under a single heading and shows its two
channel cards beneath it (proxy first, then magpie). The host alias is not
repeated on the cards; `proxy` and `magpie` are bold card titles with their
coloured detailed-health glyph. The SERVICE/TUNNEL/REMOTE/LISTEN/REACH/CHECKED
columns stay aligned across cards; REMOTE shows the remote proxy env/port for
proxy and the remote Magpie version/readiness for magpie. A channel with no
local service collapses to its title and `none`.

```
local  proxy 127.0.0.1:7897 ✓   ·   magpie 127.0.0.1:3425 ✓ 0.1.6776
  CHANNEL    SERVICE TUNNEL                REMOTE           LISTEN           REACH               CHECKED
▌ gpu-a
  proxy ✓    running 27894→127.0.0.1:7897  :27894           127.0.0.1:27894  ok 204 14ms         10:42:07
  magpie ✓   running 34250→127.0.0.1:3425  0.1.6776         127.0.0.1:34250  ok 200 12ms         10:42:07

▌ gpu-b
  proxy ✗    running 27895→127.0.0.1:7897  :27895           127.0.0.1:27895  timeout             10:42:07
  magpie –   none

▌ gpu-c
  proxy ✓    stopped 27896→127.0.0.1:7897  :27896           127.0.0.1:27896  ok 204 31ms         10:42:07
  magpie !   running 34250→127.0.0.1:3425  stopped          0.0.0.0:34250    ok 200 20ms         10:42:07
  ! remote magpie is not running
```

`gpu-c` illustrates the distinction: its LaunchAgent is stopped (and its
last launch error may say the remote port forwarding failed), but the older
tunnel still serves the port, so `proxy_on` works and the host counts as `ok`.
Warning and SSH-error notes appear inside the affected channel card below its
row; a stopped service also shows the last meaningful line from its
LaunchAgent stderr log when one is available (for example `remote port
forwarding failed for listen port 27896`). On narrow terminals each channel
card becomes a short block under the host heading (bold channel name, glyph,
service/pid, then wrapped tunnel/remote/listen/reach/checked fields). The title counts `ok`, `warn`, `fail`, and any
`unchecked`, `stopped`, `none` (so `stopped` means stopped *and* not usable);
the legend spells out `✓ usable`, `✗ failed`, `! warning`, `? unchecked`, `off
stopped`, `– no service`.

### Interactive actions (`net` watch only)

Select a `(host, channel)` card with `↑`/`↓` (or `j`/`k`; `g`/`G`/Home/End
jump to the ends). The selected channel card and its notes are highlighted
with the same theme-aware fill and `▸` marker used elsewhere. Keys act only on the
selected channel; the confirmation dialog and busy overlay name the channel.

- `i` or `Enter`: **install / repair** the selected channel's local service
  (so `proxy_on` works for proxy, or the Magpie tunnel is usable for magpie).
- `s`: **stop** the selected local forwarding service, keeping its plist and
  configuration so it can be resumed later.
- `u`: **uninstall** the selected channel (proxy: stop and remove local plist
  plus managed remote proxy block/helpers; magpie: stop and remove local plist
  plus managed wrapper only).

Each key opens a confirmation dialog showing the host, channel, current state,
chosen port, exact steps and any warning; `Enter` confirms and `Esc` cancels.
Only one operation runs at a time (global busy lock); while it runs a spinner
box is shown and all keys (including quit and `r`) are locked until the real
end-to-end check finishes. Results stale for the acted channel are ignored by
per-channel sequence numbers; the other channel is never mutated. After
acting, the result updates that host directly and appears as a footer notice.
Actions are not available in one-shot or JSON output.

**Install / repair (Ensure)** is an idempotent convergence action, not a blind
reinstall:

1. If `proxy_on` is already usable (`ok`) and the running service already uses
   the per-host wrapper, it only reruns the end-to-end check and changes no
   files. A stopped LaunchAgent in front of a still-working older tunnel is
   left untouched. A running service whose LaunchAgent still runs `ssh`
   directly is upgraded to the wrapper.
2. Otherwise it first scans the remote listeners. A valid existing tunnel port
   is reused when free (restarting the local service on that port if needed).
   If the plist is missing or malformed, does not use the wrapper, points at a
   different upstream, or its port is occupied by a lingering remote listener,
   it picks a fresh port from `proxy port-base` upward that is not used by any
   local LaunchAgent or remote listener. It never kills remote `sshd` sessions
   to free a port.
3. It installs the per-host wrapper `~/.local/bin/ssh-<alias>` (mode 755):
   `#!/bin/sh` followed by `exec -a ssh-<alias> <resolved-ssh> "$@"`, matching
   the naming convention of existing forwarding services so the process shows
   up as `ssh-<alias>` rather than plain `ssh`. An existing unmanaged file at
   that path is never overwritten (the action fails and asks you to move it
   aside). It then writes the local LaunchAgent atomically to
   `~/Library/LaunchAgents/<label>.<alias>.plist` (label `<label>.<alias>`),
   with `ProgramArguments[0]` pointing at that wrapper and the resolved
   wrapper's `ssh` executable receiving the absolute `ssh_config` path,
   `-a -x -NT -S none`, `BatchMode=yes`, `ExitOnForwardFailure=yes`,
   keepalives, `StrictHostKeyChecking=accept-new` and
   `-R 127.0.0.1:<port>:<upstream> <alias>`, with `KeepAlive`, `RunAtLoad`,
   `ProcessType=Background`, `ThrottleInterval=10`, and logs at
   `~/.local/state/remote-state/logs/proxy-<label>.{out,err}.log`. The log
   directory is created/forced to mode 0700 and both log files are pre-created
   mode 0600 before launchd starts (never world-readable files under `/tmp`).
4. It runs `launchctl enable gui/<uid>/<label>`, `bootout` (if already loaded),
   `bootstrap gui/<uid> <plist>` and falls back to `kickstart -k` if needed.
5. It writes the remote managed proxy block to `~/<remote-env>` (mode 600)
   with loopback `http_proxy`/`https_proxy`/`all_proxy`/`no_proxy` and matching
   uppercase variables at the chosen port, and installs `proxy_on`,
   `proxy_off` and `proxy_status` helper functions in `~/.bashrc`. The block is
   bounded by `# >>> remote-state proxy >>>` / `# <<< remote-state proxy <<<`
   in the env file and `# >>> remote-state proxy helpers >>>` /
   `# <<< remote-state proxy helpers <<<` in `.bashrc`; existing blocks and the
   legacy `# >>> proxy helpers >>>` block are replaced in place. Other lines
   are preserved. Rewrites follow symlinks (`~/.bashrc` or the env file may
   point into a dotfiles repository), keep the symlink itself, write atomically
   through a same-directory temporary file, and skip identical content.
   `.bashrc` keeps the target's original mode and its first change keeps a
   one-time backup at `<resolved .bashrc>.rs-backup` with the original mode;
   cleaning only touches `.bashrc` when the managed helper block is actually
   present, so an unrelated file is left byte-for-byte untouched (no backup,
   no mtime change). The env target is always mode 0600 (even when content is
   unchanged); configure and clean follow a symlink and never replace it.
   Cleaning a regular generated env file removes it when only comments/proxy
   assignments remain; a symlinked env keeps both link and target, writing
   back the cleaned content (or an empty file) instead of deleting the
   dotfiles target. Nothing is auto-sourced: `proxy_on` is still an explicit
   opt-in. Application configs are never modified.
6. It waits for the tunnel and runs the real HTTPS 204 check, then returns
   fresh local and remote state. A failed verification is reported with the
   probe reason and warnings; it is not hidden behind a launchctl success code.
   If the check passes but a configuration warning remains (for example an
   exposed remote listener), the result is a yellow warning whose notice reads
   `proxy_on usable on :PORT with warning: ...` — the tunnel itself is working.

**Stop** runs `launchctl disable` and `bootout` for the service, keeps both the
plist and the remote proxy config for a later `i`/`Enter`, and checks `proxy_on`
afterward. If an older tunnel still makes it usable, the host correctly stays
`ok` while the notice warns that the local service is stopped.

**Uninstall** stops the service, removes the managed proxy block and helper
functions from the remote host first (keeping the local plist if SSH fails so
uninstall can be retried), then removes the local plist and the managed
`~/.local/bin/ssh-<alias>` wrapper (an unmanaged wrapper file is left alone).
Unrelated shell lines and application configs stay untouched. Stop and
uninstall are refused for a host with no installed service.

**Magpie install / repair (Ensure)** is local-only and never changes the proxy
channel, remote Magpie, its provider configuration or any remote files:

1. If the tunnel is already usable and its local service is valid, it only
   reruns the read-only probe and changes nothing; an existing plist using
   direct `ssh` is accepted as valid (no rewrite or restart), while a running
   direct-`ssh` service is upgraded to the managed wrapper.
2. Otherwise it reads remote listeners first. The remote port is fixed policy:
   it is never silently changed. If the configured port is held on the remote
   host by another listener (and is not this service's own valid tunnel), the
   action fails with instructions to stop the holder or set `magpie port
   <alias> <port>` in the local config and update the remote provider manually.
   It never kills remote SSH sessions.
3. It writes the per-host wrapper `~/.local/bin/ssh-magpie-<alias>` (mode
   755) and the LaunchAgent `<magpie label>.<alias>`, forwarding
   `127.0.0.1:<port>:<magpie upstream>` (default remote port 34250), with
   `KeepAlive`, `RunAtLoad`, `Background`, `ThrottleInterval=10` and logs at
   `~/.local/state/remote-state/logs/magpie-<alias>.{out,err}.log` (private
   0700 directory and 0600 files, created before launchd starts), then starts
   it with `launchctl`.
4. It waits for the remote tunnel listener and reruns the real probe. If the
   tunnel works but remote Magpie is not installed, not running, or its
   provider is not ready, the outcome is a warning; installing/starting
   remote Magpie and editing its provider remain manual steps.

**Magpie stop** disables and boots out the local LaunchAgent while keeping the
plist and wrapper, and reports whether the tunnel still answers. **Magpie
uninstall** stops it and removes the local plist and managed wrapper; remote
Magpie, provider and files are never touched.

In `all` and `gpu` each host heading carries compact badges after
the GPU summary, collapsing each channel's detailed health to "is this channel
usable?":

```
▌ gpu-a  max free 47G · 2/2 idle · proxy ✓ · magpie ✓ · node-a1  96c  load 2.4
▌ gpu-b  max free 50G · 2/8 idle · proxy ✗ · magpie ! · node-b1  384c  load 113.9
▌ gpu-c  max free 40G · 1/4 idle · proxy – · magpie – · node-c1  64c  load 0.2
```

Both badges use the same glyph semantics:

- `✓` green: usable (detailed `ok`) — proxy_on works, or the Magpie tunnel is
  reachable with remote Magpie running and the provider pointing at it. This
  can hold even when the local LaunchAgent is stopped if an older tunnel still
  serves the remote port.
- `!` yellow: warning/partial — reachable but degraded, for example an exposed
  non-loopback listener (proxy_on still works), or a Magpie tunnel that works
  while remote Magpie/provider is not ready.
- `✗` red: failed — the check failed or timed out, SSH failed, or the installed
  service is stopped with no working existing tunnel.
- `…` dim: installed and not checked yet.
- `–` dim: no usable service (no LaunchAgent, or stopped with no working
  tunnel).

Detailed service, tunnel, readiness, listener and reach data plus warnings are
also available in `--json` (`remote-state --json net`). Both channels are
configured with the `proxy` and `magpie` directives described below; adjust
them to match your own LaunchAgent labels and local endpoints.

## Agents through Magpie (`agent`)

`remote-state agent` (also `agent-state`, `agents`) is the sibling view for
hosts where coding agents are routed through Magpie's `remote-magpie`
provider `mac`. The board is read-only: a local gateway baseline line at the
top, then one host heading followed by three status lines and, when present,
warnings.

```
local  proxy 127.0.0.1:7897 ✓   ·   magpie 127.0.0.1:3425 ✓ 0.1.6776

▌ gpu-a
  magpie ✓ running 0.1.6896 serve  ·  daemon ✓ active  ·  linger on
  link ✓ :34250 ok 200 12ms  ·  mac ✓  ·  2 models  ·  key ✓ set
  agents Claude ✓ mac/auto/demo-fast[1m]  ·  Pi ! CLI missing  ·  Codex –  ·  agy ✓ —  (2/4)
```

- **magpie** — terminal Magpie installed/running/version/role, systemd user
  service state, whether the unit PATH includes `~/.local/bin`, and whether
  linger is on. `linger off` is a neutral dim fact, not a warning.
- **link** — the Magpie tunnel end-to-end `/api/hello` result, whether remote
  provider `mac` points at this host's tunnel (`http://127.0.0.1:<port>`),
  the exposed model count, and whether a gateway key is set (never the key).
- **agents** — the four core harnesses (Claude Code, Pi, Codex and `agy`,
  Magpie's Antigravity CLI row) always appear, even when absent, followed by
  every additional detected `magpie ls` row such as OpenCode, VS Code, Qoder
  or Raycast. Extra rows use the display name Magpie reports and the model
  column already present in `magpie ls`, so no additional per-agent CLI query
  is run. Each row shows the detected state and current model read-only, or
  `! CLI missing` / `–` when absent. Detection is not connection: `magpie ls`
  also lists harnesses that are not routed through Magpie, and the view never
  changes routes by itself.
- Missing/mismatched provider, empty model lists, stopped daemons and
  `linger off` are shown once in the fact lines; an extra warning line is
  appended only for state not visible inline (currently daemon proxy-env drift).

The local gateway baseline (`proxy` and `magpie` on this Mac) is the same
line shown by the `net` view, so a missing local gateway is visible without
switching views. Long fact lines and hint/legend rows wrap, and very narrow
terminals clip with `…` instead of overflowing; the legend switches to a
compact form below 120 columns.

State is collected with the same isolated read-only SSH options as the other
views (one combined probe per host in watch mode; on-demand for one-shot and
JSON) and `GL`/`GC`/`GB`/`GM`/`GP` plus agent-specific typed records. The Agent
board itself never polls the GPU/disk probe; opening a host workspace runs a
single-host resource probe on demand for the inspected host (see below).
Nothing is written by `--once`/`--json`.

### Host workspace

The host workspace is the detailed per-host interface, and it opens with the
same gesture everywhere hosts are listed: select a host with ↑/↓ (or `j`/`k`)
in `all`, `gpu` or the `agent` board and press `Enter`. It opens on
`[overview]`; `a` jumps straight to its `agent` section and `n` to its `net`
section from the `agent` board. A single host heading carries five tabs:
`[overview]`, `gpu`, `data`, `net` and `agent`. `Tab`, `Shift-Tab` or `←`/`→`
cycle the tabs, number keys `1`-`5` jump directly, and `Esc` returns to the
host list you came from. Offline hosts are selectable too so their workspace
can show the probe error instead of silently doing nothing.

Opening a workspace starts a full on-demand probe for that single host (GPU,
memory, processes and disks) and keeps it fresh while a resource tab is open
(`r` refreshes immediately). In `all` and `gpu` the background collector skips
the focused host, and any in-flight collector result for it is ignored while
the workspace is open, so the detailed view is never overwritten by a partial
view-scoped sample. Outside the `agent` board the workspace also fetches the
host's agent facts on demand when the `overview` or `agent` tab is shown; all
five tabs therefore work from every host-list view.

The overview shows the local gateway baseline plus system identity/load/RAM,
GPU availability summary, storage paths, net channel status and the
agent/Magpie facts together; on it `g`, `d`, `n` and `a` jump to the matching
section. If the resource probe is still pending the resource sections say so;
an offline/error host shows the error while the net and agent facts remain
visible.

- `gpu`: that host's GPU card table and top processes (with `s` sort,
  `+`/`-` per-card need and `[`/`]` total targets).
- `data`: that host's mount table and configured layout labels.
- `net`: that host's two channel cards with the same read-only state and
  confirmed actions as the `net` view (`i`/`Enter` ensure, `s` stop,
  `u` uninstall), routed to the workspace host only.

The `agent` tab repeats the local gateway baseline and shows Magpie/link
facts without duplicating the per-agent summary (the table below is the agent
list). The four core agent rows and any extra detected `magpie ls` harnesses
carry checkboxes, each row showing the detected CLI, the current model
(read-only) and what Apply will wire. Unknown extra harnesses have no
automated installer: if one is not installed, Apply and the manual guide ask
you to install it yourself; when it is already detected, Apply wires it with
`magpie <display name> <model>` only if you explicitly check that row.

**Detection is not connection.** Magpie does not route every detected harness
through itself, and remote-state does not assume it does. All checkboxes start
unchecked (nothing is pre-selected based on harness name or on what other rows
show), and Apply's confirmation lists only the checked rows. Any unchecked
harness — whether it is a core row such as Codex or `agy`, or an extra row such
as OpenCode — keeps its existing native or Magpie route untouched; you can
also choose or change routes in the Magpie TUI (`t`) instead.

- checkboxes start **unchecked** and are transient (closing the workspace or
  finishing an Apply resets them); `Space` toggles the selected row;
- `↑`/`↓` or `j` select a row (so `k` is free for the gateway key menu);
- `m` opens the model picker: default (first `mac/auto/...`, otherwise the
  first `mac/...` model from provider `mac`) or any exposed `mac/...` model;
- `k` opens the gateway key menu on this Mac (see below);
- `a` or `Enter` opens the Apply confirmation;
- `t` launches `magpie tui` on the remote; if the daemon is not active a
  confirmation explains that the TUI may install/start the service on exit;
- `u` opens the Magpie update confirmation;
- `p` opens the harness proxy panel for this host (see below).

### Harness proxy panel (`p`)

The `p` panel configures outbound proxy settings **for the harnesses
themselves** (Codex, `agy`, Claude Code). It is independent of Magpie routing
and Magpie wiring: applying it does not check or change Magpie, the provider,
the gateway key or agent routes, and it is not part of Apply's normal
steps. It is available only in the workspace `agent` tab of the `agent` view
(alias `agent-state`), never in `all`/other views, one-shot or JSON output.

Pressing `p` performs a fresh read-only SSH probe of the three harness configs
and shows their state: green `✓ configured` when the managed proxy is already
present (and matches the target port), yellow `~ differs`/`custom`/`warning`
when values differ or are non-canonical, red `✗ conflict` for an unmanaged
`agy` alias/function in `~/.bashrc`, and dim `– not configured`. Codex and
`agy` are checked for set/update by default; Claude Code is listed too but
starts unchecked. `Space` toggles set/update, `x` toggles remove/revert (a row
can be set or removed, not both), `r` re-runs the read-only probe, `↑`/`↓`
select a row, `Enter` opens the confirmation summary, and `Esc` closes.

The confirmation lists the exact file, old values, new canonical values,
backup behavior, caveats and whether the Codex daemon will be restarted.
Enter applies, Esc goes back. The target port is taken from the remote proxy
env (`~/<proxy remote-env>`) or, when that file has no port, from the local
tunnel LaunchAgent's configured forward port — **tunnel health/reachability is
not a precondition** and no connectivity check is performed before writing.
Set/update needs a configured port; removal does not.

- **Codex** — updates `HTTP_PROXY`/`HTTPS_PROXY` (both
  `http://127.0.0.1:<port>`) and `NO_PROXY` (`localhost,127.0.0.1,::1`) in
  `~/.codex/.env` (or `$CODEX_HOME/.env`), preserving unrelated lines. The
  first matching key line is updated in place and duplicate managed keys are
  dropped; a managed marker block is appended only for missing keys. File
  mode is 600 and a `.bak-rs-<timestamp>` backup is kept. When a Codex
  app-server daemon is detected active, the confirmed step also runs
  `codex app-server daemon restart` after the file change (this interrupts
  running turns; the script rechecks active state and skips if it is no longer
  active). No daemon is started automatically.
- **agy** — installs a managed `agy()` wrapper block in `~/.bashrc` that runs
  `agy` in a subshell, sources the remote `~/<proxy remote-env>` (so the port
  follows `proxy.env` automatically), unsets `all_proxy`/`ALL_PROXY` (the
  shared env file may contain `socks5h://` entries), and execs the real binary
  found with `type -P agy`. Creation is refused if an unmanaged
  `alias agy=...` or `agy()` function exists outside the block. The wrapper
  only affects new or resourced interactive bash shells; non-interactive
  launchers (IDE/Orca/ssh command) bypass it, and an active `agy server` must
  be restarted manually in a proxied shell.
- **Claude Code** — merges the six proxy keys (`HTTP_PROXY`, `HTTPS_PROXY`,
  `NO_PROXY` and lowercase variants) into the `env` object of
  `~/.claude/settings.json` using the remote `python3`; all other settings and
  env keys are preserved. Invalid JSON or a non-object `env` fails without
  touching the file; mode is preserved (600 for a new file) with a
  `.bak-rs-<timestamp>` backup. Running sessions pick up the env at start, so
  restart them to apply changes.

Removal (`x`) removes only what this tool manages: the Codex marker block and
canonical loopback proxy/`NO_PROXY` lines (custom values are left alone), the
`~/.bashrc` `agy()` managed block, or the canonical managed proxy keys from
Claude Code's `settings.json` (custom values and other fields are preserved).
Each modified file is backed up first; no `sudo` is used.

### Apply

Apply is idempotent and only runs after an explicit confirmation (`Enter`
confirm, `Esc` cancel); the confirmation shows the exact tunnel target/action
and a summary of writes. While it runs a spinner overlay locks all keys except
`Ctrl-C`, which stops the local SSH client and marks the job cancelled; later
scripts are skipped, and the report explains where the job stopped. The remote
command already running may still finish or leave partial changes because
SSH cancellation is not a remote transaction, and nothing is rolled back.
Finish opens a step-by-step report modal (`Enter`/`Esc`/`q` closes) and
refreshes the host probe. When any step fails (including cancellation) the
report lists the failed step's error detail, a non-transactional/partial
changes note and a secret-free manual continuation guide (the commands and
`$KEY` placeholder the user can run directly after leaving the TUI); `Ctrl-C`
in that report leaves the TUI immediately so the user can continue in the
shell. Checkboxes and model picks are cleared after a job. On a failed Apply
the gateway key (including the one-time secret of a newly created local key)
is retained in memory so the next Apply reuses it instead of creating an
unusable orphan local key; it is cleared on success, Update, closing the
workspace, removing that key, or leaving the process. The manual guide also
explains how to create a fresh key for manual use and remove unused local
keys.

1. **Magpie terminal CLI** — if `~/.local/bin/magpie` is absent, downloads the
   vendor's official installer over HTTPS only (curl `--proto '=https'
   --tlsv1.2`, private 0600 temporary file) and runs it with `--tui` (and
   `--proxy` when a proxy is confirmed). The vendor script is executed as
   published and is not reviewed, pinned or sandboxed by remote-state; install
   Magpie yourself first if you want to inspect/pin it.
2. **Magpie daemon** — runs `magpie daemon install` only if the service is
   missing/inactive, its PATH lacks `~/.local/bin`, or its recorded proxy env
   differs. The command environment is rebuilt from scratch with `env -i`,
   a deliberate PATH (`<magpie dir>:$HOME/.local/bin` plus common user
   package-manager dirs — bun, volta, pnpm, npm-global, nvm, fnm, asdf, mise,
   cargo — and standard system dirs), XDG runtime/config vars and proxy
   variables only when a usable proxy was confirmed. Every remote script
   prepends the same user dirs to `PATH` because non-login SSH shells often
   omit them.
3. **Provider `mac`** — adds it as
   `magpie provider add remote-magpie - url=http://127.0.0.1:<tunnel-port> id=mac`
   with the gateway key on stdin when missing (never blindly re-added, since a
   duplicate id would become `mac-2`; if `provider add` exits with an error but
   a fresh probe shows the provider now exists, the step is marked recovered
   and only a missing key/refresh is completed); sets the URL if it points elsewhere;
   updates the key with `magpie provider key mac -` (stdin) when missing or
   when a new/existing key was chosen; refreshes models
   (`magpie provider refresh mac`) after changes or when the list is empty.
4. **Checked agents only** — installs a missing CLI, then wires it with
   `magpie <agent> <model>` using the chosen model or default. Claude uses the
   vendor's official installer script; Codex uses Homebrew cask on macOS or
   the vendor's official Linux installer; both scripts use HTTPS-only TLS 1.2+
   downloads and private temp files and are executed as published (not
   reviewed/pinned by remote-state). Pi tries `bun`, yarn 1, `pnpm`, then
   `npm` (`@earendil-works/pi-coding-agent`) and refuses a non-writable npm
   global prefix instead of using `sudo`; `agy` has no automated installer and
   is reported as a manual step. Unchecked agents are not touched. When at
   least one checked agent is a supported proxy target that is not installed
   yet (Codex or Claude Code), the Apply confirmation also asks whether to
   configure the harness proxy after install (checked by default; `p` toggles
   it). If Apply succeeds and the agent is verified installed, the same
   managed proxy configuration runs for the newly installed agents using the
   configured proxy port (no tunnel health check, no Codex daemon restart).
   A failed Apply keeps steps that already succeeded; retry Apply or follow the
   manual guide (no rollback).

### Gateway key menu

The remote provider needs a gateway key. Keys are listed/created/removed
**on this Mac** through the Magpie CLI (`magpie gateway-key list` / `add
<name>` / `remove <id>`, with `REMOTE_STATE_MAGPIE` able to point at a
specific binary). The menu offers:

1. **Create a new key named after the SSH alias** (default) — the secret is
   printed once by the CLI on this Mac, kept in memory only, and sent to the
   remote command on stdin. If a local key with that name already exists the
   menu blocks creation, explains the collision, and points to the existing
   key below or a custom name.
2. **Create a new key with a custom name** — validated to 1–64 printable
   characters and not starting with `-`.
3. **Existing keys on this Mac** — listed with id, name, state, masked value
   and access. Magpie's CLI cannot reveal an existing key's secret and this
   tool never reads Magpie's internal secret files, so choosing an existing
   key asks you to paste its secret (input is masked as `•`).
4. **Remove an existing local key** — with an existing key selected in the
   list, `d`/`Delete` opens a confirmation naming the key/id and then runs
   `magpie gateway-key remove <id>` in the background. This is local-only: it
   never changes remote providers or other hosts, removes the key from the
   list on success, keeps it listed with the error on failure, clears a
   pending selection for that key, and locks menu keys until the CLI returns.
   Removing a key that a remote provider still uses will make that provider
   fail authentication until a new key is set.

The secret is never displayed, logged, written to config, placed in argv, or
included in notices/reports; failure details are redacted. It moves from the
menu into the Apply worker thread only. A newly created local key's secret (or
a pasted existing-key secret) is retained in memory only when Apply fails, so
the next Apply retries with the same key instead of creating an orphan; it is
cleared on success, Update, closing the workspace, removing that key, or
exiting. The key label (not the secret) is shown in the workspace and
confirmation dialog. If provider `mac` is missing or has no key, Apply opens
this menu first; if a key was already chosen, Apply reuses it for that
workspace session. An existing remote key can be kept by choosing no new key
when it is already set.

### Proxy-first network behavior

Every network operation defaults to the remote proxy and falls back to direct
when the proxy is not usable:

- The proxy port comes from the `net` view's end-to-end check (`proxy_on`
  usable, env port known). If the current state has no confirmed proxy, the
  Apply/Update worker runs one isolated read-only proxy probe before starting.
- Downloads (Magpie installer, Claude/Codex installers; curl uses `--proto
  '=https' --tlsv1.2` and a private 0600 temp file, falling back to an
  exclusive umask-077 noclobber file if `mktemp` is unavailable), `magpie update`,
  `magpie provider refresh`, agent installers/package managers and
  `magpie tui` use the confirmed proxy first. On failure or when no proxy is
  confirmed, they retry directly with every inherited proxy variable unset
  (`http_proxy`, `https_proxy`, uppercase variants, `all_proxy`, `no_proxy`).
- Provider add/set/key use the proxy environment when confirmed and a clean
  direct environment otherwise; add is not retried automatically to avoid
  duplicate provider ids.
- `magpie tui` gets the proxy environment only when a proxy is confirmed, and
  always starts with stale inherited proxy variables cleared.

### Update Magpie

`u` confirms `magpie update [--proxy http://127.0.0.1:<port>]` on the remote
(up to 10 minutes; proxy-first with direct retry, or direct with proxy
variables unset when no proxy is confirmed). Magpie verifies the newest
release and restarts the running service, letting in-flight requests finish.
A fresh probe afterwards records the before → after version, calls out an
unchanged version instead of claiming an update, fails if Magpie is not
running after a successful update, and adds non-fatal notes when the daemon is
inactive or its proxy env differs from the current proxy (Apply repairs it).

## Interactive watch

Watch is the default on a terminal; `--once` prints one snapshot and `--json`
emits one machine-readable snapshot. In `all` and `gpu`, ↑/↓ (or `j`/`k`),
PgUp/PgDn and Home/End (`g`/`G`) select a host, highlighted with `▸`, and the
list scrolls to keep it visible; `Enter` opens its workspace. The `agent`
board uses the same selection keys and `Enter`. In other views the same keys
scroll. The mouse wheel always scrolls; `q`/Esc quits (inside a workspace, Esc
closes it first).

- `/`: filter by alias, hostname, GPU model or mount. Enter applies, Esc
  cancels, an empty pattern clears. `Ctrl-U` clears the edit line.
- `+` / `-`: change the per-card free-VRAM target in 20G steps. It starts at
  20G, or at `--need` / `--min-free` when one is given.
- `]` / `[`: change the per-host total target in 20G steps; `[` down to 0
  turns the total check off.
- A card row gets a `▸` marker and a quiet background fill after **3 consecutive
  samples** in which its free VRAM is at or above the target. The fill is not a
  status hue: it is derived by querying the terminal's own foreground and
  background colours (OSC 10/11) and stepping the background toward the
  foreground until the fill reaches a 1.5:1 contrast against the terminal
  background — the smallest step that still reads as a difference. Selection is
  therefore a luminance change, so it works on light and dark themes alike and
  never collides with green/yellow/red. The `▸` is a non-colour cue, so the
  highlight still works without colour. If the terminal cannot report its
  colours (or the 400 ms query times out), the row is underlined instead. A dip,
  an offline host, or changing the target resets the streak, and the marker is
  stripped when the view is copied with `Ctrl-C`. The footer band uses the same
  palette and ramp at a quieter 1.16:1 contrast step (see Interactive watch).
- `r`: probe every host immediately and return to the fast cadence.
- `Ctrl-C`: copy the current view as plain text, excluding offline hosts. The
  footer briefly shows `copied N lines`.
- `s`: toggle per-host card order by name or free VRAM (not in the free view).

The footer hint/legend band carries a quiet background fill derived from the
terminal palette, so it stays visually separate from the host content without
becoming a second highlight. It is the same background-toward-foreground
luminance ramp as selection, but at a 1.16:1 contrast step instead of the
selection's 1.5:1; the fill covers both the key hint and the colour legend
rows. If the terminal cannot report its colours, the footer keeps the plain
terminal background rather than guessing a fixed colour.

A slow host keeps showing its previous sample; the heading says `probe 1.2s`
for a slow probe and `stale 30s` when the sample is older than three refresh
periods. The highlight is about VRAM only: a highlighted row can still be
`busy`, which the utilization bar and state word show separately.

Probes are view-scoped: `data` never calls `nvidia-smi`, `gpu` skips `df`, and
process lists are only fetched when the gpu view displays them. `--json`
fetches every section.

### Refresh cadence

Each host has its own schedule rather than one global round, so a slow host
never delays everyone else and a refresh never fires every SSH command at the
same instant:

- While you are interacting, GPU viewers (`all`, `gpu`, `free`) probe
  each host every `--watch=SEC` (default 5s). After 90s without a key or scroll
  the interval becomes 3× (capped at 30s); the next input returns to the fast
  cadence. `r` refreshes everything immediately.
- The disk-only `data` view refreshes on `--disk-interval=SEC` (default 60s,
  never faster than `--watch`), because filesystem usage does not need
- `net` and `agent` views do not run a periodic SSH loop at all: they take one
  read-only baseline probe and refresh only on `r`, after an operation, or
  when their workspace actions need fresh state.
- Offline hosts back off exponentially: 30s, 60s, 2m, 4m, then 5m. A success
  resets the backoff.
- A host whose probe takes longer than the interval is spaced to at most a
  50% duty cycle, and at most 6 probes run concurrently. Startup probes are
  staggered over ~1.2s.
- Disk stats are cached for `--disk-interval=SEC` (default 60s,
  `REMOTE_STATE_DISK_INTERVAL`) per host even inside GPU views.

## JSON

`--json` (or `-j`) prints one snapshot of every visible host, including
unreachable ones. `schema_version` is bumped only when an existing field
changes meaning or disappears.

```json
{
  "schema_version": 1,
  "generated_at": "2026-12-13T10:00:00Z",
  "summary": {
    "hosts_total": 12,
    "hosts_online": 11,
    "gpu_count": 96,
    "idle_gpus": 23,
    "max_free_mib": 49145
  },
  "hosts": [
    {
      "alias": "gpu-a",
      "online": true,
      "probe_ms": 184,
      "hostname": "node-a1",
      "gpu_count": 1,
      "max_free_mib": 49145,
      "pool_free_mib": 49145,
      "idle_gpus": 1,
      "gpus": [
        {
          "index": 0,
          "name": "NVIDIA RTX 8000",
          "free_mib": 49145,
          "avail_mib": 49145,
          "headroom": "idle",
          "util": 0,
          "mem_used_mib": 33031,
          "mem_total_mib": 49152,
          "temp_c": 31,
          "power_w": 12.0,
          "shared": false
        }
      ],
      "procs": [],
      "filesystems": []
    }
  ]
}
```

Each GPU also carries `free_mib` (null on shared-memory Jetsons), `avail_mib`
(what a new job may take; equal to `free_mib`), and `headroom` (`idle` /
`warm` / `busy` / `unknown`).

Each online host summarises `gpu_count`, `max_free_mib`, `pool_free_mib` and
`idle_gpus`. `probe_ms` is the end-to-end SSH probe time. Offline hosts have
zero/null availability fields.
Each `procs` entry carries `pid`, `user`, `mem_mib`, `cmd`, the card index in
`gpu`, and the Docker `container` / `container_id` when they could be resolved
(`"-"` otherwise).

The root also has a `local` object with the baseline gateway checks:
`checked`, `proxy` (`upstream`, `reachable`, `detail`) and `magpie` (`upstream`,
`reachable`, `version`, `detail`).

Each host also includes a `proxy` object (or `null` when the view does not
collect proxy state): `health` (`ok` / `warn` / `fail` / `unchecked` /
`stopped` / `missing`), `service` (`status`, `installed`, `running`, `label`,
`pid`, `plist`, `program`, `forward` with raw/bind/port/upstream, `error` and
`last_error` from the LocalAgent stderr tail when stopped),
`env` (`present`, `port`), `listeners` (`port`, `address`), `reach` (`state`,
`http_code`, `latency_ms`, `detail`), `ssh_error`, `checked_at`, `checking` and
`warnings`. Installed services, including stopped ones, are probed, so a
stopped service can have `health: "ok"` together with `service.status:
"stopped"` when an older tunnel still makes `proxy_on` work. Missing services
(no plist) are not probed and have `env: null` and an `unchecked` reach state.

A parallel `magpie` object carries the independent channel: `health` (`ok` /
`warn` / `fail` / `unchecked` / `stopped` / `missing`), `service` (same shape
as proxy), `tunnel_port`, `listeners`, `reach` (the tunnel's `/api/hello`
check), `remote` (`installed`, `running`, `version`, `provider` as
`points` / `mismatch` / `missing` / `unknown`, `provider_detail`), `ssh_error`,
`checked_at`, `checking` and `warnings`. The existing proxy schema and
`schema_version: 1` are preserved.

An `agent` object is included only for the `agent` view (otherwise `null`):
`checked_at`, `checking`, `ssh_error`, `magpie` (`installed`, `running`,
`version`, `role`, `binary`), `daemon` (`installed`, `state`, `active`,
`proxy_port`, `path_ok`, `linger`), `tunnel` (`port`, `reachable`, `reach`
with state/http_code/latency_ms), `provider` (`id`, `state` as `points` /
`mismatch` / `missing` / `unknown`, `root`, `expected_root`, `key_set`,
`models`, `fetched`), `proxy` (`usable_port` or `null` for proxy-first
decisions), `warnings`, and `agents` (the four core rows plus any extra
`magpie ls` harnesses, each with `id`, `name`, `detected`, `cli_missing`,
`current_model`). Extra row ids are slugs derived from the display name (for
example `opencode`, `vs-code`); Apply uses the display name as the Magpie
selector. Gateway key secrets and masked values are never serialized.

## GPU display and colours

On a wide terminal every host renders as a small table with one column header
and one row per card:

```
  GPU   MODEL       FREE        UTIL             VRAM             TEMP   PWR
  GPU1  A100 80G  24G/80G  ██████████ 100%  ████░░░░░░  46%   67C  316W
```

The columns are ordered by what the tool answers. Capacity comes before
activity: the first thing after the card identity is how much a new job can
use.

- `FREE`: VRAM still available on that card, right-aligned and bold.
- `UTIL`: percent of time the GPU was busy. The bar's filled cells use the
  activity colour (green idle, yellow warm, red busy).
- `VRAM`: fraction of that card's memory in use. Memory has its own scale
  (green while there is room, yellow at 80–90%, red above 90%) so a busy card
  with free memory shows a red activity bar next to a green memory bar.
- `TEMP`, `PWR`: temperature and power draw.

The `all` and `gpu` rows carry no state word. A second footer line explains the
colour ranges instead, so the information stays in the table header and rows:

```
legend  util busy <10% 10-75% >75%   ·   vram used <80% 80-90% >90%
```

Green means room, yellow means getting busy, red means tight; `util` measures
activity over the sample and `vram` measures card memory in use. In the
`free`/`--need` ranking the `STATE` word remains (`idle`, `warm`, `busy`), and a
compute-idle card with 10% or less VRAM left is labelled `full` rather than
`idle`.

Typography follows a three-level hierarchy, and weight means importance rather
than decoration:

- **Primary (bold):** the host alias, the host's `max free` amount, each card's
  `FREE` figure, and the `need`/`free cards` headings.
- **Secondary (body weight):** model names, percentages, process owners,
  process memory, disk amounts and mount paths. These explain or qualify the
  answer.
- **Structural (faint):** rules (`─`), empty bar cells (`░`), the disk divider
  (`│`), path/legend separators and column gaps.
- **Peripheral (dim):** `top`/`container`/`pid` words, hostname, core count,
  load, probe time, filesystem types, configured path labels, units.

The palette is deliberately small and each colour has one job. Body text is the
terminal foreground. Peripheral text is dimmed with ANSI bright black (`\x1b[90m`)
rather than grey, because bright black keeps its colour on terminals that map it
to a legible grey and can still be brightened back by a user's own theme.
Structural chrome — rules, empty bar cells, dividers, separators — is one step
further out: SGR 2 (`\x1b[2m`), which is a de-emphasis, not a hue. Structural
chrome therefore never competes with data. Cyan is reserved for structure that
you act through or read across (`▌` gutters, the header). Green, yellow and
red are reserved for thresholds only.

Status colour is applied only to thresholds, never to all text in a row: the
disk amount stays body text while its percentage turns yellow/red. A container
name therefore never outranks the capacity number, and every colour cue still
has a number or word beside it, so the display survives `NO_COLOR` and
colour-vision differences.

Empty bar cells are faint, numeric columns are right-aligned, and the header,
host gutter (`▌`), rules and disk divider use a single cyan accent so
structural chrome stays distinct from green/yellow/red status data. Narrow
terminals fall back to the older inline `util`/`vram` labels and show usable
VRAM in the inline `free` field; below 70 columns temperature and power are
dropped before anything is clipped.

The host line leads with the answer: `max free` on any single card, then how
many cards are compute-idle; hostname, cores and load follow as context. The
largest single free chunk is what matters for starting a job; summing free
VRAM across cards would overstate it. A card can show `0% util` and still have
little free VRAM because a loaded model is resident, so read both bars: `idle`
means no kernel is using the GPU, not that its memory is empty.

`utilization.gpu` means "a kernel was resident during the sample window".
Jetson reports shared RAM, so its VRAM bar is replaced by `shared` and state
follows engine load.

## Disk display

Mounts are classified as `system` (`/`), `code` (repos/home), `data`
(datasets/bulk), `shared` (network filesystems), or `other`. The `all` view
shows **local free space** per role, with the percentage of the **fullest mount**
in that role coloured (yellow ≥80%, red ≥90%) while the amount stays body text.
A `paths` line names the fullest `CODE` and
`DATA` mount when it is at least 80% full, which surfaces a tight component
that a role total can hide. A configured [layout](#local-display-config)
replaces those role names with the labels and paths you chose, and still
reports any tight mount the layout did not cover.

Network mounts (`nfs*`, `cifs`, `smb3`, `9p`, and `/nas*`) are one shared
resource: they are shown once on a `shared` line above the hosts, never summed
into a host's local `data` total. The `data` view lists each mount. Disk stats
are cached for 60s, so refreshes stay light. No `du` scan is ever run.

Default role patterns live in `src/model.rs`. The optional roles file is only a
mount-classification override — the tool needs no config to run — and is read
from `~/.config/remote-state/roles` or `REMOTE_STATE_ROLES`:

```
# role pattern
data /newdisk*
code /home/user/projects
```

First match wins; user rules are checked before the defaults.

## Safety and privacy

Every non-interactive `ssh` call is `BatchMode=yes`, no agent/X11/TTY/
keyboard-interactive, and `ClearAllForwardings=yes`, so `LocalForward`/
`RemoteForward` rules are never activated and cannot collide with sessions
already using those ports.
One-shot probes also pass `ControlMaster=no ControlPath=none`, so they never
reuse a multiplexed session you already have open. Watch mode creates a
fresh private ControlMaster socket directory under `/tmp`
(`rs-<pid>-<time>-<attempt>`, exclusive create with mode 0700) and exits the
masters and removes that directory on quit; if it cannot create the private
directory, probes run without a shared master.

Text received from a host (hostname, GPU model, mount, process name, SSH error)
is stripped of control characters before rendering or copying, so a remote
machine cannot inject terminal escape sequences. Host aliases that look like
ssh options (leading `-`) are ignored.

The tool has no telemetry and makes no external network access beyond the
`ssh` commands it runs and loopback checks of the configured local proxy and
Magpie endpoints (the Magpie check calls `GET /api/hello` on the loopback
upstream; `--noproxy '*'` prevents ambient proxy inheritance). It does not
register jobs or inspect quotas. Process/container attribution uses reads only
(`nvidia-smi`, `/proc`, `docker ps`) and Docker access is optional. The `net` channel inspection reads local LaunchAgent files and `launchctl
list`, and its remote probe only reads the proxy env file, `ss`/`netstat`
listeners, an HTTPS request through the declared proxy, the tunnel's Magpie
`/api/hello` endpoint, and remote Magpie status/provider output (read-only,
with `--noproxy '*'`). The `agent` probe adds only read-only Magpie queries
(`status --json`, `ls`, `<agent> model` for the four core harnesses,
`provider show mac`), systemd unit state and linger, and never reads Magpie's
internal secret files. Extra harnesses are discovered from `magpie ls` without
additional per-agent model queries. The only
writes are confirmed interactive actions: the `net` actions described above
(installing/repairing, stopping or uninstalling the forwarding LaunchAgent
and its `~/.local/bin/ssh-<alias>` (proxy) or
`~/.local/bin/ssh-magpie-<alias>` (magpie) wrapper, writing/cleaning the marked
managed blocks in the remote proxy env file and `.bashrc` for the proxy
channel only, and local launchd changes for Magpie), and the `agent` Apply /
Update actions (installing/updating Magpie and its daemon unit, adding or
updating Magpie provider `mac` and its models, installing a checked agent CLI
through its official installer/package manager, and wiring a checked agent
through `magpie <agent> <model>`). Gateway key creation and removal happen on
this Mac through `magpie gateway-key add`/`remove`; the secret is sent to the
remote over SSH stdin only and never appears in argv, logs, reports or config.
Proxy/Magpie LaunchAgent logs live in a private 0700 directory with 0600 files
under `~/.local/state/remote-state/logs`. Installer downloads are HTTPS-only
with TLS 1.2+ and private temp files, but vendor installer scripts are run as
published (not reviewed or pinned). Actions are not cross-host transactions:
partial failures are reported explicitly and nothing is rolled back; retry the
idempotent action or use the manual guide. Nothing uses `sudo`. Actions use
the same isolated `BatchMode` SSH options, never kill remote sessions, never
modify unrelated application configs (only Magpie's own provider/agent wiring
via its CLI), and never run without an explicit confirmation. One-shot and
JSON views never perform actions.
There is no site-specific host, path, alias, user or booking in the source; use
`--pin`, `--filter`, the display config, the roles file and `ssh_config` for
local policy. The display config is read locally and is never sent to a host.

## Design notes from other tools

- **[nvitop](https://github.com/XuehaiPan/nvitop)** and
  **[nvtop](https://github.com/Syllo/nvtop)**: per-card utilization and memory
  bars, and the distinction between "kernel resident" and "memory occupied".
  Borrowed the two-bar card row; skipped history graphs, process killing and
  environment views.
- **[gpustat](https://github.com/wookayin/gpustat)** and
  **[gpustat-web](https://github.com/wookayin/gpustat-web)**: compact per-card
  output, JSON, and SSH fan-out across nodes. Borrowed the low-noise table
  style and the "aggregate many hosts" idea; skipped per-user attribution and a
  web server.
- **[duf](https://github.com/muesli/duf)**: mount/role filtering with
  free/used/use% and sortable output. The `data` view follows that shape; no
  directory scan.
- **Slurm `sinfo` / [sltop](https://github.com/whats2000/sltop)**: availability
  first (`idle`/`mix`/`alloc`). The `free` ranking fills that role without
  requiring a scheduler. A Slurm job view is deliberately left to scheduler
  clients.
- **[rs-top](https://github.com/ruiiiijiiiiang/rs-top)**,
  **[flotop](https://github.com/rshzrh/flotop)** and RackTop-style dashboards:
  agentless SSH fan-out, an embedded probe, bounded concurrency, and idle-GPU
  filters. `remote-state` keeps one `ssh_config`-owned host list and a
  single-shot binary instead of a desktop app or a remote agent.

Deliberately not included: time-series storage, sparklines, alerting daemons,
Prometheus export, process termination, job submission, per-container quota
accounting and `du` scans. They add state or remote writes without helping the "what can run now?"
decision.

## Scope

This is primarily an availability and analysis tool, not an admin or
compliance dashboard. It reports aggregate card and disk state and does not
manage jobs, containers or users. The only mutating paths are the explicit,
confirmed interactive `net` and `agent` actions described above.

## Source layout

- `src/main.rs` — CLI entry, TUI loop, filter prompt, per-host scheduler,
  `--check`, clipboard.
- `src/probe.rs` — `ssh` invocation, the embedded POSIX `sh` probe, record
  parser, control-character sanitization.
- `src/model.rs` — data model, role classification, host order/filter, fit and
  total-pool math.
- `src/render.rs` — one styled layout used by both the TUI and plain output;
  width, wrapping and colour thresholds live here.
- `src/cli.rs`, `src/hosts.rs`, `src/json.rs` — flags, ssh_config discovery,
  machine-readable output.
- `src/local.rs`, `src/proxy.rs`, `src/magpie.rs`, `src/net.rs` — local
  display/proxy/magpie config, LaunchAgent discovery, proxy and
  Magpie probes, local gateway checks, and health classification.
- `src/proxy_ops.rs` — confirmed `net` actions for both channels: planning,
  port choice, plist generation, launchctl lifecycle and managed wrappers
  (plus managed remote proxy blocks for the proxy channel).
- `src/agent.rs`, `src/agent_ui.rs`, `src/agent_ops.rs` — agent/Magpie probe
  and models, board/workspace layouts, and confirmed Apply/Update/TUI
  operations with proxy-first scripts and stdin-only gateway key transport.
- `tests/cli.rs` — end-to-end tests with a fake `ssh` and fake LaunchAgents.

## Development

```sh
make            # cargo build --release
make test
make check      # fmt --check, tests, clippy -D warnings
make install    # ~/.local/bin plus the view symlinks
```

CI runs the same checks on Linux and macOS and verifies the declared MSRV
(1.88). Release tags build static Linux and macOS archives. See
[CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) and
[RELEASING.md](RELEASING.md) for the project process.

## Troubleshooting

- **`Host key verification failed`**: `BatchMode=yes` cannot answer the prompt.
  Connect once with plain `ssh host` and accept the key.
- **A host is online but has no GPUs**: the remote `nvidia-smi` is missing or
  not on the non-interactive `PATH`; GPU rows simply disappear. Check with
  `ssh host 'command -v nvidia-smi'`.
- **A disk is missing**: the probe skips pseudo-filesystems, small mounts under
  1 GiB (except `/`), and `df` failures. Check the mount in `--json`.
- **`df` hangs**: GNU `timeout` is used when present; otherwise a portable
  2-second fallback cuts it off. A process stuck in uninterruptible I/O can
  outlive signals, but the client-side probe timeout still ends the SSH
  session.
- **Clipboard fails**: install `wl-copy`, `xclip` or `xsel` on Linux; macOS uses
  `pbcopy`.
- **A host is very slow**: the heading shows `probe 1.2s`; slow hosts are paced
  to a 50% duty cycle automatically.
- **A host drops to `offline` for one refresh on a busy login node**:
  `ssh -vv` shows `Exceeded MaxStartups`, the server's limit on concurrent
  unauthenticated connections (default `10:30:100`). It is a property of the
  gateway, not of the host or its GPUs. remote-state retries a pre-auth refusal
  up to three times with a short jittered pause; watch mode then keeps the last
  good sample (shown as `stale`) and retries in 5s instead of applying the full
  30s offline backoff. `--debug` includes the raw ssh line in the error text.

## Environment

- `REMOTE_STATE_SSH_CONFIG`, `REMOTE_STATE_ROLES`, `REMOTE_STATE_SSH`
- `REMOTE_STATE_CONFIG` — local display config path
- `REMOTE_STATE_PIN` — comma-separated aliases to put first
- `REMOTE_STATE_CONNECT_TIMEOUT` (4), `REMOTE_STATE_PROBE_TIMEOUT` (10)
- `REMOTE_STATE_INTERVAL` (5, active per-host refresh),
  `REMOTE_STATE_OFFLINE_RETRY` (30, first offline backoff),
  `REMOTE_STATE_DISK_INTERVAL` (60)
- `REMOTE_STATE_LAUNCH_AGENTS` — override `~/Library/LaunchAgents` for the
  proxy and magpie channels; `REMOTE_STATE_LAUNCHCTL` — override `launchctl`
- `REMOTE_STATE_MAGPIE` — local Magpie CLI used for `agent` gateway-key
  list/create/remove (defaults to `~/.local/bin/magpie` or `PATH`)
- `NO_COLOR`

## License

MIT. See [LICENSE](LICENSE).

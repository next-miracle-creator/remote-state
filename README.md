# remote-state

A fast look (read-only by default, with explicit confirmed actions) at every
host in your `~/.ssh/config`: which GPUs have
room, which cards are idle, and where the storage is tight. One SSH round trip
per host runs a self-contained POSIX `sh` probe; parsing, ranking, layout and
colours happen locally. There is no database or private host list, and no
background process runs unless you explicitly install the opt-in `reconcile`
LaunchAgent.

```
  ▍ SHARED STORAGE  ──────────────────────────────────────────────────────────
  shared  /nas0  nfs4  16T free / 43T  63%  · 3 hosts

  ▍ GPU FLEET  ───────────────────────────────────────────────────────────────
  GPU   MODEL                     FREE  UTIL             VRAM             TEMP   PWR

▌ gpu-a  max free 47G · 2/2 idle · proxy ✓ · magpie ✓
  node-a1  96c  load 2.4
    SYS 38G 61%  DATA 110G 72%
  ────────────────────────────────────────────────────────────────────────────
  GPU0  RTX 8000               47G/48G  ░░░░░░░░░░   0%  ░░░░░░░░░░   0%   31C   12W
  GPU1  RTX 8000               47G/48G  ░░░░░░░░░░   0%  ░░░░░░░░░░   0%   30C   11W

▌ gpu-b  max free 50G · 2/8 idle · proxy ✓ · magpie ✓
  node-b1  384c  load 113.9
    SYS 555G 79%  CODE 184G 84%  DATA 669G 91%
  ────────────────────────────────────────────────────────────────────────────
  paths  CODE /home 112G free 84%  ·  DATA /data 669G free 91%
  GPU0  A100 80G               43G/80G  ██████████ 100%  ████░░░░░░  46%   84C  296W
  GPU1  A100 80G               50G/80G  ███████░░░  70%  ██████░░░░  37%   77C  294W

legend  util  ● idle <10%  ● active 10-75%  ● busy >75%   │   vram  ● roomy <80%  ● tight 80-89%  ● full ≥90%
```


`remote-state` answers availability questions, not historical monitoring:

- **Which card can take a job right now?** `--need=40G` ranks cards by free
  VRAM and readiness; `--need=4x40G` asks for four same-model cards on one
  host.
- **Can one host pool enough VRAM?** `--total=80G` splits the requirement
  across the smallest set of cards and prints the concrete plan.
- **Is this scriptable?** `--check` exits 0 when one GPU-known host meets every
  requested constraint (`--need`, `--total`, `--min-free`) together, 1 when
  none does, and 2 on errors. Hosts whose GPU probe is unknown are reported but
  never counted as a fit. `--json` carries the same facts.
- **Where is it full?** Role-grouped storage (`SYS`, `CODE`, `DATA`, shared
  network mounts) and a `paths` line for the fullest code/data mount.

## Quickstart

Start with the live panel. Press `?` for a scrollable help overlay, `Enter` on
a host to open its workspace, `Esc` to go back one page/modal (on the root page
it quits like `q`), `q` to fully quit from any page (except while typing `q`
in a text field or secret), and `Ctrl-C` to copy the smallest visible page as
plain text.

```sh
remote-state                      # live all-hosts panel
remote-state --once --need=40G    # one-shot: which cards can take 40G now
remote-state --once --total=80G   # pool 80G across cards on one host
remote-state --check --need=40G   # script: exit 0 fit, 1 no fit, 2 error
remote-state --once agent         # fleet comparison matrix across hosts
remote-state --once net           # proxy + Magpie chains per host
remote-state reconcile            # one convergence pass over installed tunnels
remote-state reconcile --install-agent --exclude=PAT
                                  # opt-in periodic Mac reconciler LaunchAgent
```

`remote-state` is an observability and guarded action console, not an
orchestrator. It has no Orca/control-plane integration, manages no worktrees or
jobs, and never reads another tool's state. Its three independent observation
layers are:

- **Resource sample** — GPU/disk/host facts from one read-only SSH probe.
- **Local gateway baseline** — whether this Mac's proxy upstream and Magpie
  endpoint answer. The `net` view always shows it; the overview and Agent board
  surface it only when it is unchecked or unhealthy, so a healthy local setup
  does not repeat on every screen.
- **Agent probe** — Magpie, tunnel/link, gateway key/provider/models and agent
  CLI detection. The top-level Agent view is a fleet matrix; press `Enter` to
  reach the operation console for model/key/Apply/harness-proxy actions.

### Reading state and freshness

- `✓` usable / ok, `!` warning or partial, `✗` failed or missing dependency.
- `?` unknown or unchecked — not yet probed, or not knowable from the probes
  (for example subscription login/quota is shown as `login ?`, never guessed).
- `–` not configured, absent or no service; `off` stopped (the end-to-end probe
  may still show the old path is usable).
- `sampled Ns ago` reports when the current sample was taken; `· stale` means
  it is older than two probe intervals. This is information only: an offline
  host shows no historical data, and a domain that did not answer this round
  (GPU, storage, processes) is shown as unknown rather than backfilled
  from an earlier sample. "No NVIDIA GPU" is only claimed when the GPU probe
  answered completely and returned an empty list.
- A LaunchAgent that keeps retrying (non-zero last exit, for example EADDRINUSE
  from an older remote sshd still holding the port) is shown as retrying /
  failed, with `last launch error`. A hint explains the orphan-listener case;
  the end-to-end probe still decides whether the existing path works.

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
optional. The probe uses GNU `timeout` when available and a portable `/proc`
bounded runner otherwise. Disk mounts are probed in parallel without stat()ing
the mountpoint first, so a slow `df` on a busy NFS mount is cut off after two
seconds instead of stalling the host's whole probe; timed-out mounts are
reported as warnings. Card and compute-process data come from one
`nvidia-smi -q -x` snapshot parsed on the remote side.

Remote host keys must already be trusted non-interactively (`BatchMode=yes`);
connect once with plain `ssh` first. See [Troubleshooting](#troubleshooting).

## Views

The top-level set is converged to five views. The old `free`/`avail` view is
the GPU view's rank mode; compatibility aliases are noted below.

- `all` (default): every host with **every GPU card as its own row**, plus the
  host's `SYS` / `CODE` / `DATA` totals.
- `gpu`: per-card rows with processes and top owner. The **GPU rank mode** ranks
  discrete cards across hosts idle-first, then by free VRAM: `--need=40G`,
  `--min-free=40G` or `--max-util=25` enable it; `free`, `avail` and the
  `free-state` binary remain compatibility aliases. Jetson shared memory is
  excluded because it is system RAM, not VRAM.
- `data`: every filtered mount with its role, size, used, free and use%.
- `net`: two independent channels per host, `proxy` and `magpie`, each drawn as
  a chain `local → remote → reach` with warnings and freshness beneath. Select
  a channel with ↑/↓, then `i`/`Enter` ensure, `s` stop, `u` uninstall.
  Aliases: `network`, `proxy`, `net-state`.
- `agent`: fleet comparison matrix `HOST MAGPIE LINK GATEWAY AGENTS WARN CHECKED`
  with the selected row expanded to full facts (narrow terminals use a compact
  card per host). `Enter` opens the host workspace on the Agent operation
  console; `a` opens it on agent, `n` on net. Checkboxes are opt-in and Apply
  touches only checked rows. Aliases: `agents`, `agent-state`.
`all` and `gpu` show the same card detail; they are sections of one report, not
an overview/detail pair.

The binary name selects a view too: `gpu-state`, `data-state`, `free-state`,
`net-state` and `agent-state` behave like
`remote-state gpu|data|free|net|agent`; `free-state` selects the GPU rank
mode.

## Who is using a card

By default up to two compact lines under each card name the largest compute
occupants (`--no-top` hides them). Processes are rolled up by container and
ranked by summed VRAM; equal-memory groups are ordered by longer runtime first
so a steady occupant stays at the top instead of flickering. This is for the
common case where a card looks occupied now but may free up later: you can see
whose container is responsible without leaving the tool.

```
  GPU1  A100 80G  ...  free 50G/80G
        top 41G  container train-vlm  ·  pid 1488643
        top 12G  container eval-batch  ·  3 procs
```

At most two groups are shown per card; a third and beyond become `+N more`.
The owner is resolved in this order, entirely without `sudo`:

1. Docker container name, when the remote user can read the Docker socket.
2. Short container id from `/proc/<pid>/cgroup`, when Docker is not readable.
3. Unix user / PID, for a non-container process.

Inside a container `ps` usually reports `root`, which is why the container name
is preferred. When Docker is unavailable the line is less specific but still
truthful — it never hides the card or changes a capacity judgment. Tiny entries
such as Xorg are ignored. The lines are on by default in
`all` and `gpu`; `--no-top` hides it, and `--procs` still prints the full process
list in the `gpu` view. It adds one `nvidia-smi` compute-apps query and, when
Docker is present, one `docker ps` per host probe; the process rows reuse the
same single `nvidia-smi -q -x` snapshot, and `--no-top`/`--no-procs` skips
Docker and those rows. The probe never writes to the host.

## Job fit

Free VRAM is the hard constraint; utilization is the soft signal for whether
the card is already contended. `--need` turns on the GPU rank mode with a fit
ranking and selects the GPU view unless another view is named.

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
is short. `--max-util` removes saturated cards from the pool. GPU rank mode
puts this table above the per-card ranking; `all`/`gpu` add `TOTAL 80G: 2×40G`
to the host heading. The split is a capacity plan, not a scheduling guarantee: it ignores
NUMA/PCIe topology and interconnect, and it does not verify that the job can
actually span those cards.

## Check mode and exits

`--check` is the scriptable form of the same predicates. It runs one snapshot,
prints a verdict unless `--quiet`, and exits:

| exit | meaning |
|------|---------|
| 0 | one GPU-known host satisfies every requested constraint |
| 1 | `--check` found no fit |
| 2 | usage or runtime error |

```sh
remote-state --check --need=40G --quiet || exit 1
remote-state --check --need=4x40G --total=160G --max-util=25
```

Constraints are ANDed on the **same** host: `--need` and `--total` together
mean one host must satisfy both, not two hosts each satisfying one. Only hosts
whose GPU probe is `ok` can produce a fit; hosts with an unknown GPU state are
summarised as `N unknown` and never counted. A host that is `ok` with an empty
GPU list is a definite "no GPU", not unknown. `--check` needs at least one of
`--need`, `--total` or `--min-free`. `--check --json` prints the normal JSON
document and uses the same exit code.

## Filtering and host order

`--filter=PAT` is a case-insensitive substring match over the alias, remote
hostname, every GPU model and every mounted path. `--exclude=PAT` hides
matching hosts and may be repeated. In watch mode, press `/` to edit the filter
live; Enter applies, Esc cancels, and an empty pattern clears it. Mount paths
are only present in views that collect disk data (`all`, `data`); `gpu` (including its rank mode)
skips `df`, so a mount-only pattern will not match there.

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
channels beneath it (proxy first, then magpie). Each channel is one chain
`local → remote → reach`: the local LaunchAgent/tunnel, the remote proxy env or
Magpie provider plus listener, and the end-to-end reachability result. The
first node reads `✓ local running · tunnel …`, the remote node
`✓ remote env :27894 · listen 127.0.0.1:27894` (or `✓ remote magpie 0.1.6776 ·
mac → tunnel · listen …`), and the last node `✓ reach ok 204 14ms`. A broken
node carries `✗`/`!` on its chain, and warning/launch notes follow beneath;
`checked HH:MM:SS (Ns ago) · stale` below each chain carries freshness. Chains
wrap at arrow boundaries on narrow terminals (no separate narrow table and no
101-column threshold), so long facts are never dropped.

```
local  proxy 127.0.0.1:7897 ✓   ·   magpie 127.0.0.1:3425 ✓ 0.1.6776

▌ gpu-a
  proxy ✓  ✓ local running · tunnel 27894→127.0.0.1:7897 → ✓ remote env :27894 · listen 127.0.0.1:27894 → ✓ reach ok 204 14ms
    checked 10:42:07 (2s ago)
  magpie ✓  ✓ local running · tunnel 34250→127.0.0.1:3425 → ✓ remote magpie 0.1.6776 · mac → tunnel · listen 127.0.0.1:34250 → ✓ reach ok 200 12ms
    checked 10:42:07 (2s ago)

▌ gpu-b
  proxy ✗  ✓ local running · tunnel 27895→127.0.0.1:7897 → ✓ remote env :27895 · listen 127.0.0.1:27895 → ✗ reach timeout
    checked 10:42:07 (2s ago)
  magpie –   off local stopped → ? remote unchecked → – reach –

▌ gpu-c
  proxy ✓   off local stopped → ✓ remote env :27896 · listen 127.0.0.1:27896 → ✓ reach ok 204 31ms
    checked 10:42:07 (2s ago)
  ! last launch error: remote port forwarding failed for listen port 27896
    hint: the remote port may still be held by an older sshd session; an end-to-end probe decides whether the old path is usable
  magpie !  ✓ local running · tunnel 34250→127.0.0.1:3425 → ! remote magpie stopped · mac missing · listen 0.0.0.0:34250 → ✓ reach ok 200 20ms
    checked 10:42:07 (2s ago)
  ! remote magpie is not running
```

`gpu-c` illustrates the distinction: its LaunchAgent is stopped (and its
last launch error may say the remote port forwarding failed), but the older
tunnel still serves the port, so `proxy_on` works and the host counts as `ok`.
When the last exit is non-zero and launchd keeps restarting the job, the local
node reads `✗ local retrying · last exit N`, and notes show both `launchd keeps
retrying` and the last launch error. Errors mentioning EADDRINUSE / address
already in use / port forwarding failed also add the hint above. This is
diagnostic only: the end-to-end probe still decides whether the old path is
usable. Warning and SSH-error notes appear beneath the affected channel; a
stopped service also shows the last meaningful line from its LaunchAgent stderr
log when one is available. The title counts `ok`, `warn`, `fail`, and any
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
   the current per-host wrapper `ssh-proxy-<alias>` plus the K1 owner helper
   it only reruns the end-to-end check and changes no files. A running service
   whose LaunchAgent still runs `ssh` directly or uses the legacy
   `ssh-<alias>` wrapper is upgraded. Interactive Ensure leaves a stopped
   LaunchAgent in front of a still-working older tunnel untouched; the opt-in
   reconciler repairs that case to durable managed state (see below).
2. Otherwise it stops a running local service first, then removes only this
   host/channel's recorded remote tunnel owner if present (K1, below). After
   the remote port releases it re-scans remote listeners. A valid existing
   tunnel port is reused when free (normally the same port after a graceful
   stop); if the plist is missing or malformed, does not use the current
   wrapper, lacks the owner helper, points at a different upstream, or its
   port is still occupied by an unrecorded listener, it picks a fresh port
   from `proxy port-base` upward that is not used by any local LaunchAgent or
   remote listener. Unknown remote sessions are never killed to free a port.
3. It installs the per-host wrapper `~/.local/bin/ssh-proxy-<alias>` (mode
   755): `#!/bin/sh` followed by `exec -a ssh-proxy-<alias> <resolved-ssh>
   "$@"`, so the process shows up as `ssh-proxy-<alias>` rather than plain
   `ssh`. A managed legacy `ssh-<alias>` wrapper is removed after migration;
   an existing unmanaged file at the current path is never overwritten (the
   action fails and asks you to move it aside). It writes the local
   LaunchAgent atomically to `~/Library/LaunchAgents/<label>.<alias>.plist`
   (label `<label>.<alias>`), with `ProgramArguments[0]` pointing at that
   wrapper and the resolved `ssh` receiving the absolute `ssh_config` path,
   `-a -x -T -S none`, `BatchMode=yes`, `ExitOnForwardFailure=yes`,
   keepalives, `StrictHostKeyChecking=accept-new`, `-R
   127.0.0.1:<port>:<upstream> <alias>` and the trailing K1 owner-helper
   command, with `KeepAlive`, `RunAtLoad`, `ProcessType=Background`,
   `ThrottleInterval=10`, and logs at
   `~/.local/state/remote-state/logs/proxy-<label>.{out,err}.log`. The log
   directory is created/forced to mode 0700 and both log files are pre-created
   mode 0600 before launchd starts (never world-readable files under `/tmp`).
   **K1 owner record:** the remote helper walks its own `/proc` ancestry to
   the owning `sshd` session process and writes
   `~/.local/state/remote-state/tunnels/<channel>-<alias>.owner` (0700 dir,
   0600 file) containing version, channel, alias, port, PID, `/proc/<pid>/stat`
   start time, boot id and UID. It never overwrites a live owner record from a
   different session, and stays alive as long as that sshd process exists.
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
   opt-in. **Consumer convergence on port change:** when the chosen tunnel
   port differs from an old local/env port, only canonical managed harness
   proxy files whose loopback HTTP proxy values reference the old port are
   rewritten to the new port (Codex `~/.codex/.env` and Claude Code
   `~/.claude/settings.json`; `agy` reads `proxy.env` dynamically and needs no
   rewrite). Custom or mixed values and custom `NO_PROXY` lists are left
   untouched. A read-only audit then reports known config files that still
   reference the old port (`~/.codex/config.toml`, Codex/Claude env files,
   VS Code Remote and local settings), and the outcome always notes that
   already-running sessions and Orca profiles using the old port need a
   refresh/reconnect (Orca's own state is never edited).
6. It waits for the tunnel and runs the real HTTPS 204 check, then returns
   fresh local and remote state. A failed verification is reported with the
   probe reason and warnings; it is not hidden behind a launchctl success code.
   If the check passes but a configuration warning remains (for example an
   exposed remote listener), the result is a yellow warning whose notice reads
   `proxy_on usable on :PORT with warning: ...` — the tunnel itself is working.

**Stop** runs `launchctl disable` and `bootout` for the service, keeps both the
plist and the remote proxy config for a later `i`/`Enter`, then runs K1 cleanup
for this host/channel's recorded owner. The cleanup script re-verifies boot id,
PID start time, UID and that the process is still `sshd` before sending only
that process `TERM` (never a bulk `pkill` and never another user's process);
stale records are removed without signalling. It checks `proxy_on` afterward.
If an older unrecorded tunnel still makes it usable, the host correctly stays
`ok` while the notice warns that the local service is stopped.

**Uninstall** stops the service, cleans this host/channel's recorded remote
owner, removes the managed proxy block and helper functions from the remote
host first (keeping the local plist if SSH fails so uninstall can be retried),
then removes the local plist and the managed wrapper(s) (current
`~/.local/bin/ssh-proxy-<alias>` and legacy `ssh-<alias>`; an unmanaged wrapper
is left alone). Unrelated shell lines and application configs stay untouched.
Stop and uninstall are refused for a host with no installed service.

**Magpie install / repair (Ensure)** never changes the proxy channel, remote
Magpie, its provider configuration or remote Magpie files:

1. If the tunnel is already usable and the local service is running with the
   current managed state, it only reruns the read-only probe and changes
   nothing. A running direct-`ssh` or owner-less service is upgraded to the
   managed wrapper `~/.local/bin/ssh-magpie-<alias>` and K1 helper; the
   reconciler also repairs stopped/legacy services to durable managed state.
2. Otherwise it stops a running local service, cleans this host/channel's
   recorded owner (K1) and re-reads remote listeners. The remote port is
   fixed policy: it is never silently changed. If the configured port is
   still held by another listener after owner cleanup, the action fails with
   instructions to stop the holder or set `magpie port <alias> <port>` in the
   local config and update the remote provider manually. It never kills
   unknown remote SSH sessions.
3. It writes the per-host wrapper `~/.local/bin/ssh-magpie-<alias>` (mode
   755) and the LaunchAgent `<magpie label>.<alias>`, forwarding
   `127.0.0.1:<port>:<magpie upstream>` (default remote port 34250), with
   `-T` (no PTY), the K1 owner-helper command, `KeepAlive`, `RunAtLoad`,
   `Background`, `ThrottleInterval=10` and logs at
   `~/.local/state/remote-state/logs/magpie-<alias>.{out,err}.log` (private
   0700 directory and 0600 files, created before launchd starts), then starts
   it with `launchctl`.
4. It waits for the remote tunnel listener and reruns the real probe. If the
   tunnel works but remote Magpie is not installed, not running, or its
   provider is not ready, the outcome is a warning; installing/starting
   remote Magpie and editing its provider remain manual steps.

**Magpie stop** disables and boots out the local LaunchAgent while keeping the
plist and wrapper, runs K1 cleanup for the recorded owner, and reports whether
the tunnel still answers. **Magpie uninstall** stops it, cleans the recorded
owner, and removes the local plist and managed wrapper; remote Magpie, provider
and files are never touched.

### Reconciler (opt-in Mac LaunchAgent)

`remote-state reconcile` is a one-shot convergence pass over hosts that
already have a proxy or Magpie LaunchAgent installed. It never installs a
first service and is not a TUI view:

- It checks the local gateway baseline first (`proxy` upstream TCP and Magpie
  `/api/hello`), skips a channel whose local gateway is down, and performs one
  combined read-only SSH probe per relevant host.
- It repairs a channel when the remote path is not usable, when a service is
  stopped but should be managed, or when a working tunnel is served by an
  old/unmanaged LaunchAgent, missing wrapper, or missing K1 owner helper.
  Magpie tunnels with a healthy link are left alone even when downstream
  remote Magpie reports a warning.
- It never acts when SSH itself fails, and respects an explicit Stop:
  LaunchAgent labels disabled in `launchctl print-disabled` are left stopped.
- Repairs use the same confirmed primitives as Ensure (stop, K1 owner cleanup,
  safe port choice, wrapper/plist rewrite, remote config, harness sync and
  audit, end-to-end verification). Failed repairs back off exponentially
  (30s to 300s, stored in `~/.local/state/remote-state/reconcile-state.json`);
  a later healthy pass clears the backoff.
- `--filter` and repeatable `--exclude` select hosts (for example
  `reconcile --exclude=PAT`). Exit code is 1 if any repair failed, otherwise 0.
- `reconcile --install-agent [--interval=SEC] [--filter=PAT] [--exclude=PAT]`
  writes `~/Library/LaunchAgents/local.remote-state.reconcile.plist` with
  `RunAtLoad`, `StartInterval` (default 60s, minimum 10s), `ProcessType
  Background`, `Nice 5`, private logs `reconcile.{out,err}.log`, and persists
  the filter/exclude and custom config paths in its arguments.
  `reconcile --uninstall-agent` disables, boots out and removes it. The agent
  is never installed unless you run `--install-agent` explicitly.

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
provider `mac`. The board is read-only and starts as a fleet comparison matrix:
wide terminals show one aligned row per host (`HOST MAGPIE LINK GATEWAY AGENTS
WARN CHECKED`), with the selected row expanding to the full fact lines below
it; narrow terminals show a compact two-line card per host. The local gateway
baseline appears only when it is unchecked or unhealthy (the `net` view always
shows it).

```
  HOST    MAGPIE     LINK     GATEWAY    AGENTS  WARN    CHECKED
▸ gpu-a   ✓ run      ✓ ok     ✓ ready    2/4     –       12s
    magpie ✓ running 0.1.6896 serve  ·  daemon ✓ active  ·  linger on
    link ✓ :34250 ok 200 12ms  ·  mac ✓  ·  2 models  ·  key ✓ set
    agents Claude ✓ mac/auto/demo-fast[1m]  ·  Pi ! CLI missing  ·  Codex –  ·  agy ✓ —  (2/4)
  gpu-b   – none     ? none   – none     0/4     –       12s
```

Columns: `MAGPIE` (run/down/daemon/PATH/none), `LINK` (tunnel reach), `GATEWAY`
(provider `mac` + key + model count), `AGENTS` detected/total, `WARN` count
(with the warning text in the expanded row or one-shot notes), and `CHECKED`
age (`!` suffix when stale). In one-shot/`--once` and copied output there is no
selection to expand, so actionable ssh-error and warning notes are appended
under the matrix.

- **magpie** — terminal Magpie installed/running/version/role, systemd user
  service state, whether the unit PATH includes `~/.local/bin`, and whether
  linger is on. `linger off` is a neutral dim fact, not a warning.
- **link** — the Magpie tunnel end-to-end `/api/hello` result, whether remote
  provider `mac` points at this host's tunnel (`http://127.0.0.1:<port>`),
  the exposed model count, and whether a gateway key is set (never the key).
- **agents** (expanded row) — the four core harnesses (Claude Code, Pi, Codex
  and `agy`, Magpie's Antigravity CLI row) always appear, even when absent,
  followed by every additional detected `magpie ls` row such as OpenCode,
  VS Code, Qoder or Raycast. Extra rows use the display name Magpie reports and the model
  column already present in `magpie ls`, so no additional per-agent CLI query
  is run. Each row shows the detected state and current model read-only, or
  `! CLI missing` / `–` when absent. Detection is not connection: `magpie ls`
  also lists harnesses that are not routed through Magpie, and the view never
  changes routes by itself.
- Missing/mismatched provider, empty model lists, stopped daemons and
  `linger off` are shown once in the fact lines; an extra warning line is
  appended only for state not visible inline (currently daemon proxy-env drift).

The local gateway baseline (`proxy` and `magpie` on this Mac) is the same
line shown by the `net` view; it is suppressed here when both are healthy so a
working setup is not repeated noise, and surfaced as soon as it is unchecked or
broken. Long fact lines and hint/legend rows wrap, and very narrow terminals
clip with `…` instead of overflowing; the legend switches to a compact form
below 120 columns.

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
memory, processes and disks) and keeps it
fresh while a resource tab is open (`r` refreshes immediately). In `all` and
`gpu` the background collector skips the focused host, and any
in-flight collector result for it is ignored while the workspace is open, so
the detailed view is never overwritten by a partial view-scoped sample.
Outside the `agent` board the workspace also fetches the host's agent facts on
demand when the `overview` or `agent` tab is shown; all five tabs therefore
work from every host-list view.

The overview is **summary-first**:

1. a four-card dashboard (`HOST`, `GPU`, `NETWORK`, `AGENT`; two columns on
   medium terminals) for the fastest possible orientation;
2. a derived readiness section `status   ready|degraded|checking|offline · …`
   (idle cards, disk alerts, proxy/magpie health, gateway, link, agents,
   `login ?`, sample age) with yellow `! note` warnings when something needs
   attention;
3. a `HOST` section with system identity/load/RAM, role storage totals, paths
   and net channel status;
4. an `AGENT` section with the one-line summary (magpie/link/gateway/agents/
   warn) and warning details when present.

The healthy local gateway baseline is omitted here (and from the Agent tab and
Agent board); it is shown when unchecked or unhealthy, and always in `net`.
There is no in-body hint line duplicating the footer: both the footer and the
`?` overlay are rendered from the same shared keymap. On the
overview `g`, `d`, `n`, `a` jump to the matching section.

Interactive remote commands (`magpie tui` and the official agent installers)
run inside a framed modal over remote-state's own screen instead of tearing
down its alternate screen. remote-state runs SSH in a local pseudo-terminal
with a remote TTY (`-t`), renders the live remote screen inside the bordered
box, forwards keys to the remote program, answers terminal queries
(foreground/background colour, cursor position, device attributes, window
size) itself, and resizes the PTY and screen on terminal resize. Inside the
modal, keys go to the remote program (so its own `q`/`Esc` work as
advertised); `Ctrl-C` copies the visible remote screen as plain text and
`Ctrl-]` closes the modal and returns to remote-state. If ssh or the remote
command exits non-zero, the final screen and error status stay displayed
until any key is pressed so the error can be read or copied. If the resource
probe is still pending the resource sections say so; an offline/error host
shows the error and still renders the Agent summary when agent data exists.

- `gpu`: that host's GPU card table and top processes (with `s` sort,
  `+`/`-` per-card need and `[`/`]` total targets).
- `data`: that host's mount table and configured layout labels.
- `net`: that host's two channel cards with the same read-only state and
  confirmed actions as the `net` view (`i`/`Enter` ensure, `s` stop,
  `u` uninstall), routed to the workspace host only.

The `agent` tab shows Magpie/link facts, gateway key state and the proxy
routing note without duplicating the per-agent summary (the table below is the
agent list). Key hints stay in the shared footer and `?` overlay, not in a
second body row. The local gateway baseline appears only when it is unchecked
or unhealthy. The four core agent rows and any extra detected `magpie ls`
harnesses
carry checkboxes, each row showing the detected CLI, the current model
(read-only) and what Apply will wire when checked (unchecked rows show
`unchecked · untouched` instead of a model preview). Unknown extra harnesses have no
automated installer: if one is not installed, Apply and the manual guide ask
you to install it yourself; when it is already detected, Apply wires it with
`magpie <display name> <model>` only if you explicitly check that row.

**Detection is not connection.** Magpie does not route every detected harness
through itself, and remote-state does not assume it does. All checkboxes start
unchecked (nothing is pre-selected based on harness name or on what other rows
show), Apply's confirmation lists only the checked rows, and the Apply worker
iterates the checked IDs directly so detected-but-unchecked rows are never
installed or wired. Any unchecked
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
- `t` opens `magpie tui` on the remote over an isolated SSH session with a
  pseudo-terminal (`-t`) inside the framed remote-TUI modal (`Ctrl-C` copies
  its screen, `Ctrl-]` returns to remote-state; its own `q` quits the TUI);
  if the daemon is not active a confirmation explains that the TUI may
  install/start the service on exit;
- `u` opens the Magpie update confirmation;
- `p` opens the harness proxy panel for this host (see below);
- `i` opens the selected core agent's official installer in the framed remote
  terminal (`claude`, `pi`, `codex`; `agy` has no automated installer) so its
  interactive prompts can be answered with the keyboard (see Apply below).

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
and a summary of writes. While it runs a spinner overlay shows the current
step and how long that step has been running (`mm:ss`, or `h:mm:ss` past an
hour), locks action keys and `Esc`; `Ctrl-X` marks the job cancelled and stops
the remote script's whole process group (later scripts are skipped, and the
report explains where the job stopped), while `Ctrl-C` copies the busy page and
`q` quits fully. The remote runner also stops its own process group on a hard
timeout or when the local SSH control channel closes (Ctrl-X, closing the
client, network loss), so installers/curl do not keep running as orphans. An
interrupted step can still leave partial files or changes because Apply is not
a remote transaction, and nothing is rolled back. Finish opens a
step-by-step report modal (`Enter`/`Esc` goes back, `q` quits fully) and
refreshes the host probe. When any step fails (including cancellation) the
report lists the failed step's error detail, a non-transactional/partial
changes note and a secret-free manual continuation guide (the commands and
`$KEY` placeholder the user can run directly after leaving the TUI); `Ctrl-C`
in that report copies the report, and `q` exits to the shell to continue
manually. Checkboxes and model picks are cleared after a job. On a failed Apply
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
   `magpie <agent> <model>` using the chosen model or default. Installers use
   the vendors' official install scripts over HTTPS only (TLS 1.2+, private
   0600 temp file, curl `--max-time 300` for the script itself) and are
   executed as published (not reviewed/pinned by remote-state), noninteractively
   during Apply (`CI=1 TERM=dumb NO_COLOR=1`, stdin `/dev/null`, no TTY):
   - **Claude Code**: `https://claude.ai/install.sh` via `bash`.
   - **Codex**: Homebrew cask on macOS when `brew` is available (noninteractive,
     proxy-aware, with `HOMEBREW_NO_AUTO_UPDATE`/`_INSTALL_CLEANUP`/`_ANALYTICS`/
     `_ENV_HINTS`); otherwise or on Homebrew failure, the official
     `https://chatgpt.com/codex/install.sh` via `sh CODEX_NON_INTERACTIVE=1`.
   - **Pi**: `https://pi.dev/install.sh` via `sh` (no npm/bun/yarn/pnpm logic
     in remote-state). The official installer itself requires Node.js 22.19.0+
     and npm; if they are missing, its interactive Node bootstrap cannot run
     without a terminal, so the noninteractive step fails with that message
     (instead of being misreported as a download failure) and the report
     offers the interactive retry below.
   - `agy` has no automated installer and is reported as a manual step.
   If an installer fails, the failure report lists the failed installers and
   offers **`i` — run the official installer interactively** in the same framed
   remote-terminal modal used by `magpie tui`: remote-state opens
   `ssh -t` in a local PTY, forwards keystrokes and renders the output, so
   prompts such as Pi's "install standalone Node.js/npm? `y`" or "Start pi now?
   `[Y/n]`" can be answered directly. The interactive wrapper uses the same
   HTTPS/proxy download fallback as Apply (TLS 1.2+, private temp file) and
   passes the terminal through both stdin and stdout; it carries no secrets.
   `Ctrl-C` copies the visible screen, `Ctrl-]` closes the modal; on return the
   host and agent state refresh, the failed installer is no longer offered, and
   the checked agents and model choices from the failed Apply are restored so
   closing the report and pressing `a` again wires the newly installed CLI.
   The Agent tab's `i` key starts the same official installer for the selected
   core agent without waiting for an Apply failure.
   Install steps have a 20-minute hard timeout enforced by the remote runner
   (whole process group terminated on timeout); `Ctrl-X` stops the same way
   and the busy overlay shows per-step elapsed time. Unchecked agents are not
   touched. When at least one checked agent is a supported proxy target that is
   not installed yet (Codex or Claude Code), the Apply confirmation also asks whether to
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
- Downloads (Magpie installer, Claude/Codex/Pi installers; curl uses `--proto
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
PgUp/PgDn and Home/End (`g`/`G`) move the host selection, highlighted with
`▸`, and the list scrolls to keep it visible; `Enter` opens its host workspace.
The `agent` matrix uses the same selection keys (the selected row expands to
full facts) and `Enter` for the workspace, with `a`/`n` jumping to its
sections. In `net`, ↑/↓ select a channel; in other views the same keys scroll.
Press `?` anywhere outside a text input for the context-sensitive help overlay;
modals and help scroll with ↑/↓, PgUp/PgDn, Space and Home/End while their
pinned footer keeps the actions visible. The mouse wheel scrolls the topmost
visible layer (the active modal/help when one is open, otherwise the page
behind it). Live notices take the legend row above the footer hints for their
short lifetime, so they never clip and the body keeps its height. `q` fully
quits from any page (except
while q is literal input in the filter box, an editable form field, or
gateway key name/secret; `?` is likewise literal in those inputs). `Esc` goes
back one page/modal: it closes help or the top modal, returns from a workshop
tab to the host list, and quits from the root page when there is nowhere left
to go back to (like `q`).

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
- `Ctrl-X`: while an agent job is busy, cancel it; the remote runner stops the
  script's process group and later scripts are skipped.
- `Ctrl-C`: copy the smallest visible page as plain text, excluding offline
  hosts and stripping the screen-only `▸` marker. That means the topmost
  modal/help when one is open (proxy panel, confirmations, agent report/busy,
  model picker, gateway key menu, embedded remote terminal), or
  the active workspace tab, or the current top-level view. Modal copy includes
  the title and body (not key-hint footers); secrets stay masked/redacted
  exactly as drawn. It never quits or cancels an operation. The footer briefly
  shows `copied N lines`.
- `s`: toggle per-host card order by name or free VRAM (not in GPU rank mode).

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

- While you are interacting, GPU viewers (`all`, `gpu`, including its rank mode) probe
  each host every `--watch=SEC` (default 5s). After 90s without a key or scroll
  the interval becomes 3× (capped at 30s); the next input returns to the fast
  cadence. `r` refreshes everything immediately.
- The disk-only `data` view refreshes on `--disk-interval=SEC` (default 60s,
  never faster than `--watch`), because filesystem usage does not need
  GPU-rate polling.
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
      "probe_complete": true,
      "probe_warnings": [],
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

Each GPU also carries `free_mib` (hardware; null on shared-memory Jetsons),
`avail_mib` (the same free figure), and `headroom` (`idle` / `warm` / `busy` /
`unknown`).

Each online host summarises `gpu_count`, `max_free_mib`, `pool_free_mib` and
`idle_gpus`. `probe_ms` is the end-to-end SSH probe time. `probe_complete` is
false when the host answered (`H` record) but a timeout or dropped session cut
the sample short; `probe_warnings` lists non-fatal issues such as a
timed-out mount, a slow `nvidia-smi`, or partial data. An online host with
partial data keeps whatever records arrived. Offline hosts have zero/null
availability fields. The `probe` object carries per-domain structured state
(`system`, `gpu`, `processes`, `storage`, each with its own status) and
warnings; summary GPU counts include only hosts whose GPU domain is known.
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
  GPU   MODEL       FREE  UTIL             VRAM             TEMP   PWR
  GPU1  A100 80G  40G/80G  ██████████ 100%  ████░░░░░░  46%   67C  316W
```

The columns are ordered by what the tool answers. Capacity comes before
activity: the first thing after the card identity is how much a new job can
use.

- `FREE`: VRAM still available on that card, right-aligned and bold. This is
  the figure the `free`/`--need` ranking uses.
- `UTIL`: percent of time the GPU was busy. The bar's filled cells use the
  activity colour (green idle, yellow warm, red busy).
- `VRAM`: fraction of that card's memory in use. Memory has its own scale
  (green while there is room, yellow at 80–89%, red at 90% or above) so a busy card
  with free memory shows a red activity bar next to a green memory bar.
- `TEMP`, `PWR`: temperature and power draw.

The `all` and `gpu` rows carry no state word. A second footer line explains the
colour ranges instead, so the information stays in the table header and rows:

```
legend  util  ● idle <10%  ● active 10-75%  ● busy >75%   │   vram  ● roomy <80%  ● tight 80-89%  ● full ≥90%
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
you act through or read across (`▌` gutters, the header, table headings).
Green, yellow and red are reserved for thresholds only.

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
into a host's local `data` total. The `data` view lists every local mount per
host and the shared exports once above them. Disk stats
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
already using those ports. The explicit `t` and interactive-install handoffs
to `magpie tui` / agent installers are the only exceptions: they request a
remote TTY for the interactive tool inside the framed local pseudo-terminal
modal while keeping the same forwarding-isolation options.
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
(`nvidia-smi`, `/proc`, `docker ps`) and Docker access is optional. The `net`
channel inspection reads local LaunchAgent files and `launchctl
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
and its `~/.local/bin/ssh-proxy-<alias>` (proxy) or
`~/.local/bin/ssh-magpie-<alias>` (magpie) wrapper, removing a managed legacy
`ssh-<alias>` proxy wrapper, writing/cleaning the marked managed blocks in the
remote proxy env file and `.bashrc` for the proxy channel only, K1 owner-record
cleanup that only signals a re-verified recorded sshd owner of this
host/channel, harness proxy sync, and local launchd changes for Magpie), and
the `agent` Apply /
Update actions (installing/updating Magpie and its daemon unit, adding or
updating Magpie provider `mac` and its models, installing a checked agent CLI
through its official installer script (Codex may use Homebrew cask on macOS),
and wiring a checked agent
through `magpie <agent> <model>`). Gateway key creation and removal happen on
this Mac through `magpie gateway-key add`/`remove`; the secret is sent to the
remote over SSH stdin only and never appears in argv, logs, reports or config.
Proxy/Magpie LaunchAgent logs live in a private 0700 directory with 0600 files
under `~/.local/state/remote-state/logs`. Installer downloads are HTTPS-only
with TLS 1.2+ and private temp files, but vendor installer scripts are run as
published (not reviewed or pinned). Actions are not cross-host transactions:
partial failures are reported explicitly and nothing is rolled back; retry the
idempotent action or use the manual guide. Nothing uses `sudo`. Actions use
the same isolated `BatchMode` SSH options, never kill unrelated remote
sessions (only the remote runner's own script process group is stopped on
Ctrl-X, timeout or control-channel loss, and K1 cleanup signals only the
recorded, re-verified sshd session of this host/channel), never modify
unrelated application configs (only Magpie's own provider/agent wiring via its
CLI and canonical managed harness proxy values described above), and never run
without an explicit confirmation. One-shot and JSON views never perform
actions; `reconcile` and its opt-in LaunchAgent are the explicit non-TUI
exception.
There is no site-specific host, path, alias or user in the source; use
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
accounting and `du` scans. They add state or remote writes without helping the
"what can run now?" decision.

## Scope

This is primarily an availability and analysis tool, not an admin or
compliance dashboard. It reports aggregate card and disk state and does not
manage jobs, containers or users. The only mutating paths are the explicit,
confirmed interactive `net` and `agent` actions described above, plus the
explicit `reconcile` command / opt-in LaunchAgent.

## Source layout

- `src/main.rs` — thin binary entry that installs the default extension and
  calls the library entry point.
- `src/lib.rs` — public library exports and `main(extension)`.
- `src/app.rs` — CLI entry, TUI loop, filter prompt, per-host scheduler,
  workspace, modals, `--check`, clipboard.
- `src/ext.rs` — the downstream `Extension` trait, typed `ExtData` payloads,
  `ExtTuiRequest`, and the process-wide extension registry.
- `src/probe.rs` — `ssh` invocation, the embedded POSIX `sh` probe, record
  parser, control-character sanitization.
- `src/model.rs` — data model, role classification, host order/filter, fit and
  total-pool math.
- `src/render.rs` — one styled layout used by both the TUI and plain output;
  width, wrapping and colour thresholds live here.
- `src/cli.rs`, `src/hosts.rs`, `src/json.rs` — flags, ssh_config discovery,
  machine-readable output.
- `src/local.rs`, `src/proxy.rs`, `src/magpie.rs`, `src/net.rs` — local
  display/proxy/magpie config, LaunchAgent discovery, proxy and Magpie probes,
  local gateway checks, and health classification.
- `src/proxy_ops.rs` — confirmed `net` actions for both channels: planning,
  port choice, plist generation, launchctl lifecycle and managed wrappers
  (plus managed remote proxy blocks for the proxy channel).
- `src/agent.rs`, `src/agent_ui.rs`, `src/agent_ops.rs` — agent/Magpie probe
  and models, board/workspace layouts, and confirmed Apply/Update/TUI
  operations with proxy-first scripts and stdin-only gateway key transport.
- `src/reconcile.rs` — one-shot convergence pass and opt-in Mac LaunchAgent
  management over installed proxy/Magpie services.
- `src/tunnel_owner.rs` — remote K1 owner record and verified cleanup helper
  shared by proxy/Magpie operations and reconcile.
- `src/embedded_tui.rs` — framed local-PTY remote terminal used by `magpie
  tui` and the interactive agent-installer retry.
- `src/keys.rs`, `src/status.rs` — shared keymap/help content and host
  readiness/age/freshness helpers used by the renderer and TUI.
- `tests/cli.rs` — end-to-end tests with a fake `ssh` and fake LaunchAgents.
- `docs/EXTENSIONS.md` — guide to building a downstream crate on the public
  library interface.

## Extending remote-state

The binary is a thin wrapper around the reusable `remote_state` library. A
downstream crate can depend on it, implement `remote_state::ext::Extension`,
and call `remote_state::main(&MY_EXTENSION)` to add site-specific probe
facts, custom views, columns, JSON fields or interactive workspace flows
without forking the generic core. See [docs/EXTENSIONS.md](docs/EXTENSIONS.md)
for the hook groups, `ExtData` state model and a minimal crate example.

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
  `ssh host 'command -v nvidia-smi'`. If the probe was cut short or
  `nvidia-smi -q -x` timed out, the card says `GPU probe incomplete` and shows
  the warning instead of claiming there is no GPU.
- **A disk is missing**: the probe skips pseudo-filesystems, small mounts under
  1 GiB (except `/`), and `df` failures. A timed-out mount is omitted with an
  `! disk: /mount probe timed out` warning while the host stays online. Check
  `probe_warnings` in `--json`.
- **`df` hangs**: mountpoints are never stat()ed before the bounded `df` (a
  plain `[ -d /nas0 ]` itself blocks on a dead NFS server). Mounts are probed
  in parallel, each with a two-second bound; a process stuck in uninterruptible
  I/O can outlive signals, but the runner does not wait for it, and the
  client-side probe timeout still ends the SSH session if the script stalls
  before its completion sentinel.
- **A host is running but the probe is partial**: after the first `H` record
  the client treats output progress as liveness (resetting its idle timeout)
  and keeps partial records on timeout or a dropped session. The host stays
  `online`, `probe_complete` is false, and `probe_warnings` explains what is
  missing. A host that never emits `H` is still reported offline.
- **Clipboard fails**: install `wl-copy`, `xclip` or `xsel` on Linux; macOS uses
  `pbcopy`.
- **A host is very slow**: the heading shows `probe 1.2s`; slow hosts are paced
  to a 50% duty cycle automatically. Cards and processes come from one
  `nvidia-smi -q -x` snapshot instead of two CSV queries, and disk/docker work
  overlaps with it.
- **A host drops to `offline` for one refresh on a busy login node**:
  `ssh -vv` shows `Exceeded MaxStartups`, the server's limit on concurrent
  unauthenticated connections (default `10:30:100`), or a `banner exchange`
  timeout. It is a property of the gateway, not of the host or its GPUs.
  remote-state retries these pre-auth refusals up to three times (four
  attempts) with a short jittered pause; watch mode then keeps the last good
  sample (shown as `stale`) and retries in 5s instead of applying the full 30s
  offline backoff. `--debug` includes the raw ssh line in the error text.

## Environment

- `REMOTE_STATE_SSH_CONFIG`, `REMOTE_STATE_ROLES`, `REMOTE_STATE_SSH`
- `REMOTE_STATE_CONFIG` — local display config path
- `REMOTE_STATE_PIN` — comma-separated aliases to put first
- `REMOTE_STATE_CONNECT_TIMEOUT` (4), `REMOTE_STATE_PROBE_TIMEOUT` (10; the
  no-output/idle deadline before the host has started answering, with a small
  grace once output is flowing)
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

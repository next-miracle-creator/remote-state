# remote-state

A fast, read-only look at every host in your `~/.ssh/config`: which GPUs have
room, which cards are idle, and where the storage is tight. One SSH round trip
per host runs a self-contained POSIX `sh` probe; parsing, ranking, layout and
colours happen locally. There is no agent, daemon, database or private host
list.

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
- `reserve`: detailed reservation analysis for hosts configured with an `hpc`
  backend — rules, a per-card NOW vs BOOKABLE table, live owners, current
  bookings, and a copy-ready command for the configured window. Alias:
  `reservation`.
- `when`: scan several future reservation windows (default: +30m, then every
  2h for a day, 4h long) and report the **earliest** one that can take the
  requested job, with a per-window table explaining every miss. Aliases:
  `plan`, `next`.

`all` and `gpu` show the same card detail; they are sections of one report, not
an overview/detail pair.

The binary name selects a view too: `gpu-state`, `data-state`, `free-state`,
`reserve-state` and `when-state` behave like
`remote-state gpu|data|free|reserve|when`.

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
to the host heading. The split is a plan, not a reservation: it ignores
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
```

`pin` sets the default order when `--pin` / `REMOTE_STATE_PIN` is absent. A
`layout` labels the paths that matter on one host: the `all` view prints each
path with its free space, and the `data` view adds the labels below that host's
mount rows. A path resolves to its containing mount, so `/datasets/train`
reports the free space of `/datasets`. A tight `CODE` or `DATA` mount that is
not already covered by a configured path is still reported. Unknown directives
are ignored, so an older binary can read a newer file.

## Reservation backends

Some clusters do not let you use a GPU merely because it is idle: you must hold
a reservation for a time window. On those hosts the **bookable** figure is the
truth, and hardware-free VRAM is misleading — a card can show 80G free and 0G
available because somebody else already booked it.

Opt in per host, in the local config:

```text
reservation gpu-a hpc window=+1h/4h
```

The probe then runs only read-only queries on that host: `hpc info`,
`hpc status`, `hpc list --all --active`, and — when a window is configured —
`hpc avail --start +1h --duration 4h`. A host without the directive is never
queried, even if an unrelated `hpc` binary exists there.

`remote-state reserve gpu-a` prints the rules, the two memory figures side by
side, the live owner, and every active/upcoming booking:

```text
gpu-a  node-a1  8c  load 3.10
  reservation  user alice  ·  window +1h/4h · 12-13 22:00→12-14 02:00
  rules  reservation required on GPU 1-7 · no reservation needed on GPU 0 ·
         ≤2 GPUs without an auth code · min 40G per reservation on GPU 2-7 ·
         max 40G per reservation on GPU 1 · below 50% util for 60m may be
         reclaimed · 15m grace after a booking ends
  GPU MODEL          NOW (hardware)             BOOKABLE (window)        STATUS
  0   A800 80G       0G used 80G free     0%    80G / 80G                no reservation needed
  1   A100 80G      40G used 41G free    55%    48G / 80G res 32G        bookable (min 40G)
  3   A100 80G       0G used 80G free     0%     0G / 80G res 80G        window full
  GPU1 top 15G  container train-vlm  ·  pid 1488643
  other bookings
      GPU3 80G 12-13 14:30→12-14 14:00 active  bob  preprocessing
  analysis  bookable: GPU0 80G · GPU1 48G
  analysis  suggested (read-only; not executed): hpc reserve --gpu 1 --mem 40 \
            --start +1h --duration 4h --reason '<why>'
  next  booking grants permission, not a process. After booking, run your job
        with --gpus device=<index>.
```

`NOW` comes from the daemon's live sample; `BOOKABLE` is for the configured
window, with the already-reserved peak beside it. `res 32G` next to `48G / 80G`
means 32G is already spoken for and 48G remains.

The same figures feed the rest of the tool: on a backend host, `--need`,
`--total`, `--check`, the `free` ranking and the watch highlight use usable
memory — the smaller of bookable and physically free VRAM — and honor each
card's minimum/maximum reservation size. Taking the minimum matters because
`available_gb` is a booking limit: a no-reservation card can report its whole
capacity while another process already occupies part of it. A card whose
hardware is empty but whose window is fully reserved is not a candidate. On
hosts without a backend, everything still uses hardware-free VRAM. Future
windows use `available_gb` alone because live usage there is unknown.

The suggested `hpc reserve` line is **printed, never executed**. remote-state
only ever runs the read-only query commands; it never books, cancels, writes to
the host, or needs `sudo`. Copy the line and run it yourself when you mean it.
`--need` suggestions respect the card floor: asking for 24G on a card whose
minimum reservation is 40G reports that mismatch instead of proposing an
invalid booking.

### When can I start?

Editing `window=+1h/4h` for every guess is tedious. `remote-state when HOST`
generates a series of future windows and asks the backend about all of them in
one SSH session. The defaults start at +30m, step every 2h out to 24h, and are
4h long. Override them with `--from=+30m`, `--step=2h`, `--duration=4h` and
`--horizon=24h`; at most 48 windows are generated.

With `--need` or `--total`, it reports the earliest window whose legally
bookable VRAM can take the job, and prints a copy-ready booking line:

```text
$ remote-state when --need=40G gpu-a
gpu-a  node-a1  8c  load 3.10  GPU max free 80G · 1/2 idle
  when  12 windows +30m…+22h30m · need 40G
  earliest  +2h30m · 12-13 23:30 → 12-14 03:30 · fits GPU3
  booking   hpc reserve --gpu 3 --mem 40 --start +2h30m --duration 4h --reason '<why>'
  note      printed only; remote commands are never executed
  #   window    start → end                result
  1   +30m      12-13 21:30 → 12-14 01:30  GPU4 25G < floor 40G
  2*  +2h30m    12-13 23:30 → 12-14 03:30  fits GPU3
  3   +4h30m    12-14 01:30 → 12-14 05:30  fits GPU3 + GPU5
```

Each result explains the blocker: below a card's reservation floor, outside its
min/max reservation size, too few legal cards for a multi-card job, or simply
full. A window that needs no booking is reported as "run directly on GPU…".
`when` is always one-shot; watch refresh is disabled so dozens of future windows
are not re-queried every few seconds.

## Interactive watch

Watch is the default on a terminal; `--once` prints one snapshot and `--json`
emits one machine-readable snapshot. Arrow keys, PgUp/PgDn, `g`/`G`, `j`/`k`
and the mouse wheel scroll; `q`/Esc quits.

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
  stripped when the view is copied with `Ctrl-C`.
- `r`: probe every host immediately and return to the fast cadence.
- `Ctrl-C`: copy the current view as plain text, excluding offline hosts. The
  footer briefly shows `copied N lines`.
- `s`: toggle per-host card order by name or free VRAM (not in the free view).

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

- While you are interacting, each host is probed every `--watch=SEC` (default
  5s). After 90s without a key or scroll the interval becomes 3× (capped at
  30s); the next input returns to the fast cadence. `r` refreshes everything
  immediately.
- Offline hosts back off exponentially: 30s, 60s, 2m, 4m, then 5m. A success
  resets the backoff.
- A host whose probe takes longer than the interval is spaced to at most a
  50% duty cycle, and at most 6 probes run concurrently. Startup probes are
  staggered over ~1.2s.
- Disk stats are cached for 60s per host (`REMOTE_STATE_DISK_INTERVAL`).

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
    "max_free_mib": 49145,
    "max_bookable_mib": 49145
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
      "max_bookable_mib": 49145,
      "pool_bookable_mib": 49145,
      "reservation": null,
      "idle_gpus": 1,
      "gpus": [
        {
          "index": 0,
          "name": "NVIDIA RTX 8000",
          "free_mib": 49145,
          "avail_mib": 49145,
          "bookable_mib": null,
          "bookable_now_mib": null,
          "reserved_mib": 0,
          "capacity_mib": 0,
          "needs_reservation": false,
          "min_reserve_mib": 0,
          "max_reserve_mib": 0,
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
`avail_mib` (what a new job may take: `bookable_mib` when a reservation backend
answered, else `free_mib`), and `headroom` (`idle` / `warm` / `busy` /
`unknown`). Backend fields are `bookable_mib` for the configured window,
`bookable_now_mib` for the whole horizon, `reserved_mib`, `capacity_mib`,
`needs_reservation`, `min_reserve_mib` and `max_reserve_mib`.

Each online host summarises `gpu_count`, `max_free_mib` and `pool_free_mib`
(hardware), `max_bookable_mib` and `pool_bookable_mib` (what `--total` pools),
and `idle_gpus`. `probe_ms` is the end-to-end SSH probe time. Offline hosts have
zero/null availability fields. A backend host also has a `reservation` object
with `user`, `window`, `window_start`, `window_end`, `rules` (required/free GPU
lists, auth threshold, reservation size range, low-util reclaim rule, grace
period), `bookings` (every active/upcoming record, each with a `mine` flag) and
`windows` (every queried future window with its own per-GPU `available_gb` and
`needs_reservation`, so a planner can reproduce the `when` ranking).
Each `procs` entry carries `pid`, `user`, `mem_mib`, `cmd`, the card index in
`gpu`, and the Docker `container` / `container_id` when they could be resolved
(`"-"` otherwise).

## GPU display and colours

On a wide terminal every host renders as a small table with one column header
and one row per card:

```
  GPU   MODEL       FREE  BOOK  UTIL             VRAM             TEMP   PWR
  GPU1  A100 80G  40G/80G  24G  ██████████ 100%  ████░░░░░░  46%   67C  316W
```

The columns are ordered by what the tool answers. Capacity comes before
activity: the first thing after the card identity is how much a new job can
use.

- `FREE`: VRAM still available on that card, right-aligned and bold. In the
  `free`/`--need` ranking this is the figure the ranking uses: bookable VRAM on
  a reservation-backend host, hardware-free VRAM elsewhere.
- `BOOK`: usable bookable VRAM on reservation-backend hosts, shown only when
  it differs from hardware-free VRAM. It is already capped by physically free
  memory, so `FREE 50G` beside `BOOK 40G` means only 40G of that 50G can
  actually be booked. When it differs, `BOOK` is the figure that matters and
  `FREE` drops back to body weight.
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
  `FREE` figure (or `BOOK` when it is the true usable figure), and the
  `need`/`free cards` headings.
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
you act through or read across (`▌` gutters, the header, the reserve table
headers). Green, yellow and red are reserved for thresholds only.

Status colour is applied only to thresholds, never to all text in a row: the
disk amount stays body text while its percentage turns yellow/red. A container
name therefore never outranks the capacity number, and every colour cue still
has a number or word beside it, so the display survives `NO_COLOR` and
colour-vision differences.

Empty bar cells are faint, numeric columns are right-aligned, and the header,
host gutter (`▌`), rules and disk divider use a single cyan accent so
structural chrome stays distinct from green/yellow/red status data. Narrow
terminals fall back to the older inline `util`/`vram` labels and show usable
VRAM in the inline `free` field (there is no room for a separate BOOK column);
below 70 columns temperature and power are dropped before anything is clipped.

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

Every `ssh` call is `BatchMode=yes`, no agent/X11/TTY/keyboard-interactive,
and `ClearAllForwardings=yes`, so `LocalForward`/`RemoteForward` rules are
never activated and cannot collide with sessions already using those ports.
One-shot probes also pass `ControlMaster=no ControlPath=none`, so they never
reuse a multiplexed session you already have open. Watch mode uses its own
private ControlMaster socket directory under `/tmp/rs-<pid>` (mode 0700) and
exits the masters on quit.

Text received from a host (hostname, GPU model, mount, process name, SSH error)
is stripped of control characters before rendering or copying, so a remote
machine cannot inject terminal escape sequences. Host aliases that look like
ssh options (leading `-`) are ignored.

The tool has no telemetry and makes no network access beyond the `ssh`
commands it runs. It does not write to remote hosts, register jobs, or inspect
quotas. Process/container attribution uses reads only (`nvidia-smi`, `/proc`,
`docker ps`) and Docker access is optional. A reservation backend is opt-in per
host in the local config; its probe only runs the read-only query subcommands
(`hpc info`, `hpc status`, `hpc list`, `hpc avail`). remote-state never invokes
`hpc reserve` or `hpc cancel`, even though the `reserve` view prints a suggested
command — that line is for you to copy, not for the tool to execute.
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
accounting and `du` scans. They add state or remote writes without helping the
"what can run now?" decision.

## Scope

This is a read-only availability tool, not an admin or compliance dashboard.
It reports aggregate card and disk state; it does not manage jobs, containers
or users.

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
- `tests/cli.rs` — end-to-end tests with a fake `ssh`.

## Development

```sh
make            # cargo build --release
make test
make check      # fmt --check, tests, clippy -D warnings
make install    # ~/.local/bin plus the three view symlinks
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
- `REMOTE_STATE_PIN` — comma-separated aliases to put first
- `REMOTE_STATE_CONNECT_TIMEOUT` (4), `REMOTE_STATE_PROBE_TIMEOUT` (10)
- `REMOTE_STATE_INTERVAL` (5, active per-host refresh),
  `REMOTE_STATE_OFFLINE_RETRY` (30, first offline backoff),
  `REMOTE_STATE_DISK_INTERVAL` (60)
- `NO_COLOR`

## License

MIT. See [LICENSE](LICENSE).

# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [2.8.0] - 2026-12-14

### Changed

- Readability pass on the dense views. On wide terminals each host is now a
  small table with a column header (`GPU MODEL FREE [BOOK] UTIL VRAM TEMP PWR`);
  card rows drop the repeated `util`/`vram` labels, numeric columns are
  right-aligned, and the model column has a fixed width so values line up
  across models. Narrow terminals keep the inline-label fallback.
- The hierarchy is answer-first. Host alias, host `max free`, per-card `FREE`
  (or `BOOK` when a reservation makes it the true usable figure) and fit
  headings are bold. Model names, percentages, process owners and disk amounts
  stay at body weight. Peripheral metadata (`top`/`container`/`pid` words,
  hostname, cores, load, fstype, configured path labels, units) is dim.
  Container names are no longer bold: the "who" line must not outrank the
  capacity answer.
- Card and host rows are reordered to match that hierarchy: `FREE`/`BOOK` come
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
  reserved for structural accents (`▌` gutters, column headers, reserve table
  headers), and green/yellow/red are thresholds only.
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
- The free/`--need` ranking now displays the same `FREE` figure it ranks by:
  bookable VRAM on a reservation-backend host, hardware-free VRAM elsewhere.
  Previously a card could show `54G/80G` yet rank as unusable because its
  bookable figure was 0G.
- Idle counts in the title and host heading exclude `full` cards, so "2/8 idle"
  matches the cards that can actually take new work.
- Narrow (<92 column) card rows show usable VRAM in their inline `free` field;
  there is no BOOK column at that width.
- Usable VRAM is now `min(bookable, physically free)`. A no-reservation card
  can report its whole capacity as bookable while another process already uses
  part of it; the old code let `--need`/`--total`/`--check` count memory that
  was not actually free. A future window (where live usage is unknown) still
  uses `available_gb` alone.

## [2.7.0] - 2026-12-13

### Added

- New `when` view (`when-state`, `remote-state when HOST`) for multi-window
  reservation planning. It generates future windows from
  `--from`/`--step`/`--duration`/`--horizon` (defaults: +30m, 2h apart, 4h
  long, one day ahead, 48 windows at most), queries all of them in one SSH
  session, and reports the earliest window whose legally bookable VRAM covers
  `--need` or `--total`. A per-window table explains every miss (below the
  reservation floor, outside min/max, too few legal cards, or full), and the
  earliest fit comes with a copy-ready `hpc reserve` line that is printed, never
  executed. `when` is always one-shot so it does not re-query dozens of windows
  on every watch refresh.
- `hpc avail` is now queried once per generated window in the same probe; the
  existing single-window views keep using the first/configured window.
- JSON `reservation.windows` lists every queried window with its start, end and
  per-GPU `available_gb` / `needs_reservation` / reserved peak.
- Duration parsing for `--from/--step/--duration/--horizon`: `30m`, `4h`,
  `1h30m`, `2d`; `--from` additionally requires a leading `+`.

### Changed

- `make install` also creates a `when-state` symlink.

## [2.6.0] - 2026-12-13

### Added

- Reservation-backend integration, driven entirely by a local config line:
  `reservation gpu-a hpc window=+1h/4h`. The probe then runs read-only
  `hpc info`, `hpc status`, `hpc list --all --active` and (with a window)
  `hpc avail` on that host. Hosts without the directive are never queried.
- Bookable VRAM is now a first-class card figure. On a backend host a card can
  be empty on hardware yet fully reserved; `--need`, `--total`, `--check`, the
  `free` ranking and the watch highlight all use bookable memory there, and
  respect per-card minimum/maximum reservation sizes. Hardware-free VRAM is
  still shown, and is what is used on hosts without a backend.
- New `reserve` view (`reserve-state`, `remote-state reserve HOST`) prints the
  daemon rules, a per-card NOW vs BOOKABLE table, the largest live owner, all
  active/upcoming bookings, and a copy-ready `hpc reserve` command for the
  configured window. The command is printed only; this tool never books,
  cancels or writes anything remotely.
- JSON gained per-GPU `avail_mib`, `bookable_mib`, `bookable_now_mib`,
  `reserved_mib`, `capacity_mib`, `needs_reservation`, `min_reserve_mib`,
  `max_reserve_mib`; per-host `max_bookable_mib`, `pool_bookable_mib` and a
  `reservation` object with rules and bookings; summary `max_bookable_mib`.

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

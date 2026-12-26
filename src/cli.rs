// Command line and environment handling.

use std::env;
use std::path::PathBuf;

use crate::ext::ExtData;
use crate::hosts::home_dir;
use crate::local::LocalConfig;
use crate::magpie::LocalGateways;
use crate::model::{Need, View};
use crate::reconcile::DEFAULT_INTERVAL_SECS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub prog: String,
    pub view: View,
    pub once: bool,
    pub watch: bool,
    pub json: bool,
    pub show_all: bool,
    pub procs: bool,
    /// Show the largest process/container under each card.
    pub top: bool,
    pub show_ram: bool,
    pub sort_free: bool,
    /// GPU view ranks individual cards by free VRAM instead of showing host
    /// cards (the `free`/`avail` command alias and implicit `--need` mode).
    pub free_rank: bool,
    /// Free-VRAM threshold for free-rank mode, in MiB.
    pub min_free_mib: i64,
    /// Job requirement; when set, the GPU view becomes a fit ranking.
    pub need: Option<Need>,
    /// Total free VRAM needed on one host, split across its cards.
    pub total_mib: i64,
    /// Optional utilization ceiling for a card to count as fitting.
    pub max_util: Option<i64>,
    /// Multi-card jobs default to cards of the same model on one host.
    pub same_model: bool,
    /// Case-insensitive substring filter over alias, hostname, GPU model and
    /// mount path. `None` means every host.
    pub filter: Option<String>,
    /// Patterns that hide a host even when it matches `filter`.
    pub exclude: Vec<String>,
    /// Aliases that sort first, in the order given.
    pub pin: Vec<String>,
    /// Script-friendly fit check: print a verdict and exit 0 (fit) or 1 (no fit).
    pub check: bool,
    /// Suppress the plain-output header and the `--check` verdict line.
    pub quiet: bool,
    /// ssh executable (for wrappers and tests).
    pub ssh: String,
    pub debug: bool,
    pub color: ColorMode,
    pub width: Option<u16>,
    pub connect_timeout: u64,
    pub probe_timeout: u64,
    pub interval: u64,
    pub offline_retry: u64,
    pub disk_interval: u64,
    pub ssh_config: PathBuf,
    pub roles_file: PathBuf,
    /// Optional display preferences: pin order and per-host path labels.
    pub config_file: PathBuf,
    /// Parsed contents of `config_file`.
    pub local: LocalConfig,
    /// Last local gateway check (runtime state, not read from the config file).
    pub net_gateways: LocalGateways,
    pub hosts: Vec<String>,
    pub explicit_hosts: bool,
    /// `reconcile` mode: one convergence pass (or install/uninstall its
    /// LaunchAgent). Never a TUI view.
    pub reconcile: bool,
    pub reconcile_install: bool,
    pub reconcile_uninstall: bool,
    /// LaunchAgent StartInterval and persisted `--interval` for reconcile.
    pub reconcile_interval: u64,
    /// Extension-owned configuration payload.
    pub ext: ExtData,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            prog: "remote-state".into(),
            view: View::All,
            once: false,
            watch: false,
            json: false,
            show_all: false,
            procs: false,
            top: true,
            show_ram: false,
            sort_free: false,
            free_rank: false,
            min_free_mib: 0,
            need: None,
            total_mib: 0,
            max_util: None,
            same_model: true,
            filter: None,
            exclude: Vec::new(),
            pin: Vec::new(),
            check: false,
            quiet: false,
            ssh: "ssh".into(),
            debug: false,
            color: ColorMode::Auto,
            width: None,
            connect_timeout: 4,
            probe_timeout: 10,
            interval: 5,
            offline_retry: 30,
            disk_interval: 60,
            ssh_config: home_dir().join(".ssh/config"),
            roles_file: home_dir().join(".config/remote-state/roles"),
            config_file: home_dir().join(".config/remote-state/config"),
            local: LocalConfig::default(),
            net_gateways: LocalGateways::default(),
            hosts: Vec::new(),
            explicit_hosts: false,
            reconcile: false,
            reconcile_install: false,
            reconcile_uninstall: false,
            reconcile_interval: DEFAULT_INTERVAL_SECS,
            ext: ExtData::default(),
        }
    }
}

impl Config {
    /// Base per-host probe cadence for the active view. GPU-bearing views keep
    /// the interactive `interval`; the disk-only `data` view refreshes at
    /// `disk_interval` because filesystem usage changes slowly and probing
    /// faster would only reconnect for a host header with no new disk data.
    pub fn probe_interval_secs(&self) -> u64 {
        let base = self.interval.max(1);
        match self.view {
            View::Data => base.max(self.disk_interval.max(1)),
            _ => base,
        }
    }
}

impl Config {
    pub fn parse() -> Result<Config, String> {
        Self::parse_from(env::args().collect())
    }

    /// Same as `parse`, but takes the argument vector explicitly so the flag
    /// handling can be tested without touching the process environment.
    pub fn parse_from(argv: Vec<String>) -> Result<Config, String> {
        let mut cfg = Config::default();
        let mut view_explicit = false;
        let mut pin_explicit = false;
        cfg.prog = argv
            .first()
            .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
            .unwrap_or_else(|| "remote-state".into());
        match cfg.prog.as_str() {
            "gpu-state" => {
                cfg.view = View::Gpu;
                view_explicit = true;
            }
            "data-state" => {
                cfg.view = View::Data;
                view_explicit = true;
            }
            "free-state" => {
                cfg.view = View::Gpu;
                cfg.free_rank = true;
                view_explicit = true;
            }
            "net-state" => {
                cfg.view = View::Net;
                view_explicit = true;
            }
            "agent-state" => {
                cfg.view = View::Agent;
                view_explicit = true;
            }
            _ => {}
        }
        crate::ext::get().parse_prog(&cfg.prog.clone(), &mut cfg, &mut view_explicit);

        if let Ok(v) =
            env::var("REMOTE_STATE_SSH_CONFIG").or_else(|_| env::var("GPU_STATE_SSH_CONFIG"))
        {
            cfg.ssh_config = PathBuf::from(v);
        }
        if let Ok(v) = env::var("REMOTE_STATE_ROLES") {
            cfg.roles_file = PathBuf::from(v);
        }
        if let Ok(v) = env::var("REMOTE_STATE_CONFIG") {
            cfg.config_file = PathBuf::from(v);
        }
        if let Ok(v) = env::var("REMOTE_STATE_SSH") {
            if !v.trim().is_empty() {
                cfg.ssh = v;
            }
        }
        if let Ok(v) = env::var("REMOTE_STATE_PIN") {
            cfg.pin = split_list(&v);
            pin_explicit = true;
        }
        if let Some(v) = env_u64("REMOTE_STATE_CONNECT_TIMEOUT") {
            cfg.connect_timeout = v;
        }
        if let Some(v) = env_u64("REMOTE_STATE_PROBE_TIMEOUT") {
            cfg.probe_timeout = v;
        }
        if let Some(v) = env_u64("REMOTE_STATE_INTERVAL") {
            cfg.interval = v;
        }
        if let Some(v) = env_u64("REMOTE_STATE_OFFLINE_RETRY") {
            cfg.offline_retry = v;
        }
        if let Some(v) = env_u64("REMOTE_STATE_DISK_INTERVAL") {
            cfg.disk_interval = v;
        }

        let mut i = 1;
        while i < argv.len() {
            let arg = &argv[i];
            match arg.as_str() {
                "-h" | "--help" => {
                    print!("{}", help(&cfg));
                    std::process::exit(0);
                }
                "--version" => {
                    println!("{} {}", cfg.prog, env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                }
                "-1" | "--once" => cfg.once = true,
                // Watch is already the default on a terminal; accept the flag.
                "-w" | "--watch" => {}
                "-j" | "--json" => cfg.json = true,
                "--check" => cfg.check = true,
                "--quiet" => cfg.quiet = true,
                "--debug" => cfg.debug = true,
                "--all" => cfg.show_all = true,
                "--procs" => cfg.procs = true,
                "--no-procs" => cfg.procs = false,
                "--top" => cfg.top = true,
                "--no-top" => cfg.top = false,
                "--ram" | "--mem" => cfg.show_ram = true,
                "--sort-free" => cfg.sort_free = true,
                "--same-model" => cfg.same_model = true,
                "--any-model" => cfg.same_model = false,
                "--no-color" => cfg.color = ColorMode::Never,
                "--color" => cfg.color = ColorMode::Always,
                "reconcile" => cfg.reconcile = true,
                "--install-agent" => cfg.reconcile_install = true,
                "--uninstall-agent" => cfg.reconcile_uninstall = true,
                _ => {
                    if crate::ext::get().parse_cli_arg(arg, &mut cfg, &mut view_explicit)? {
                        i += 1;
                        continue;
                    }
                    if let Some(v) = arg.strip_prefix("--watch=") {
                        cfg.interval = parse_pos(v, "--watch")?;
                    } else if let Some(v) = arg.strip_prefix("--interval=") {
                        cfg.reconcile_interval = parse_pos(v, "--interval")?;
                    } else if let Some(v) = arg.strip_prefix("--width=") {
                        let w = parse_pos(v, "--width")?;
                        cfg.width = Some(w.clamp(40, 400) as u16);
                    } else if let Some(v) = arg.strip_prefix("--timeout=") {
                        cfg.connect_timeout = parse_pos(v, "--timeout")?;
                    } else if let Some(v) = arg.strip_prefix("--filter=") {
                        cfg.filter = nonempty(v);
                    } else if let Some(v) = arg.strip_prefix("--exclude=") {
                        if let Some(p) = nonempty(v) {
                            cfg.exclude.push(p);
                        }
                    } else if let Some(v) = arg.strip_prefix("--pin=") {
                        cfg.pin = split_list(v);
                        pin_explicit = true;
                    } else if let Some(v) = arg.strip_prefix("--config=") {
                        if v.trim().is_empty() {
                            return Err("--config needs a path".into());
                        }
                        cfg.config_file = PathBuf::from(v);
                    } else if let Some(v) = arg.strip_prefix("--ssh=") {
                        let v = v.trim();
                        if v.is_empty() {
                            return Err("--ssh needs a command path".into());
                        }
                        cfg.ssh = v.to_string();
                    } else if let Some(v) = arg.strip_prefix("--ssh-config=") {
                        if v.trim().is_empty() {
                            return Err("--ssh-config needs a path".into());
                        }
                        cfg.ssh_config = PathBuf::from(v);
                    } else if let Some(v) = arg.strip_prefix("--roles=") {
                        if v.trim().is_empty() {
                            return Err("--roles needs a path".into());
                        }
                        cfg.roles_file = PathBuf::from(v);
                    } else if let Some(v) = arg.strip_prefix("--sort=") {
                        cfg.sort_free = match v {
                            "free" => true,
                            "name" => false,
                            _ => return Err(format!("--sort must be name or free, got {v}")),
                        };
                    } else if let Some(v) = arg.strip_prefix("--min-free=") {
                        cfg.min_free_mib = parse_size_mib(v, "--min-free")?;
                    } else if let Some(v) = arg.strip_prefix("--need=") {
                        cfg.need = Some(parse_need(v)?);
                    } else if let Some(v) = arg.strip_prefix("--total=") {
                        cfg.total_mib = parse_size_mib(v, "--total")?;
                    } else if let Some(v) = arg.strip_prefix("--max-util=") {
                        cfg.max_util = Some(parse_util(v, "--max-util")?);
                    } else if matches!(arg.as_str(), "free" | "avail" | "available") {
                        cfg.view = View::Gpu;
                        cfg.free_rank = true;
                        view_explicit = true;
                    } else if arg.starts_with('-') && arg != "-" {
                        return Err(format!("unknown option: {arg} (try --help)"));
                    } else if let Some(v) = View::parse(arg) {
                        cfg.view = v;
                        view_explicit = true;
                    } else {
                        cfg.hosts.push(arg.clone());
                    }
                }
            }
            i += 1;
        }

        // The local file only supplies display preferences. An explicit
        // --pin or REMOTE_STATE_PIN still wins over its pin list.
        cfg.local = LocalConfig::load(&cfg.config_file);
        if !pin_explicit && !cfg.local.pin.is_empty() {
            cfg.pin = cfg.local.pin.clone();
        }

        cfg.explicit_hosts = !cfg.hosts.is_empty();
        // `--min-free` is a floor: with `--need` it only tightens the size.
        if let Some(need) = cfg.need.as_mut() {
            need.free_mib = need.free_mib.max(cfg.min_free_mib);
        }
        // `--need` is a question ("where can this job run?"), so use the
        // ranked view unless the user explicitly named another view.
        if cfg.need.is_some() && !view_explicit {
            cfg.view = View::Gpu;
            cfg.free_rank = true;
        }
        if cfg.json {
            cfg.once = true;
        }
        if cfg.check {
            cfg.once = true;
            if cfg.need.is_none() && cfg.total_mib <= 0 && cfg.min_free_mib <= 0 {
                return Err(
                    "--check needs --need, --total or --min-free to know what to check".into(),
                );
            }
        }
        if cfg.view == View::Gpu && !argv.iter().any(|a| a == "--no-procs") {
            cfg.procs = true;
        }
        // Explicit --procs/--no-procs wins over the gpu-view default.
        if argv.iter().any(|a| a == "--procs") {
            cfg.procs = true;
        }
        if argv.iter().any(|a| a == "--no-procs") {
            cfg.procs = false;
        }
        if cfg.interval == 0 {
            return Err("watch interval must be a positive integer".into());
        }
        if cfg.reconcile_install && cfg.reconcile_uninstall {
            return Err("--install-agent and --uninstall-agent are mutually exclusive".into());
        }
        if (cfg.reconcile_install || cfg.reconcile_uninstall) && !cfg.reconcile {
            return Err("--install-agent/--uninstall-agent require `reconcile`".into());
        }
        if cfg.reconcile && cfg.reconcile_interval < 10 {
            return Err("--interval must be at least 10 seconds for reconcile".into());
        }
        Ok(cfg)
    }
}

fn nonempty(v: &str) -> Option<String> {
    let v = v.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

fn split_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_pos(v: &str, what: &str) -> Result<u64, String> {
    match v.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("{what} must be a positive integer")),
    }
}

/// Parse `40G` (one card) or `4x40G` (four cards on one host).
fn parse_need(v: &str) -> Result<Need, String> {
    let s = v.trim();
    if s.is_empty() {
        return Err("--need needs a size such as 40G or 4x40G".into());
    }
    let sep = s
        .char_indices()
        .find(|(_, c)| matches!(c, 'x' | 'X' | '×' | '*'));
    let (cards, size) = match sep {
        Some((i, c)) => (&s[..i], &s[i + c.len_utf8()..]),
        None => ("1", s),
    };
    let cards: usize = cards
        .trim()
        .parse()
        .map_err(|_| format!("--need: bad card count in {v:?} (try 4x40G)"))?;
    if cards == 0 {
        return Err("--need: card count must be at least 1".into());
    }
    let free_mib = parse_size_mib(size, "--need")?;
    if free_mib <= 0 {
        return Err("--need: free-VRAM size must be greater than zero".into());
    }
    Ok(Need { cards, free_mib })
}

fn parse_util(v: &str, what: &str) -> Result<i64, String> {
    let n: i64 = v
        .trim()
        .trim_end_matches('%')
        .parse()
        .map_err(|_| format!("{what}: bad percentage {v:?} (try 25)"))?;
    if !(0..=100).contains(&n) {
        return Err(format!("{what}: must be between 0 and 100"));
    }
    Ok(n)
}

/// Parse a VRAM size into MiB. `40G`, `40GB`, `512M`, `1.5T` and bare numbers
/// (MiB) are accepted. This is deliberately local and dependency-free.
fn parse_size_mib(v: &str, what: &str) -> Result<i64, String> {
    let s = v.trim();
    if s.is_empty() {
        return Err(format!("{what} needs a size such as 40G"));
    }
    let lower = s.to_ascii_lowercase();
    let (num, mult) = [
        ("tib", 1024.0 * 1024.0),
        ("tb", 1024.0 * 1024.0),
        ("t", 1024.0 * 1024.0),
        ("gib", 1024.0),
        ("gb", 1024.0),
        ("g", 1024.0),
        ("mib", 1.0),
        ("mb", 1.0),
        ("m", 1.0),
    ]
    .iter()
    .find_map(|(suffix, mult)| {
        lower
            .strip_suffix(suffix)
            .map(|_| (&s[..s.len() - suffix.len()], *mult))
    })
    .unwrap_or((s, 1.0));
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("{what}: bad size {v:?} (try 40G or 512M)"))?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("{what}: bad size {v:?}"));
    }
    Ok((n * mult).round() as i64)
}

fn env_u64(name: &str) -> Option<u64> {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
}

pub fn help(cfg: &Config) -> String {
    let mut out = format!(
        "Usage: {prog} [view] [options] [host ...]

Observability and guarded action console for the hosts in ssh_config. Read-only
by default; writes happen only after an explicit confirmation in the TUI. It is
not an orchestrator and has no Orca/control-plane integration: it never manages
worktrees, sessions or jobs, and never reads another tool's state.

Start here
  {prog}                     live panel (default view: all)
  {prog} --once              one snapshot then exit
  {prog} --once --need=40G   rank cards that can take a 40G job now
  {prog} --check --need=40G  exit 0 if a GPU-known host fits all constraints,
                             1 if none fits, 2 on usage/runtime error
  {prog} --once agent        fleet matrix: Magpie/link/gateway/agents/warn/age
  {prog} --once net          proxy + Magpie chains: local -> remote -> reach
  {prog} reconcile           one convergence pass over installed tunnels
  {prog} reconcile --install-agent [--interval=60] [--exclude=PAT]
                             install the opt-in Mac reconciler LaunchAgent
  {prog} --help              this text; inside the TUI press ? for contextual help

Views (converged set)
  all     every host: GPU cards plus SYS/CODE/DATA disk room (default)
  gpu     per-card GPU table with processes and top owner. The old free view is
          now this view's rank mode: `gpu --need=...` or `--min-free=...` ranks
          idle-first; `free`/`avail` and `free-state` are compatibility aliases.
  data    every filtered mount with role, size, used, free and use%
  net     two independent channels per host (proxy, magpie), each a chain
          local -> remote -> reach. Select ↑↓ then i/Enter ensure, s stop,
          u uninstall. Read at startup and again only on r.
  agent   fleet comparison matrix (HOST MAGPIE LINK GATEWAY AGENTS WARN CHECKED);
          the selected row expands to full facts. Enter opens the host
          workspace on the agent console for Apply/model/key/harness-proxy/
          Magpie TUI/update. Checkboxes are opt-in: detection is not connection,
          and Apply touches only checked rows.

  `t Magpie TUI` opens inside a framed PTY-backed modal: keys go to the remote
  TUI, Ctrl-C copies its screen, Ctrl-] closes the modal and returns to
  remote-state; a non-zero remote exit keeps its screen and error visible
  until a key is pressed.

Glyphs and freshness (shared across views)
  ✓ usable / ok        ! warning / partial       ✗ failed / missing dependency
  ? unknown / unchecked (not yet probed or not knowable, e.g. login state)
  – not configured / absent / no service         off stopped (no working path)
  `sampled Ns ago` reports when the current sample was taken; `· stale` means
  it is older than two probe intervals. It is informational only: an offline
  host shows no historical data, and a domain that did not answer this round
  is shown as unknown, never backfilled from an earlier sample. A LaunchAgent
  that keeps retrying
  (non-zero last exit, e.g. EADDRINUSE from an older remote sshd) is shown as
  retrying/failed, not stopped; the end-to-end probe still decides whether the
  existing path is usable, and a hint explains the orphan-listener case.

Host workspace (Enter in all/gpu/agent; a = agent tab, n = net tab)
  Overview is summary-first: readiness line -> system/GPU/disk/net -> Agent
  one-line summary. Tabs: overview gpu data net agent. Tab/←/→ switch, 1-5
  jump, Esc back, r refresh, g/d/n/a jump from overview, ? contextual help.
  Agent tab: Space check, m model, a Apply, k gateway key, p harness proxy
  panel, t Magpie TUI, u update Magpie, i install interactive. Writes touch
  only checked rows and are confirmed; the harness proxy panel is opt-in and
  Apply changes only rows you explicitly set.
  Net tab: ↑↓ channel, i/Enter ensure, s stop, u uninstall (confirmed modals).

Keys (global)
  q fully quits from any page (except while typing q in a text field/secret)
  Esc goes back one page/modal; on the root page it quits like q
  Ctrl-C copies the smallest visible page as plain text (topmost modal/help,
  else the active workspace tab or top-level view); it never quits or
  cancels an operation. While an agent job is busy, Ctrl-X cancels it and
  stops its remote command's process group.
  ? help overlay (PgUp/PgDn scroll) · / filter · ↑↓/PgUp/PgDn
  Enter workspace · r refresh
  Remote TUI modal: keys → remote TUI · Ctrl-C copy its screen · Ctrl-] return
  all/gpu: s sort (name/free), +/- per-card need, ]/[ per-host total
  agent: a opens the workspace on agent, n opens it on net
  Modals and help: ↑↓/PgUp/PgDn scroll; Enter confirm; Esc cancel/back. Pinned
  footer rows keep actions visible even when the body scrolls.

Layout and thresholds
  GPU cards: FREE is what a new job can use. --need=40G (one card) or
  --need=4x40G (four same-model cards on one host); --total=80G pools cards on
  one host. --max-util=PCT adds a ceiling; --same-model (default) /
  --any-model; --min-free=SIZE floor.
  FIT = enough cards and enough idle/warm; MEM = VRAM fits but too few idle/warm;
  N/M >=SIZE = only N cards meet the size. idle <10% util, warm <=75%, busy >75%.
  Disks are summed per role SYS (/), CODE, DATA; `data` lists every local mount
  and shared exports once. Shared network filesystems are listed once above
  hosts and never counted in local DATA. Roles file: {roles}.

Filtering, order and local config
  --filter=PAT matches alias/hostname/GPU model/mount; --exclude=PAT hides
  (repeatable); / edits the live filter. Hosts come only from ssh_config;
  numeric aliases sort 99xx before 60xx. --pin=ALIAS,... or REMOTE_STATE_PIN
  puts aliases first. Config file ({config}) holds display and local service
  prefs only: pin, layout, proxy *, magpie *. It never adds hosts; unknown
  directives are ignored.

Reconcile (opt-in Mac LaunchAgent, never a TUI view)
  `reconcile` runs one convergence pass over hosts with an installed service.
  It never installs a first service, respects an explicit Stop (launchctl
  disabled), never acts when SSH itself fails, and backs off after failures.
  `--install-agent` installs local.remote-state.reconcile (RunAtLoad +
  StartInterval, default 60s, private logs, persisted --filter/--exclude);
  `--uninstall-agent` removes it. A healthy local gateway baseline is required
  before repairing proxy/Magpie channels. Proxy and Magpie Ensures install
  ssh-proxy-<alias> / ssh-magpie-<alias> wrappers and a remote K1 owner helper
  that records the verified sshd session owner (PID, boot id, /proc start
  time, UID) and lets Stop/repair release only that old session's port. A port
  change rewrites canonical managed Codex/Claude harness proxy files, audits
  known unmanaged config paths, and reports running sessions and IDE/Orca
  profiles that need refresh or reconnect.

Safety and write boundary
  Inspection is read-only (BatchMode=yes, ClearAllForwardings=yes, RequestTTY=no,
  no sudo, no bulk pkill). Interactive writes require confirmation: net actions
  manage local LaunchAgent/wrapper and managed remote blocks; agent Apply/update
  install/wire only checked or inconsistent pieces. Gateway secrets travel only
  on stdin, are never placed in argv, reports, notices, logs or config, and are
  redacted from errors. One-shot and --json never write. Network-touching
  actions are proxy-first when the remote proxy route is usable, else direct.
  Partial failures are reported, not rolled back.

Refresh
  Live TUI probes every {interval}s while active, slows when idle, and refreshes
  hosts independently; offline hosts back off. r forces refresh. --once and
  --json take one snapshot. net/agent re-read only on r and after an operation.

Options
  -1, --once            single snapshot
  --watch[=SEC]         live panel (default on a TTY), active cadence {interval}s
  -j, --json            machine-readable single snapshot
      --check           exit 0 if one GPU-known host meets all of
                        --need/--total/--min-free together, else 1 (2 usage)
      --quiet           suppress plain header and --check verdict
      --filter=PAT      keep hosts matching PAT
      --exclude=PAT     hide hosts matching PAT (repeatable)
      --pin=LIST        comma-separated aliases first
      --ram, --mem      add a RAM column
      --sort-free       put the card with most free VRAM first
      --sort=ORDER      card order: name (default) or free
      --min-free=SIZE   free-VRAM floor for ranking and --need
      --need=SPEC       40G (one card) or 4x40G (four same-model cards)
      --total=SIZE      total free VRAM needed on one host
      --max-util=PCT    only cards at or below PCT% utilization
      --same-model      multi-card groups use one GPU model (default)
      --any-model       allow mixed models in a multi-card group
      --procs           show GPU processes (gpu view; default on)
      --no-procs        hide GPU processes
      --top / --no-top  show/hide largest process/container under each card
      --all             show unreachable hosts in one-shot mode too
      --ssh=CMD         ssh executable (default: ssh)
      --ssh-config=PATH ssh_config to read instead of ~/.ssh/config
      --roles=PATH      mount-role override file
      --config=PATH     local display config
      --debug           print SSH diagnostics into error text
      --no-color        disable ANSI colors (--color forces them)
      --width=N         override terminal width
      --timeout=SEC     SSH connect timeout (default {ct})
      --interval=SEC    reconcile LaunchAgent interval (default 60, min 10)
      --install-agent / --uninstall-agent
                        install or remove the reconcile LaunchAgent (with reconcile)
  -h, --help            this help
      --version         version

Environment
  REMOTE_STATE_SSH_CONFIG    ssh_config path
  REMOTE_STATE_ROLES         role pattern file
  REMOTE_STATE_CONFIG        display config
  REMOTE_STATE_SSH           ssh executable (default: ssh)
  REMOTE_STATE_PIN           comma-separated aliases to put first
  REMOTE_STATE_CONNECT_TIMEOUT / REMOTE_STATE_PROBE_TIMEOUT
  REMOTE_STATE_INTERVAL / REMOTE_STATE_OFFLINE_RETRY / REMOTE_STATE_DISK_INTERVAL
  REMOTE_STATE_LAUNCH_AGENTS  override ~/Library/LaunchAgents (net services)
  REMOTE_STATE_LAUNCHCTL      launchctl executable (net services)
  NO_COLOR                   disable colors

Full details, JSON schema and exact managed files: README.md.
",
        prog = cfg.prog,
        roles = cfg.roles_file.display(),
        config = cfg.config_file.display(),
        interval = cfg.interval,
        ct = cfg.connect_timeout,
    );
    out.push_str(&crate::ext::get().extra_help(cfg));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size_mib("40G", "--min-free").unwrap(), 40960);
        assert_eq!(parse_size_mib("40GB", "--min-free").unwrap(), 40960);
        assert_eq!(parse_size_mib("40GiB", "--min-free").unwrap(), 40960);
        assert_eq!(parse_size_mib("512M", "--min-free").unwrap(), 512);
        assert_eq!(parse_size_mib("1.5G", "--min-free").unwrap(), 1536);
        assert_eq!(parse_size_mib("2T", "--min-free").unwrap(), 2097152);
        assert_eq!(parse_size_mib("1024", "--min-free").unwrap(), 1024);
        assert!(parse_size_mib("", "--min-free").is_err());
        assert!(parse_size_mib("lots", "--min-free").is_err());
    }

    #[test]
    fn needs() {
        assert_eq!(
            parse_need("40G").unwrap(),
            Need {
                cards: 1,
                free_mib: 40960
            }
        );
        assert_eq!(
            parse_need("4x40G").unwrap(),
            Need {
                cards: 4,
                free_mib: 40960
            }
        );
        assert_eq!(
            parse_need("4×40G").unwrap(),
            Need {
                cards: 4,
                free_mib: 40960
            }
        );
        assert_eq!(
            parse_need("2X24G").unwrap(),
            Need {
                cards: 2,
                free_mib: 24576
            }
        );
        assert!(parse_need("").is_err());
        assert!(parse_need("0x40G").is_err());
        assert!(parse_need("4x").is_err());
        assert!(parse_need("4x0G").is_err());
        assert_eq!(parse_util("25", "--max-util").unwrap(), 25);
        assert_eq!(parse_util("25%", "--max-util").unwrap(), 25);
        assert!(parse_util("101", "--max-util").is_err());
    }

    #[test]
    fn parses_job_flags_and_hosts() {
        let argv = |args: &[&str]| {
            let mut v = vec!["remote-state".to_string()];
            v.extend(args.iter().map(|s| s.to_string()));
            v
        };
        let cfg = Config::parse_from(argv(&[
            "--total=80G",
            "--need=4x20G",
            "--max-util=25",
            "--watch=7",
            "--sort=free",
            "--filter=a100",
            "--exclude=spare",
            "--exclude=test",
            "--pin=beta,alpha",
            "gpu-b",
            "gpu-a",
        ]))
        .unwrap();
        assert_eq!(cfg.total_mib, 80 * 1024);
        assert_eq!(
            cfg.need,
            Some(Need {
                cards: 4,
                free_mib: 20480
            })
        );
        assert_eq!(cfg.max_util, Some(25));
        assert_eq!(cfg.interval, 7);
        assert!(cfg.sort_free);
        // --need selects free-rank mode within the GPU view unless a view was named.
        assert_eq!(cfg.view, View::Gpu);
        assert!(cfg.free_rank);
        assert_eq!(cfg.hosts, vec!["gpu-b", "gpu-a"]);
        assert!(cfg.explicit_hosts);
        assert_eq!(cfg.filter.as_deref(), Some("a100"));
        assert_eq!(cfg.exclude, vec!["spare", "test"]);
        assert_eq!(cfg.pin, vec!["beta", "alpha"]);

        let cfg = Config::parse_from(argv(&["gpu", "--no-procs"])).unwrap();
        assert_eq!(cfg.view, View::Gpu);
        assert!(!cfg.procs);

        let cfg = Config::parse_from(argv(&["--check", "--need=40G", "--quiet"])).unwrap();
        assert!(cfg.check);
        assert!(cfg.once);
        assert!(cfg.quiet);

        let bad = Config::parse_from(argv(&["--not-a-flag"]));
        assert!(bad.is_err());
        let bad = Config::parse_from(argv(&["--need=4x"]));
        assert!(bad.is_err());
        let bad = Config::parse_from(argv(&["--check"]));
        assert!(bad.is_err(), "--check needs a constraint");
        let bad = Config::parse_from(argv(&["--ssh="]));
        assert!(bad.is_err());
    }

    #[test]
    fn reconcile_flags_parse_and_validate() {
        let argv = |args: &[&str]| {
            let mut v = vec!["remote-state".to_string()];
            v.extend(args.iter().map(|s| s.to_string()));
            v
        };
        let cfg =
            Config::parse_from(argv(&["reconcile", "--exclude=spare", "--interval=90"])).unwrap();
        assert!(cfg.reconcile);
        assert_eq!(cfg.exclude, vec!["spare"]);
        assert_eq!(cfg.reconcile_interval, 90);
        let cfg = Config::parse_from(argv(&["reconcile", "--install-agent"])).unwrap();
        assert!(cfg.reconcile_install);
        assert!(!cfg.reconcile_uninstall);
        let cfg = Config::parse_from(argv(&["reconcile", "--uninstall-agent"])).unwrap();
        assert!(cfg.reconcile_uninstall);
        assert!(Config::parse_from(argv(&["--install-agent"])).is_err());
        assert!(
            Config::parse_from(argv(&["reconcile", "--install-agent", "--uninstall-agent"]))
                .is_err()
        );
        assert!(Config::parse_from(argv(&["reconcile", "--interval=5"])).is_err());
    }

    #[test]
    fn net_state_binary_name_selects_net_view() {
        let cfg = Config::parse_from(vec!["net-state".to_string()]).unwrap();
        assert_eq!(cfg.view, View::Net);
        assert_eq!(cfg.prog, "net-state");
        let cfg = Config::parse_from(vec!["net-state".to_string(), "net".to_string()]).unwrap();
        assert_eq!(cfg.view, View::Net);
        let cfg =
            Config::parse_from(vec!["remote-state".to_string(), "network".to_string()]).unwrap();
        assert_eq!(cfg.view, View::Net);
        let cfg =
            Config::parse_from(vec!["remote-state".to_string(), "proxy".to_string()]).unwrap();
        assert_eq!(cfg.view, View::Net);
    }

    #[test]
    fn agent_state_binary_name_and_view_aliases_select_agent_view() {
        let cfg = Config::parse_from(vec!["agent-state".to_string()]).unwrap();
        assert_eq!(cfg.view, View::Agent);
        assert_eq!(cfg.prog, "agent-state");
        for name in ["agent", "agents"] {
            let cfg =
                Config::parse_from(vec!["remote-state".to_string(), name.to_string()]).unwrap();
            assert_eq!(cfg.view, View::Agent);
        }
        let cfg = Config::parse_from(vec!["remote-state".to_string(), "net".to_string()]).unwrap();
        assert_eq!(cfg.view, View::Net);
    }
}

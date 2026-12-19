// Command line and environment handling.

use std::env;
use std::path::PathBuf;

use crate::hosts::home_dir;
use crate::local::LocalConfig;
use crate::model::{Need, View};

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
    /// Free-VRAM threshold for the `free` view, in MiB.
    pub min_free_mib: i64,
    /// Job requirement; when set, the free view becomes a fit ranking.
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
    pub hosts: Vec<String>,
    pub explicit_hosts: bool,
    /// `when` view: first window offset from now, in minutes.
    pub when_from_min: u64,
    /// `when` view: spacing between window starts, in minutes.
    pub when_step_min: u64,
    /// `when` view: requested reservation length, in minutes.
    pub when_duration_min: u64,
    /// `when` view: how far ahead to scan, in minutes.
    pub when_horizon_min: u64,
}

/// Upper bound on `hpc avail` calls in one plan. Each is a daemon query; a
/// large horizon with a tiny step must not turn into hundreds of them.
pub const MAX_WHEN_WINDOWS: usize = 48;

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
            hosts: Vec::new(),
            explicit_hosts: false,
            when_from_min: 30,
            when_step_min: 120,
            when_duration_min: 240,
            when_horizon_min: 24 * 60,
        }
    }
}

impl Config {
    /// `+start/duration` windows for the planning probe, in chronological
    /// order. The count is capped so one plan stays a handful of daemon calls.
    pub fn when_windows(&self) -> Vec<String> {
        let mut out = Vec::new();
        let step = self.when_step_min.max(1);
        let mut start = self.when_from_min;
        while start < self.when_horizon_min && out.len() < MAX_WHEN_WINDOWS {
            out.push(format!(
                "{}/{}",
                fmt_rel(start),
                fmt_duration(self.when_duration_min)
            ));
            start = start.saturating_add(step);
        }
        if out.is_empty() {
            out.push(format!(
                "{}/{}",
                fmt_rel(self.when_from_min),
                fmt_duration(self.when_duration_min)
            ));
        }
        out
    }
}

/// `30` -> `+30m`, `150` -> `+2h30m`, `240` -> `+4h`.
pub fn fmt_rel(minutes: u64) -> String {
    format!("+{}", fmt_duration(minutes))
}

/// `30` -> `30m`, `150` -> `2h30m`, `240` -> `4h`, `1440` -> `24h`.
pub fn fmt_duration(minutes: u64) -> String {
    let m = minutes.max(1);
    let h = m / 60;
    let rest = m % 60;
    match (h, rest) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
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
                cfg.view = View::Free;
                view_explicit = true;
            }
            "reserve-state" => {
                cfg.view = View::Reserve;
                view_explicit = true;
            }
            "when-state" => {
                cfg.view = View::When;
                view_explicit = true;
            }
            _ => {}
        }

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
                _ => {
                    if let Some(v) = arg.strip_prefix("--watch=") {
                        cfg.interval = parse_pos(v, "--watch")?;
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
                    } else if let Some(v) = arg.strip_prefix("--from=") {
                        cfg.when_from_min = parse_relative_min(v, "--from")?;
                    } else if let Some(v) = arg.strip_prefix("--step=") {
                        cfg.when_step_min = parse_minutes(v, "--step")?;
                    } else if let Some(v) = arg.strip_prefix("--duration=") {
                        cfg.when_duration_min = parse_minutes(v, "--duration")?;
                    } else if let Some(v) = arg.strip_prefix("--horizon=") {
                        cfg.when_horizon_min = parse_minutes(v, "--horizon")?;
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
            cfg.view = View::Free;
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

/// Parse a duration such as `30m`, `4h`, `90m`, `1h30m` or `2d` into minutes.
/// A bare number is rejected so `--step=4` cannot silently mean 4 minutes.
fn parse_minutes(v: &str, what: &str) -> Result<u64, String> {
    let s = v.trim();
    if s.is_empty() {
        return Err(format!("{what} needs a duration such as 4h or 30m"));
    }
    let mut total: u64 = 0;
    let mut digits = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        let n: u64 = digits
            .parse()
            .map_err(|_| format!("{what}: bad duration {v:?} (try 4h or 30m)"))?;
        digits.clear();
        let mult = match ch {
            'm' | 'M' => 1,
            'h' | 'H' => 60,
            'd' | 'D' => 24 * 60,
            _ => return Err(format!("{what}: unknown unit {ch:?} in {v:?}")),
        };
        total = total.saturating_add(n.saturating_mul(mult));
    }
    if !digits.is_empty() {
        return Err(format!("{what}: missing unit in {v:?} (try 4h)"));
    }
    if total == 0 {
        return Err(format!("{what}: duration must be greater than zero"));
    }
    Ok(total)
}

/// `+30m`, `+1h`, `+2h30m` -> minutes from now.
fn parse_relative_min(v: &str, what: &str) -> Result<u64, String> {
    let body = v
        .trim()
        .strip_prefix('+')
        .ok_or_else(|| format!("{what}: needs a relative offset such as +30m or +1h"))?;
    parse_minutes(body, what)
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
    format!(
        "Usage: {prog} [view] [options] [host ...]

Views:
  all        every host: all GPU cards plus SYS/CODE/DATA disk room (default)
  gpu        every GPU card: utilization / VRAM / temperature / power
  data       per-filesystem rows with role, sorted by usage
  free       every card across hosts, idle first then free VRAM (alias: avail)
  reserve    reservation backend: rules, bookable vs reserved VRAM, bookings,
             live owners and copy-ready commands for a configured window
  when       scan several future reservation windows and show the earliest
             one that can take the job (aliases: plan, next)

Every GPU card gets its own row with two horizontal bars. On a wide terminal a
per-host header names the columns (GPU MODEL FREE [BOOK] UTIL VRAM TEMP PWR) and
the rows line up under it; narrow terminals use inline labels. Capacity comes
before activity: FREE (or BOOK when it is the true usable figure) is bold, while
bars, temperature and power are context.
  util   percent of time the GPU was busy
  vram   fraction of card memory in use
Both have green/yellow/red thresholds, empty cells are dim, and numeric columns
are right-aligned. The footer legend spells the colour ranges out. In the free
ranking a card with <=10% VRAM left is labelled `full`, not `idle`. The `FREE`
figure is what a new job can use; on a reservation backend the `BOOK` column
shows the smaller usable bookable figure when it differs. The host line leads
with max free and usable-idle cards, then hostname/load as dim context.

Card order is by model name by default; press `s` in watch mode to put the
card with the most free VRAM first (least occupied first). One-shot mode
accepts --sort-free or --sort=free|name for the same choice.

By default one line under each card names the largest compute process: the
Docker container name when the remote user can read the Docker socket, else a
short container id from the process cgroup, else the Unix user. It is
best-effort, never needs sudo, and --no-top hides it.

Watch keys:
  q / Esc   quit
  Ctrl-C    copy this panel as plain text, leaving offline hosts out
  /         filter by alias, hostname, GPU model or mount (Enter apply,
            Esc cancel; apply an empty pattern to clear)
  + / -     change the per-card free-VRAM need by 20G (default 20G)
  ] / [     change the per-host total need by 20G (default: off)
  s         toggle card order (not in the free view)
  r         probe every host now
A card row gets a ▸ marker and a quiet background fill after 3 consecutive
samples in which that card's free VRAM is at or above the current need. The
fill is derived from the terminal's own foreground/background (a luminance
step, not a status hue); if the terminal cannot report its colours, the row is
underlined instead. If the card dips, goes offline, or you change the need, the
streak starts over.

Refresh cadence: each host runs on its own schedule, so a slow host never
delays the others. While you are interacting it probes every --watch=SEC
(default 5s); after 90s with no key or scroll it slows to 3x (capped at 30s)
and speeds up again on the next input. r forces an immediate refresh. Offline
hosts back off 30s, 60s, 2m, 4m, then 5m; a probe that takes longer than the
interval is spaced to at most half duty cycle. At most 6 probes run at once
and startup is staggered; disks refresh every 60s.

The `free` view ignores host order and answers \"which card can take a job
now?\". It ranks discrete cards idle-first, then by free VRAM, so the first row
is the least contended card with room. `--min-free=40G` keeps only cards with
at least that much free; `--max-util=25` adds a utilization ceiling. Jetson
shared memory is excluded because it is system RAM, not VRAM.

For a real job requirement use `--need=40G` (one card) or `--need=4x40G`
(four cards of one model on the same host). --need implies the free view unless
you name another view; all/gpu then annotate each host:
  FIT   enough idle-or-warm cards (or enough within --max-util)
  MEM   VRAM fits but too few candidates are idle/warm (shows N/need)
  2/4   only two cards meet the VRAM size
A card is idle below 10% utilization, warm to 75%, busy above.
--any-model allows mixed GPU models in a multi-card group (default same model).
Multi-card fits list the best N cards per host; extra candidates become +N more.

`--total=80G` treats each host's cards as one pool. It picks the smallest set
of cards that can cover the total (idle/warm first) and splits it as evenly as
their free VRAM allows, reporting 2×40G, 4×20G or 30+30+20G. A host is green
when its free VRAM covers the total; otherwise the line shows how much is
short. Watch mode uses ] / [ for the same total in 20G steps.

Disks are summarised by role: SYS (/), CODE (repos/home) and DATA (datasets).
Each role shows total free space, coloured by the fullest mount. Use `data`
for the per-mount breakdown. Role patterns live in
  {roles}
one \"role pattern\" per line (role = system|code|data|shared|other, pattern =
glob), e.g. `data /newdisk*`. Shared network filesystems are listed once,
above the hosts, and never counted into a host's local DATA. The all view
also adds a paths line naming the fullest CODE and DATA mount when it is at
least 80% full; use the data view for every mount.

Hosts and membership come only from ssh_config, never from a private host list.
Numeric aliases sort 99xx before 60xx and ascending within each series; other
aliases sort by name. --pin=ALIAS[,ALIAS] puts aliases first, in that order;
REMOTE_STATE_PIN does the same from the environment.

Local display preferences live in
  {config}
one directive per line:
  pin gpu-a gpu-b
  layout gpu-a A100 projects=/work datasets=/datasets
  reservation gpu-a hpc window=+1h/4h
`pin` supplies the default order when --pin/REMOTE_STATE_PIN is absent.
`layout` labels paths on that host; the all view shows each path's free space
and the data view lists the labels. `reservation` opts that host into read-only
`hpc info/status/list [avail]` queries; the optional relative window narrows
availability to a future slot. Unknown directives are ignored, and the file
never adds hosts to the ssh_config list.

On a host with a reservation backend, free VRAM is not bookable VRAM: a nearly
empty card can have 0G available because another user already holds it. The
fit ranking, --need, --total and --check use bookable memory there. `reserve`
prints the rules, per-card bookable/reserved figures, current bookings, the
largest live owner and a copy-ready `hpc reserve` line. remote-state only ever
runs the read-only query commands; it never books, cancels or writes remotely.

`when` answers \"when can I start?\" without editing the configured window: it
generates windows from --from/--step/--duration/--horizon (48 at most), asks the
backend about all of them in one SSH session, and reports the earliest window
whose legally bookable VRAM covers --need/--total. Every window is also listed
with its bookable pool and blocking reason (below the reservation floor, size
outside min/max, or simply full). A booking command for the earliest fit is
printed, never run. `when` is always one-shot (watch refresh is disabled) so it
does not repeatedly query dozens of windows.

Filtering is a case-insensitive substring match over the alias, the remote
hostname, every GPU model and every mounted path. Mount matching applies in
views that collect disk data (all, data). --filter applies it to one-shot
output and the watch panel; --exclude hides matching hosts and may be
repeated. In watch mode, / edits the live filter.

--check answers the availability question for a script: it runs one snapshot,
prints \"fit\" or \"no fit\" (unless --quiet), and exits 0 when the constraint
can be met and 1 when it cannot. It needs --need, --total or --min-free. Other
runtime errors exit 2.

The binary name selects the view too: gpu-state = gpu, data-state = data,
free-state = free, reserve-state = reserve, when-state = when.
On a terminal it watches with a per-host cadence ({interval}s while active,
slower when idle); --once prints one snapshot. Pipes and --json always take
one snapshot.

Options:
  -1, --once            single snapshot (watch is the default on a TTY)
  --watch[=SEC]         watch mode; active refresh default {interval}s
  -j, --json            machine-readable single snapshot
      --check           exit 0 if --need/--total/--min-free can be met, else 1
      --quiet           suppress the plain header and the --check verdict
      --filter=PAT      keep hosts matching PAT (alias/hostname/GPU/mount)
      --exclude=PAT     hide hosts matching PAT (repeatable)
      --pin=LIST        comma-separated aliases to put first
      --ram, --mem      add a RAM column
      --sort-free       put the card with most free VRAM first
      --sort=ORDER      card order: name (default) or free
      --min-free=SIZE   free-VRAM floor for ranking and --need
      --need=SPEC       job need: 40G (one card) or 4x40G (four same-model cards)
      --total=SIZE      total free VRAM needed on one host, split across cards
      --from=+30m       `when`: first window starts this far from now (default +30m)
      --step=2h         `when`: spacing between window starts (default 2h)
      --duration=4h     `when`: reservation length in every window (default 4h)
      --horizon=24h     `when`: stop generating windows beyond this (default 24h)
      --max-util=PCT    only cards at or below PCT% utilization
      --same-model      multi-card groups use one GPU model (default)
      --any-model       allow mixed models in a multi-card group
      --procs           show GPU processes (gpu view; default on)
      --no-procs        hide GPU processes
      --top / --no-top  show/hide the largest process/container under each card
      --all             show unreachable hosts in one-shot mode too
      --ssh=CMD         ssh executable to run (default: ssh)
      --ssh-config=PATH ssh_config to read instead of ~/.ssh/config
      --roles=PATH      mount-role override file
      --config=PATH     local display config (pin/layouts/reservation)
      --debug           print SSH diagnostics into error text
      --no-color        disable ANSI colors (--color forces them)
      --width=N         override terminal width
      --timeout=SEC     SSH connect timeout (default {ct})
  -h, --help            this help
      --version         version

Environment:
  REMOTE_STATE_SSH_CONFIG    ssh_config path
  REMOTE_STATE_ROLES         role pattern file
  REMOTE_STATE_CONFIG        display config (pin/layouts/reservation)
  REMOTE_STATE_SSH           ssh executable (default: ssh)
  REMOTE_STATE_PIN           comma-separated aliases to put first
  REMOTE_STATE_CONNECT_TIMEOUT / REMOTE_STATE_PROBE_TIMEOUT
  REMOTE_STATE_INTERVAL / REMOTE_STATE_OFFLINE_RETRY / REMOTE_STATE_DISK_INTERVAL
  NO_COLOR                   disable colors

Every connection is read-only and uses ClearAllForwardings=yes, so no
port-forwarding rule from ssh_config is activated by this tool.
",
        prog = cfg.prog,
        roles = cfg.roles_file.display(),
        config = cfg.config_file.display(),
        interval = cfg.interval,
        ct = cfg.connect_timeout,
    )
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
        // --need selects the ranked view unless a view was named.
        assert_eq!(cfg.view, View::Free);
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
    fn durations_and_relative_offsets() {
        assert_eq!(fmt_duration(30), "30m");
        assert_eq!(fmt_duration(60), "1h");
        assert_eq!(fmt_duration(150), "2h30m");
        assert_eq!(fmt_duration(240), "4h");
        assert_eq!(fmt_rel(30), "+30m");
        assert_eq!(parse_minutes("30m", "--step").unwrap(), 30);
        assert_eq!(parse_minutes("4h", "--step").unwrap(), 240);
        assert_eq!(parse_minutes("1h30m", "--step").unwrap(), 90);
        assert_eq!(parse_minutes("2d", "--horizon").unwrap(), 2880);
        // A bare number is ambiguous and must be rejected.
        assert!(parse_minutes("4", "--step").is_err());
        assert!(parse_minutes("", "--step").is_err());
        assert!(parse_minutes("4x", "--step").is_err());
        assert_eq!(parse_relative_min("+1h", "--from").unwrap(), 60);
        assert!(parse_relative_min("1h", "--from").is_err());
    }

    #[test]
    fn when_view_generates_windows() {
        let argv = |args: &[&str]| {
            let mut v = vec!["remote-state".to_string()];
            v.extend(args.iter().map(|s| s.to_string()));
            v
        };
        let cfg = Config::parse_from(argv(&[
            "when",
            "--from=+1h",
            "--step=2h",
            "--duration=3h",
            "--horizon=8h",
        ]))
        .unwrap();
        assert_eq!(cfg.view, View::When);
        assert_eq!(
            cfg.when_windows(),
            vec!["+1h/3h", "+3h/3h", "+5h/3h", "+7h/3h"]
        );
        // The default plan is one day ahead in two-hour steps, 4h long.
        let cfg = Config::parse_from(argv(&["when"])).unwrap();
        let windows = cfg.when_windows();
        assert_eq!(windows.len(), 12);
        assert_eq!(windows[0], "+30m/4h");
        assert!(windows.len() <= MAX_WHEN_WINDOWS);

        let bad = Config::parse_from(argv(&["when", "--from=1h"]));
        assert!(bad.is_err(), "--from needs a leading +");
        let bad = Config::parse_from(argv(&["when", "--step=4"]));
        assert!(bad.is_err(), "durations need a unit");
    }
}

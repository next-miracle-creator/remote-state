// Command line and environment handling.

use std::env;
use std::path::PathBuf;

use crate::hosts::home_dir;
use crate::local::LocalConfig;
use crate::magpie::LocalGateways;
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
    /// Last local gateway check (runtime state, not read from the config file).
    pub net_gateways: LocalGateways,
    pub hosts: Vec<String>,
    pub explicit_hosts: bool,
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
                cfg.view = View::Free;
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
  net        local reverse-SSH proxy services and end-to-end proxy reachability
             (aliases: network, proxy; binary: net-state)
  agent      Magpie and coding-agent status per host, with a per-host workspace
             for Apply, model wiring, gateway keys, Magpie update/TUI
             (aliases: agents; binary: agent-state)

Every GPU card gets its own row with two horizontal bars. On a wide terminal a
per-host header names the columns (GPU MODEL FREE UTIL VRAM TEMP PWR) and
the rows line up under it; narrow terminals use inline labels. Capacity comes
before activity: FREE is bold, while
bars, temperature and power are context.
  util   percent of time the GPU was busy
  vram   fraction of card memory in use
Both have green/yellow/red thresholds, empty cells are dim, and numeric columns
are right-aligned. The footer legend spells the colour ranges out. In the free
ranking a card with <=10% VRAM left is labelled `full`, not `idle`. The `FREE`
figure is what a new job can use. The host line leads with max free and
usable-idle cards, then hostname/load as dim context.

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
In all and gpu, ↑/↓ (j/k) select a host and Enter opens its host workspace
(overview, gpu, data, net, agent); in the agent view ↑/↓ select a host and
Enter opens the same workspace, with a and n jumping to its agent and net
sections. Esc returns to the host list.
A card row gets a ▸ marker and a quiet background fill after 3 consecutive
samples in which that card's free VRAM is at or above the current need. The
fill is derived from the terminal's own foreground/background (a luminance
step, not a status hue); if the terminal cannot report its colours, the row is
underlined instead. If the card dips, goes offline, or you change the need, the
streak starts over. The footer hint/legend band carries a quieter step of the
same palette (a 1.16:1 background shift) so it stays distinct from host
content; when the palette query fails it keeps the plain terminal background.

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
  proxy label com.example.remote_proxy
  proxy upstream 127.0.0.1:7897
  proxy port-base 27890
  proxy remote-env .config/proxy.env
  magpie label com.example.remote_magpie
  magpie upstream 127.0.0.1:3425
  magpie remote-port 34250
  magpie port gpu-a 34251
`pin` supplies the default order when --pin/REMOTE_STATE_PIN is absent.
`layout` labels paths on that host; the all view shows each path's free space
and the data view lists the labels. `proxy` configures the local LaunchAgent Label
prefix (<label>.<alias>), the Mac upstream endpoint, the port base for new
tunnel assignments, and the remote proxy env path (relative to the remote
home). `magpie` configures the local Magpie tunnel LaunchAgent label prefix
(<label>.<alias>), the Mac Magpie endpoint checked via /api/hello, the remote
loopback port for new tunnels (default 34250), and per-host `magpie port
<alias> <port>` overrides. Defaults are generic (local.remote-state.magpie,
127.0.0.1:3425, 34250). Unknown directives are ignored, and the file never
adds hosts to the ssh_config list.

`net` shows two independent channels per host, proxy and magpie, as two cards
under one host heading (proxy then magpie; the host name is not repeated and
the bold channel names and status glyphs lead each card). A local gateway check runs once per baseline: proxy
upstream TCP reachability and Magpie /api/hello identity plus version. The
proxy row shows local LaunchAgent service, tunnel forward, remote proxy env,
listening address, end-to-end HTTPS check through the declared proxy (204 from
a generate_204 endpoint), check time, and warnings/SSH notes (missing env,
port mismatch, exposed listener, unexpected upstream/plist issue; stopped
services also show the last meaningful LaunchAgent stderr line when
available). An exposed listener warning still means proxy_on works; it says
the remote port is open to the remote network (for example sshd GatewayPorts
yes). The primary proxy answer is whether proxy_on works: if the remote env
and loopback check pass, the host is ok even when the local LaunchAgent is
stopped or crash-looping and an older tunnel still serves the port. Only when
that path fails does service state classify the cause: running but failed/warn,
stopped (no working tunnel), or none (no plist).

The magpie row shows local LaunchAgent service, tunnel forward, remote Magpie
readiness (installed/running/version and whether the remote `mac` provider
points at the tunnel), listening address, end-to-end GET /api/hello check
(200 with magpie identity), check time, and warnings (remote Magpie missing or
not running, provider missing/mismatch, exposed listener, tunnel port/upstream
mismatch). Magpie ok means the tunnel is reachable, remote Magpie is running,
and the provider points at the tunnel when detectable; an unknown provider does
not hard-fail. Reachable but remote not ready (or any warning) is warn; a
failed tunnel is fail. One combined read-only SSH probe per host covers both
channels when either service is installed; probes use --noproxy '*' and never
inherit ambient proxy settings. The title counts proxy and magpie separately.
Detailed statuses are green ✓ usable, red ✗ failed, yellow ! warning, dim ?
unchecked, off stopped, dim – no service. The all (and gpu) host
heading carries compact badges `· proxy <glyph> · magpie <glyph>`: ✓ usable,
! warning/partial (for example an exposed listener, or a Magpie tunnel that
works while remote Magpie is not ready), ✗ failed, … checking, – no usable
service. State is read once when the tool starts and again only on `r`
(reread local LaunchAgents and recheck installed services, including stopped
ones); there is no periodic local or network polling. The probe itself is
read-only.

In the interactive net view, select a (host, channel) row with ↑/↓ (or j/k),
then press i or Enter to install/repair, s to stop, or u to uninstall; keys
act only on the selected channel, and the confirmation names the channel.
Proxy actions install/repair proxy_on (per-host ~/.local/bin/ssh-<alias>
wrapper, local plist, managed remote proxy env/helper blocks); stop keeps plist
and remote config; uninstall removes the local plist plus managed remote
block/helpers. When already usable, proxy install/repair just verifies and
changes nothing (a running direct-ssh LaunchAgent is upgraded to the wrapper);
repair reuses a valid existing port when free or assigns a fresh one instead
of killing remote sessions. Magpie actions are local-only and never touch the
proxy channel or remote Magpie/provider/files: install/repair writes
~/.local/bin/ssh-magpie-<alias> and <magpie label>.<alias> forwarding the
configured remote port to the local Magpie upstream (logs under
~/.local/state/remote-state/logs: proxy-<label>.{{out,err}}.log / magpie-<alias>.{{out,err}}.log,
in a private 0700 directory with 0600 files); an already working tunnel (including
an existing direct-ssh plist) is verified without rewrite/restart, while a
running direct-ssh wrapper is upgraded. The port is fixed policy: it is never
changed silently; a preflight remote listener check fails with instructions to
stop the holder or set `magpie port <alias> <port>` and update the remote
provider manually. If the tunnel works but remote Magpie is not ready, install
returns a warning. Magpie stop disables and boots out the local LaunchAgent
keeping plist and wrapper; uninstall also removes the plist and managed
wrapper. After any action the tool rereads local state and runs the real
end-to-end check; a global busy lock and per-channel stale-result protection
apply until it finishes. Stop/uninstall are unavailable in one-shot/--json
output. See the README for the exact files and launchctl commands managed.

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
free-state = free, net-state = net, agent-state = agent.

`agent` shows one heading per host and three read-only facts lines: Magpie
(installed/version, running role, daemon unit and linger), the link (tunnel
port, remote provider `mac` root/key/model count) and agents (the four core
harnesses Claude Code, Pi, Codex and `agy`, plus any extra detected `magpie ls`
harnesses such as OpenCode; detected state and current model). Detection is
not connection: unchanged routes stay native, and nothing is wired by default.
Missing/mismatched
providers, empty model lists, stopped daemons and `linger off` are shown once
inline as facts; an extra warning line is appended only for state not visible
there, currently daemon proxy-env drift. The probe is read-only and runs once
at startup, again on `r` and after an operation; there is no periodic polling.

In every host-list view (all, gpu and agent) select a host with ↑/↓ (j/k) and
press Enter to open its host workspace, the collection of that host's detailed
panels. It starts on `overview`; in the agent board `a` opens the same
workspace on its `agent` section and `n` opens it directly on `net`. The
workspace has five sections: `overview`, `gpu`, `data`, `net` and `agent`.
Tab/←/→ cycle sections, 1-5 jump directly, Esc returns to the host list, and
r refreshes. Opening a workspace runs a full on-demand resource probe for that
host only and ignores partial collector results for it while open (the agent
board does not continuously poll GPU/disk state); outside the agent board the
workspace also fetches agent facts on demand on overview/agent, so every tab
works everywhere. Overview collects system, GPU, storage, net and agent
summaries, and on it g/d/n/a jump to the matching section. The
gpu section shows cards and top processes (s sort, +/- need, [ ] total); data
shows mounts and layout labels. The agent section lists the four core harnesses and any
extra `magpie ls` rows with transient checkboxes that start unchecked, the
detected state, the current model (read-only) and the model Apply would wire
if checked. Unchecked rows keep their current native or Magpie route; Magpie
does not connect every detected harness by default. Keys: Space toggles a
checkbox, m chooses a `mac/...`
model (default is the first `mac/auto/...`, else the first `mac/...` model),
a runs Apply, k opens the gateway-key menu, p opens the harness proxy panel
(Codex, agy, Claude Code), t opens `magpie tui` over SSH, u runs `magpie
update`, ↑/↓ selects an agent row. The harness proxy panel probes read-only on
open, defaults to Codex/agy, shows configured rows green, uses Space to set or
update and x to remove managed entries, and confirms before writing; it is
independent of Magpie wiring and does not require a tunnel health check. The
net section shows that
host's proxy and magpie channel cards and accepts the usual i/Enter, s and u
channel actions.

Apply is idempotent and only touches what is checked or inconsistent: it
ensures the Magpie tunnel through the existing net planner when needed,
installs the terminal Magpie build when missing, refreshes the user daemon
with a deliberately built environment (PATH includes ~/.local/bin and the
binary directory; proxy variables match the current remote proxy route or are
absent when direct), adds/updates remote provider `mac` to
http://127.0.0.1:<tunnel port>, refreshes its models, then installs and wires
only the checked agents. When a checked codex/claude agent is not installed
yet, Apply's confirmation also offers (p toggle, default on) to configure its
harness proxy after install using the configured remote port (no tunnel health
check). Unchecked agents are left untouched. `agy`
has no automated installer in Magpie and is reported as manual-only. If any
Apply/update step fails, its report shows the error, a note that completed
steps are not rolled back, and a secret-free manual continuation guide (`$KEY`
stands for a gateway secret passed on stdin); Ctrl-C in the report leaves the
TUI so the user can finish manually. Ctrl-C during Apply stops the local SSH
client and skips later scripts; a remote step already running may still finish
and partial changes remain. Installs never use sudo and download over HTTPS
only (curl --proto '=https' --tlsv1.2, private 0600 temp file); vendor
installer scripts (Magpie, Claude Code, Codex) are executed as published and
are not reviewed or pinned by remote-state. Pi uses bun, classic yarn (v1),
pnpm, then npm, and stops with an error when the npm global prefix is not
writable.

Gateway keys are created on this Mac with `magpie gateway-key add <name>` (the
secret is printed once), removed after confirmation with `magpie gateway-key
remove <id>` (local only; d/Delete on an existing key), or chosen from the
local `gateway-key list`; Magpie's CLI cannot reveal an existing secret, so
reusing an existing key requires pasting its secret. Secrets travel to the
remote only on stdin, are never put in argv, reports, notices, logs or config,
and are dropped on success; if Apply fails the chosen/newly-created secret is
retained in memory so the next Apply retries the same key, and it is cleared
on success, Update, closing the workspace or removing that key. When Apply
needs a key, a menu offers: create a key named after the host alias (default),
create with a custom name, or pick an existing key and paste its secret.
Pressing k opens the same menu for the next Apply.

All network-touching operations are proxy-first: when the remote proxy env from
the net channel is usable, installs, updates, downloads and model refreshes
use it and retry directly if the proxy route fails; otherwise they run directly
with inherited proxy variables explicitly unset. Gateway-key listing/creation/
removal and local provider calls stay on this Mac. The daemon unit is never left with
a temporary install proxy. `t` runs `magpie tui` with a TTY after temporarily
restoring the terminal; if the daemon is not active the TUI may install or
start Magpie's service on exit, so a confirmation warns first. The Magpie
update action asks for confirmation and restarts the remote Magpie.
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
      --config=PATH     local display config (pin/layouts/proxy/magpie)
      --debug           print SSH diagnostics into error text
      --no-color        disable ANSI colors (--color forces them)
      --width=N         override terminal width
      --timeout=SEC     SSH connect timeout (default {ct})
  -h, --help            this help
      --version         version

Environment:
  REMOTE_STATE_SSH_CONFIG    ssh_config path
  REMOTE_STATE_ROLES         role pattern file
  REMOTE_STATE_CONFIG        display config (pin/layouts/proxy/magpie)
  REMOTE_STATE_SSH           ssh executable (default: ssh)
  REMOTE_STATE_PIN           comma-separated aliases to put first
  REMOTE_STATE_CONNECT_TIMEOUT / REMOTE_STATE_PROBE_TIMEOUT
  REMOTE_STATE_INTERVAL / REMOTE_STATE_OFFLINE_RETRY / REMOTE_STATE_DISK_INTERVAL
  REMOTE_STATE_LAUNCH_AGENTS  override ~/Library/LaunchAgents (net services)
  REMOTE_STATE_LAUNCHCTL      launchctl executable (net services)
  NO_COLOR                   disable colors

Inspection connections are read-only and use BatchMode=yes,
ClearAllForwardings=yes and RequestTTY=no, so no port-forwarding rule from
ssh_config is activated and no remote session is killed. Writes happen only
after explicit confirmation in interactive views: net (LaunchAgent plist,
launchctl enable/disable, per-host wrapper script, managed remote proxy
env/helper blocks and local/remote Magpie service/provider/model actions),
agent (official installer/package-manager installs and magpie wiring for
checked agents only). Application configs and unrelated shell lines
are never touched. LaunchAgent logs live under ~/.local/state/remote-state/logs
(0700 dir, 0600 files) and Watch mode uses a private unique ControlMaster
directory under /tmp. Remote proxy.env is rewritten through symlinks atomically
with mode 0600. Interactive actions are not cross-host transactions: partial
failures are reported and not rolled back. Gateway-key actions are local.
One-shot and JSON output
never perform writes.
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

// Data model, role classification and formatting helpers.

use std::path::Path;
use std::time::Instant;

use crate::agent::AgentState;
use crate::ext::ExtData;
use crate::local::HostLayout;
use crate::magpie::MagpieState;
use crate::proxy::ProxyState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    All,
    Gpu,
    Data,
    /// Local reverse-SSH proxy services and end-to-end proxy reachability.
    Net,
    /// Magpie and coding-agent status on each host, with per-host Apply.
    Agent,
    /// A view supplied by an installed extension.
    Custom(&'static str),
}

impl View {
    pub fn parse(s: &str) -> Option<View> {
        match s {
            "all" => Some(View::All),
            "gpu" => Some(View::Gpu),
            "data" => Some(View::Data),
            "net" | "network" | "proxy" => Some(View::Net),
            "agent" | "agents" => Some(View::Agent),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    System,
    Code,
    Data,
    Shared,
    Other,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::Code => "code",
            Role::Data => "data",
            Role::Shared => "shared",
            Role::Other => "other",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HostInfo {
    pub hostname: String,
    pub kernel: String,
    pub nproc: i64,
    pub load: [f64; 3],
    pub uptime: i64,
    pub mem_total: i64, // kB
    pub mem_avail: i64, // kB
}

#[derive(Clone, Debug, Default)]
pub struct Gpu {
    pub index: i64,
    pub name: String,
    pub util: i64,      // percent, -1 unknown
    pub mem_used: i64,  // MiB
    pub mem_total: i64, // MiB
    pub temp: i64,
    pub power: f64, // W
    pub shared: bool,
    /// Effective VRAM a new job may use when an extension provides a stronger
    /// availability figure than raw hardware-free VRAM. `None` means raw free.
    pub usable_mib: Option<i64>,
    /// Backend-reported capacity, when it differs from hardware total.
    pub capacity_mib: i64,
    /// Backend-reported peak amount already held for future allocations.
    pub reserved_mib: i64,
    /// Effective capacity usable right now (before any future window).
    pub usable_now_mib: Option<i64>,
    /// The backend requires an explicit allocation before this card can be
    /// used, so the job-size bounds below apply.
    pub allocation_required: bool,
    /// Lower/upper job-size bounds for a card that requires an allocation
    /// (MiB, 0 = no bound).
    pub min_job_mib: i64,
    pub max_job_mib: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub pid: i64,
    pub user: String,
    pub mem: i64, // MiB
    pub cmd: String,
    /// Card index this process uses, or -1 when the mapping is unavailable.
    pub gpu: i64,
    /// Docker/containerd container id, or "-" for a host process.
    pub container_id: String,
    /// Container name when Docker exposes it, else "-".
    pub container: String,
    /// Seconds this process has been running, or -1 when the probe could not
    /// read its start time. Used only to break equal-memory ties in the
    /// container rollup: longer-running work is the more stable occupant.
    pub runtime_secs: i64,
}

impl Proc {
    /// The most useful owner label: a container name, then a short container
    /// id, then the Unix user. Inside a container `user` is usually root, so it
    /// is deliberately last.
    pub fn owner(&self) -> String {
        if self.container != "-" && !self.container.is_empty() {
            self.container.clone()
        } else if self.container_id != "-" && !self.container_id.is_empty() {
            let id = &self.container_id;
            format!("container {}", &id[..id.len().min(12)])
        } else if self.user != "-" && !self.user.is_empty() {
            self.user.clone()
        } else {
            "?".into()
        }
    }

    /// Self-describing owner label used by tests and the compact row helpers.
    #[cfg(test)]
    pub fn owner_label(&self) -> String {
        if self.container != "-" && !self.container.is_empty() {
            format!("container {}", self.container)
        } else if self.container_id != "-" && !self.container_id.is_empty() {
            let id = &self.container_id;
            format!("container {}", &id[..id.len().min(12)])
        } else if self.user != "-" && !self.user.is_empty() {
            format!("user {}", self.user)
        } else {
            "unknown".into()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Fs {
    pub mount: String,
    pub fstype: String,
    pub source: String,
    pub size: i64,  // kB
    pub used: i64,  // kB
    pub avail: i64, // kB
}

impl Fs {
    pub fn pct(&self) -> i64 {
        pct_of(self.used, self.size)
    }
}

// ---------------------------------------------------------------- probe status

/// One independently-collectable part of a host snapshot. Display and
/// derivation must read this, never infer it from a warning string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    System,
    Gpu,
    Processes,
    Storage,
    Transport,
}

impl Domain {
    pub fn as_str(self) -> &'static str {
        match self {
            Domain::System => "system",
            Domain::Gpu => "gpu",
            Domain::Processes => "processes",
            Domain::Storage => "storage",
            Domain::Transport => "transport",
        }
    }
}

/// State of one collected domain in the current snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DomainState {
    /// The request completed and the returned set is complete (an empty set is
    /// a valid fact: zero GPUs, zero mounts).
    Ok,
    /// Some data arrived, but the domain was not fully collected.
    Partial,
    /// The host does not have this capability (for example no `nvidia-smi`).
    Unsupported,
    /// This view/request did not ask for the domain.
    Skipped,
    /// No trustworthy current result: transport timeout, tool error, parse
    /// failure, or the section never closed.
    #[default]
    Unknown,
}

impl DomainState {
    pub fn as_str(self) -> &'static str {
        match self {
            DomainState::Ok => "ok",
            DomainState::Partial => "partial",
            DomainState::Unsupported => "unsupported",
            DomainState::Skipped => "skipped",
            DomainState::Unknown => "unknown",
        }
    }

    pub fn is_ok(self) -> bool {
        self == DomainState::Ok
    }

    pub fn has_data(self) -> bool {
        matches!(self, DomainState::Ok | DomainState::Partial)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarningKind {
    Timeout,
    Partial,
    Error,
    Unsupported,
    Other,
}

impl WarningKind {
    pub fn as_str(self) -> &'static str {
        match self {
            WarningKind::Timeout => "timeout",
            WarningKind::Partial => "partial",
            WarningKind::Error => "error",
            WarningKind::Unsupported => "unsupported",
            WarningKind::Other => "warning",
        }
    }
}

/// Structured non-fatal probe problem. `domain` decides where it belongs and
/// `target` names the precise object (a mount, a tool) when there is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeWarning {
    pub domain: Domain,
    pub kind: WarningKind,
    pub target: Option<String>,
    pub message: String,
}

impl ProbeWarning {
    pub fn new(domain: Domain, kind: WarningKind, message: impl Into<String>) -> Self {
        Self {
            domain,
            kind,
            target: None,
            message: message.into(),
        }
    }

    /// Human-readable one-line form. It is generated from structured fields;
    /// no logic ever parses it back.
    pub fn text(&self) -> String {
        format!("{}: {}", self.domain.as_str(), self.message)
    }
}

/// Per-domain state and warnings for the current online snapshot.
#[derive(Clone, Debug)]
pub struct ProbeStatus {
    pub system: DomainState,
    pub gpu: DomainState,
    pub processes: DomainState,
    pub storage: DomainState,
    pub warnings: Vec<ProbeWarning>,
    /// Extension-owned domain state and probe metadata.
    pub ext: Option<ExtData>,
}

impl Default for ProbeStatus {
    fn default() -> Self {
        Self {
            system: DomainState::Unknown,
            gpu: DomainState::Unknown,
            processes: DomainState::Unknown,
            storage: DomainState::Unknown,
            warnings: Vec::new(),
            ext: None,
        }
    }
}

impl ProbeStatus {
    /// True when every domain has a definite result. `Skipped` and
    /// `Unsupported` are complete answers; `Unknown`/`Partial` are not.
    /// Warnings do not make a snapshot incomplete: a mount that timed out is
    /// still a known storage domain with a partial warning.
    pub fn complete(&self) -> bool {
        crate::ext::get().probe_complete(self)
    }

    /// Generic completeness check over the built-in domains only.
    pub fn standard_complete(&self) -> bool {
        let ok = |s: DomainState| {
            matches!(
                s,
                DomainState::Ok | DomainState::Skipped | DomainState::Unsupported
            )
        };
        ok(self.system) && ok(self.gpu) && ok(self.processes) && ok(self.storage)
    }

    pub fn warning_texts(&self) -> Vec<String> {
        self.warnings.iter().map(ProbeWarning::text).collect()
    }
}

/// One container (or one standalone process) on a single GPU. The renderer
/// shows at most two of these per card; capacity/derivation never depends on
/// attribution, so an unavailable Docker name only removes detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcGroup {
    pub key: String,
    pub label: String,
    pub mem: i64,
    pub pid: Option<i64>,
    pub processes: usize,
    pub runtime_secs: i64,
}

impl ProcGroup {
    pub fn owner_label(&self) -> String {
        if self.processes > 1 {
            format!("{} ({} procs)", self.label, self.processes)
        } else {
            self.label.clone()
        }
    }
}

/// Roll compute processes up by container. Processes without a container id
/// are individual groups. `floor` drops noise such as Xorg. Sorting is by
/// memory, then longer runtime, then a stable label so equal-memory rows do
/// not flicker between refreshes.
pub fn proc_groups(procs: &[Proc], gpu: i64, floor: i64) -> Vec<ProcGroup> {
    use std::collections::BTreeMap;

    let mut groups: BTreeMap<String, ProcGroup> = BTreeMap::new();
    for p in procs.iter().filter(|p| p.gpu == gpu && p.mem >= floor) {
        let (key, label) = if !p.container_id.is_empty() && p.container_id != "-" {
            let id = &p.container_id;
            let short = &id[..id.len().min(12)];
            let label = if !p.container.is_empty() && p.container != "-" {
                format!("container {}", p.container)
            } else {
                format!("container {short}")
            };
            (format!("c:{id}"), label)
        } else if !p.container.is_empty() && p.container != "-" {
            (
                format!("c:{}", p.container),
                format!("container {}", p.container),
            )
        } else if !p.user.is_empty() && p.user != "-" {
            (format!("p:{}", p.pid), format!("user {}", p.user))
        } else {
            (format!("p:{}", p.pid), format!("pid {}", p.pid))
        };
        groups
            .entry(key.clone())
            .and_modify(|g| {
                g.mem += p.mem;
                g.processes += 1;
                g.runtime_secs = g.runtime_secs.max(p.runtime_secs);
                if g.pid.is_some() && g.pid != Some(p.pid) {
                    g.pid = None;
                }
            })
            .or_insert(ProcGroup {
                key,
                label,
                mem: p.mem,
                pid: Some(p.pid),
                processes: 1,
                runtime_secs: p.runtime_secs.max(0),
            });
    }
    let mut out: Vec<ProcGroup> = groups.into_values().collect();
    out.sort_by(|a, b| {
        b.mem
            .cmp(&a.mem)
            .then_with(|| b.runtime_secs.cmp(&a.runtime_secs))
            .then_with(|| a.label.cmp(&b.label))
    });
    out
}

#[derive(Clone, Debug)]
pub struct Host {
    pub alias: String,
    pub online: bool,
    pub tried: bool,
    pub error: Option<String>,
    pub info: Option<HostInfo>,
    pub gpus: Vec<Gpu>,
    pub procs: Vec<Proc>,
    pub fs: Vec<Fs>,
    /// Wall time of the last successful probe, for the sample-age marker only.
    /// Missing domains are never backfilled from an earlier sample.
    pub sampled_at: Option<Instant>,
    /// Duration of the last probe, in milliseconds.
    pub probe_ms: u64,
    /// Per-domain state and structured warnings for this snapshot. Every view
    /// and derived count reads this; nothing infers a domain state from
    /// warning text or a single global flag.
    pub probe: ProbeStatus,
    /// Optional local labels for the paths that matter on this host.
    pub layout: Option<HostLayout>,
    /// Local reverse-proxy service and its last read-only reachability check.
    pub proxy: Option<ProxyState>,
    /// Local Magpie tunnel service and its last read-only reachability check.
    pub magpie: Option<MagpieState>,
    /// Magpie/agent workspace state for the `agent` view (probed on demand).
    pub agent: Option<AgentState>,
    /// Opaque extension payload (for example a site-specific snapshot).
    pub ext: Option<ExtData>,
}

impl Host {
    pub fn new(alias: String) -> Host {
        Host {
            alias,
            online: false,
            tried: false,
            error: None,
            info: None,
            gpus: Vec::new(),
            procs: Vec::new(),
            fs: Vec::new(),
            sampled_at: None,
            probe_ms: 0,
            probe: ProbeStatus::default(),
            layout: None,
            proxy: None,
            magpie: None,
            agent: None,
            ext: None,
        }
    }

    /// Display name for this host. The alias from ssh_config is the identity.
    pub fn label(&self) -> String {
        self.alias.clone()
    }

    /// Mark the host unreachable. No historical value from a previous sample is
    /// kept: an offline host displays only that it is offline. Local service
    /// states (proxy/magpie) are not remote facts and are left alone.
    pub fn mark_offline(&mut self, err: String) {
        self.online = false;
        self.tried = true;
        self.error = Some(err);
        self.info = None;
        self.gpus.clear();
        self.procs.clear();
        self.fs.clear();
        self.ext = None;
        self.agent = None;
        self.sampled_at = None;
        self.probe = ProbeStatus::default();
    }

    /// A GPU capacity judgment may only be made when the GPU domain answered
    /// completely. Unrelated failures (storage, Docker, proxy) never make
    /// GPU capacity unknown, and an empty GPU list that is `Ok` is a real fact.
    pub fn gpu_capacity_known(&self) -> bool {
        self.online && self.probe.gpu.is_ok()
    }

    /// Number of GPUs that can take new work right now, by utilization only.
    /// Memory fullness is a capacity fact, not part of "idle".
    pub fn idle_gpus(&self) -> usize {
        if !self.gpu_capacity_known() {
            return 0;
        }
        self.gpus
            .iter()
            .filter(|g| headroom(g) == Headroom::Idle)
            .count()
    }

    pub fn ram(&self) -> Option<(i64, i64, i64)> {
        let info = self.info.as_ref()?;
        if info.mem_total <= 0 {
            return None;
        }
        let used = (info.mem_total - info.mem_avail).max(0);
        Some((
            used / 1048576,
            info.mem_total / 1048576,
            pct_of(used, info.mem_total),
        ))
    }
}

// ------------------------------------------------------------------- roles --

#[derive(Clone, Debug)]
pub struct Roles {
    rules: Vec<(Role, String)>,
}

impl Roles {
    pub fn load(path: &Path) -> Roles {
        let mut rules = Vec::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let mut it = line.splitn(2, char::is_whitespace);
                let role = match it.next() {
                    Some("system") => Role::System,
                    Some("code") => Role::Code,
                    Some("data") => Role::Data,
                    Some("shared") | Some("nas") => Role::Shared,
                    Some("other") => Role::Other,
                    _ => continue,
                };
                let pat = it.next().map(str::trim).unwrap_or("");
                if pat.is_empty() {
                    continue;
                }
                rules.push((role, pat.to_string()));
            }
        }
        for (role, pat) in [
            (Role::System, "/"),
            (Role::Code, "/codes*"),
            (Role::Code, "/code"),
            (Role::Code, "/workspace*"),
            (Role::Code, "/home*"),
            (Role::Code, "/users*"),
            (Role::Code, "/root*"),
            (Role::Code, "/personal*"),
            (Role::Data, "/data*"),
            (Role::Shared, "/nas*"),
            (Role::Data, "/mnt"),
            (Role::Data, "/mnt/*"),
            (Role::Data, "/datasets*"),
            (Role::Data, "/scratch*"),
            (Role::Data, "/ssd*"),
            (Role::Data, "/storage*"),
        ] {
            rules.push((role, pat.to_string()));
        }
        Roles { rules }
    }

    pub fn classify(&self, mount: &str) -> Role {
        for (role, pat) in &self.rules {
            if glob_match(pat, mount) {
                return *role;
            }
        }
        Role::Other
    }

    /// Network filesystems are shared resources: they must never be summed
    /// into a host's local DATA total.
    pub fn classify_fs(&self, f: &Fs) -> Role {
        let ft = f.fstype.to_ascii_lowercase();
        if ft.starts_with("nfs")
            || matches!(ft.as_str(), "cifs" | "smb3" | "smbfs" | "9p")
            || f.mount.starts_with("/nas")
        {
            return Role::Shared;
        }
        self.classify(&f.mount)
    }
}

/// Shell-ish glob: `*` (any run), `?` (one char). Character classes are rare
/// in mount patterns and are treated literally.
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ------------------------------------------------------------- host order --
// Display preference, not configuration: the host list itself always comes
// from ssh_config. Numeric aliases sort 99xx before 60xx, ascending within
// each series; every other alias sorts by name. Aliases named by `--pin` (or
// `REMOTE_STATE_PIN`) always lead, in the order given.
fn host_sort_key(name: &str, pins: &[String]) -> (u8, u64, String) {
    if let Some(pos) = pins
        .iter()
        .position(|p| p.trim().eq_ignore_ascii_case(name))
    {
        return (0, pos as u64, String::new());
    }
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
        let n = name.parse::<u64>().unwrap_or(u64::MAX);
        let group = if name.starts_with("99") {
            1
        } else if name.starts_with("60") {
            2
        } else {
            3
        };
        return (group, n, String::new());
    }
    (4, 0, name.to_ascii_lowercase())
}

pub fn order_hosts(names: Vec<String>, pins: &[String]) -> Vec<String> {
    let mut rows: Vec<(u8, u64, String, usize, String)> = names
        .into_iter()
        .enumerate()
        .map(|(i, n)| {
            let (g, num, key) = host_sort_key(&n, pins);
            (g, num, key, i, n)
        })
        .collect();
    rows.sort_by(|a, b| (a.0, a.1, &a.2, a.3).cmp(&(b.0, b.1, &b.2, b.3)));
    rows.into_iter().map(|(_, _, _, _, n)| n).collect()
}

// ------------------------------------------------------------------ filter --

/// Case-insensitive substring match used by `--filter`, `--exclude` and the
/// interactive `/` prompt. A host matches when the pattern appears in its
/// alias, remote hostname, a GPU model or a mounted path.
pub fn host_matches(h: &Host, pattern: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() {
        return false;
    }
    let p = p.to_ascii_lowercase();
    let hit = |s: &str| s.to_ascii_lowercase().contains(&p);
    hit(&h.alias)
        || h.info.as_ref().is_some_and(|i| hit(&i.hostname))
        || h.gpus.iter().any(|g| hit(&g.name))
        || h.fs.iter().any(|f| hit(&f.mount))
}

/// Apply the include/exclude filters to one host. An empty include pattern
/// means "everything"; any matching exclude pattern hides the host.
pub fn host_visible(h: &Host, include: &Option<String>, exclude: &[String]) -> bool {
    if let Some(p) = include.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        if !host_matches(h, p) {
            return false;
        }
    }
    !exclude
        .iter()
        .map(|p| p.trim())
        .any(|p| !p.is_empty() && host_matches(h, p))
}

// --------------------------------------------------------------- aggregation --

/// Collapse bind mounts that share a source. Prefer "/", then /mnt*, then the
/// shortest mountpoint.
pub fn dedup_fs(fs: &[Fs]) -> Vec<Fs> {
    let mut out: Vec<Fs> = Vec::new();
    let mut ranks: Vec<usize> = Vec::new();
    for f in fs {
        let rank = if f.mount == "/" {
            0
        } else if f.mount == "/mnt" || f.mount.starts_with("/mnt/") {
            1
        } else {
            2 + f.mount.len()
        };
        // A bound mount normally has a source device; when the probe could not
        // read one, the mount point is the only identity available. Treating
        // empty sources as equal would collapse every such mount into one.
        let pos = out.iter().position(|o| {
            if f.source.is_empty() {
                o.mount == f.mount
            } else {
                o.source == f.source
            }
        });
        match pos {
            None => {
                out.push(f.clone());
                ranks.push(rank);
            }
            Some(i) => {
                if rank < ranks[i] {
                    out[i] = f.clone();
                    ranks[i] = rank;
                }
            }
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct RoleAgg {
    pub free: i64,
    pub worst_pct: i64,
    pub mounts: usize,
}

pub fn role_agg(fs: &[Fs], roles: &Roles, want: Role) -> Option<RoleAgg> {
    let mut agg = RoleAgg::default();
    for f in fs {
        if roles.classify_fs(f) == want {
            agg.free += f.avail.max(0);
            agg.worst_pct = agg.worst_pct.max(f.pct());
            agg.mounts += 1;
        }
    }
    if agg.mounts == 0 {
        None
    } else {
        Some(agg)
    }
}

fn gpu_name_key(g: &Gpu) -> String {
    short_model(&g.name).to_ascii_lowercase()
}

pub fn gpu_free_mib(g: &Gpu) -> Option<i64> {
    if !g.shared && g.mem_total > 0 {
        Some((g.mem_total - g.mem_used.max(0)).max(0))
    } else {
        None
    }
}

/// VRAM this card can hand to a new job right now.
pub fn gpu_avail_mib(g: &Gpu) -> Option<i64> {
    match (g.usable_mib, gpu_free_mib(g)) {
        // An extension-provided usability limit is not a promise that the
        // memory is physically empty; hardware-free VRAM is the harder
        // constraint, so take the smaller of the two.
        (Some(b), Some(free)) => Some(b.max(0).min(free)),
        (Some(b), None) => Some(b.max(0)),
        (None, free) => free,
    }
}

/// A job requirement. `cards == 1` means one card with at least `free_mib`
/// free; larger values mean that many cards on the same host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
    pub cards: usize,
    pub free_mib: i64,
}

/// Compute headroom from utilization alone. Free VRAM is the hard constraint;
/// utilization is the soft signal (a card at 100% will accept memory but will
/// slow the job down).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Headroom {
    Idle,
    Warm,
    Busy,
    Unknown,
}

pub fn headroom(g: &Gpu) -> Headroom {
    if g.util < 0 {
        Headroom::Unknown
    } else if g.util < 10 {
        Headroom::Idle
    } else if g.util <= 75 {
        Headroom::Warm
    } else {
        Headroom::Busy
    }
}

/// Free VRAM if this card satisfies the memory requirement (and optional
/// utilization ceiling). Shared-memory Jetsons are excluded: their free
/// "VRAM" is system RAM and cannot be compared with a discrete card.
pub fn gpu_fits(g: &Gpu, need: &Need, max_util: Option<i64>) -> Option<i64> {
    if g.shared {
        return None;
    }
    let free = gpu_avail_mib(g)?;
    if free < need.free_mib {
        return None;
    }
    if g.allocation_required {
        if g.min_job_mib > 0 && need.free_mib < g.min_job_mib {
            return None;
        }
        if g.max_job_mib > 0 && need.free_mib > g.max_job_mib {
            return None;
        }
    }
    if let Some(mu) = max_util {
        if g.util < 0 || g.util > mu {
            return None;
        }
    }
    Some(free)
}

pub struct FitGroup<'a> {
    pub model: String,
    pub cards: Vec<&'a Gpu>,
}

fn group_max_free(cards: &[&Gpu]) -> i64 {
    cards
        .iter()
        .filter_map(|g| gpu_avail_mib(g))
        .max()
        .unwrap_or(0)
}

/// Cards that can satisfy `need`, grouped by model when a multi-card job
/// requires identical cards. Groups are sorted so the most usable candidate is
/// first: enough non-busy cards (or enough within `max_util`), then enough
/// cards at all, then idle count, group size and free VRAM. Within a group,
/// idle cards come before warm/busy ones.
pub fn fit_groups<'a>(
    h: &'a Host,
    need: &Need,
    max_util: Option<i64>,
    same_model: bool,
) -> Vec<FitGroup<'a>> {
    let mut rows: Vec<(&Gpu, i64)> = h
        .gpus
        .iter()
        .filter_map(|g| gpu_fits(g, need, max_util).map(|free| (g, free)))
        .collect();
    rows.sort_by(|a, b| {
        headroom(a.0)
            .cmp(&headroom(b.0))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.index.cmp(&b.0.index))
    });

    if need.cards <= 1 || !same_model {
        return vec![FitGroup {
            model: String::new(),
            cards: rows.into_iter().map(|(g, _)| g).collect(),
        }];
    }

    let mut groups: Vec<FitGroup> = Vec::new();
    for (g, _) in rows {
        let model = short_model(&g.name);
        match groups.iter_mut().find(|gr| gr.model == model) {
            Some(gr) => gr.cards.push(g),
            None => groups.push(FitGroup {
                model,
                cards: vec![g],
            }),
        }
    }
    let ready = |cards: &[&Gpu]| {
        if max_util.is_some() {
            cards.len()
        } else {
            cards
                .iter()
                .filter(|g| matches!(headroom(g), Headroom::Idle | Headroom::Warm))
                .count()
        }
    };
    groups.sort_by(|a, b| {
        let a_fit = a.cards.len() >= need.cards && ready(&a.cards) >= need.cards;
        let b_fit = b.cards.len() >= need.cards && ready(&b.cards) >= need.cards;
        let a_mem = a.cards.len() >= need.cards;
        let b_mem = b.cards.len() >= need.cards;
        b_fit
            .cmp(&a_fit)
            .then_with(|| b_mem.cmp(&a_mem))
            .then_with(|| ready(&b.cards).cmp(&ready(&a.cards)))
            .then_with(|| b.cards.len().cmp(&a.cards.len()))
            .then_with(|| group_max_free(&b.cards).cmp(&group_max_free(&a.cards)))
            .then_with(|| a.model.cmp(&b.model))
    });
    groups
}

/// Number of cards in a group that are acceptable as "ready to receive work".
/// With an explicit utilization ceiling every candidate already satisfies it;
/// otherwise only idle-or-warm cards count and a busy card is a soft warning.
pub fn group_ready(cards: &[&Gpu], max_util: Option<i64>) -> usize {
    if max_util.is_some() {
        cards.len()
    } else {
        cards
            .iter()
            .filter(|g| matches!(headroom(g), Headroom::Idle | Headroom::Warm))
            .count()
    }
}

/// A group satisfies a job when it has enough cards and enough of them are
/// ready (see [`group_ready`]). This is the single definition used by the UI,
/// `--check` and the JSON consumers.
pub fn group_fits(g: &FitGroup, need: &Need, max_util: Option<i64>) -> bool {
    g.cards.len() >= need.cards && group_ready(&g.cards, max_util) >= need.cards
}

/// An even split of one host's free VRAM across the smallest set of cards that
/// covers a total job requirement. Each part is `(gpu index, MiB taken)`, and
/// each card is used at most once. Cards are considered idle first, then
/// warm/busy, then by free VRAM, so an idle card is used before a busier one
/// with slightly more room. `max_util` excludes saturated cards entirely.
#[derive(Clone, Debug, Default)]
pub struct TotalPlan {
    pub parts: Vec<(i64, i64)>,
    pub available: i64,
}

impl TotalPlan {
    pub fn allocated(&self) -> i64 {
        self.parts.iter().map(|(_, mib)| *mib).sum()
    }
}

pub fn total_plan(h: &Host, total_mib: i64, max_util: Option<i64>) -> TotalPlan {
    let mut cards: Vec<(&Gpu, i64)> = h
        .gpus
        .iter()
        .filter(|g| match max_util {
            Some(mu) => g.util >= 0 && g.util <= mu,
            None => true,
        })
        .filter_map(|g| gpu_avail_mib(g).map(|free| (g, free)))
        .filter(|(_, free)| *free > 0)
        .collect();
    cards.sort_by(|a, b| {
        headroom(a.0)
            .cmp(&headroom(b.0))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.index.cmp(&b.0.index))
    });

    let available = cards.iter().map(|(_, free)| *free).sum();
    if total_mib <= 0 {
        return TotalPlan {
            parts: Vec::new(),
            available,
        };
    }

    // Use the smallest number of cards that can cover the total, then spread the
    // total as evenly as their free VRAM allows (48G+48G becomes 40G+40G rather
    // than 48G+32G). Cards that hit their free limit hand the rest to the others.
    let need = total_mib.min(available);
    let mut cards_used = cards.len();
    let mut acc = 0;
    for (i, (_, free)) in cards.iter().enumerate() {
        acc += free;
        if acc >= need {
            cards_used = i + 1;
            break;
        }
    }
    let mut alloc = vec![0i64; cards.len()];
    let mut remaining = need;
    while remaining > 0 {
        let active: Vec<usize> = (0..cards_used).filter(|&i| alloc[i] < cards[i].1).collect();
        if active.is_empty() {
            break;
        }
        let n = active.len() as i64;
        let share = (remaining + n - 1) / n;
        for i in active {
            if remaining == 0 {
                break;
            }
            let add = share.min(cards[i].1 - alloc[i]).min(remaining);
            alloc[i] += add;
            remaining -= add;
        }
    }
    let parts = cards
        .iter()
        .zip(alloc)
        .filter(|(_, taken)| *taken > 0)
        .map(|((g, _), taken)| (g.index, taken))
        .collect();
    TotalPlan { parts, available }
}

/// `40G` for one card, `4×40G` for a multi-card job.
pub fn need_label(need: &Need) -> String {
    if need.cards <= 1 {
        size_mib(need.free_mib)
    } else {
        format!("{}×{}", need.cards, size_mib(need.free_mib))
    }
}

/// Card order for display. By default cards are grouped by model name and then
/// physical index, which is stable and mirrors nvidia-smi. With `by_free`, the
/// card with the most free VRAM comes first, so the first row of each host is
/// the one that still has room. Shared-memory devices (Jetson) have no VRAM
/// figure; they sort by engine utilization instead.
pub fn sorted_gpus(gpus: &[Gpu], by_free: bool) -> Vec<&Gpu> {
    let mut out: Vec<&Gpu> = gpus.iter().collect();
    if by_free {
        out.sort_by(|a, b| {
            let ka = (gpu_name_key(a), a.index);
            let kb = (gpu_name_key(b), b.index);
            match (gpu_avail_mib(a), gpu_avail_mib(b)) {
                (Some(fa), Some(fb)) => fb.cmp(&fa).then(ka.cmp(&kb)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                // Both are shared-memory devices: least busy first.
                (None, None) => a.util.cmp(&b.util).then(ka.cmp(&kb)),
            }
        });
    } else {
        out.sort_by(|a, b| {
            gpu_name_key(a)
                .cmp(&gpu_name_key(b))
                .then_with(|| a.index.cmp(&b.index))
        });
    }
    out
}

// --------------------------------------------------------------- formatting --

pub fn pct_of(used: i64, total: i64) -> i64 {
    if total > 0 {
        (used.max(0) * 100 + total / 2) / total
    } else {
        0
    }
}

pub fn human_kb(k: i64) -> String {
    if k >= 1073741824 {
        format!("{}.{}T", k / 1073741824, (k % 1073741824) * 10 / 1073741824)
    } else if k >= 1048576 {
        format!("{}G", k / 1048576)
    } else if k >= 1024 {
        format!("{}M", k / 1024)
    } else {
        format!("{}K", k.max(0))
    }
}

/// Human-readable size for a MiB value, reusing the kB formatter.
pub fn size_mib(m: i64) -> String {
    human_kb(m.max(0).saturating_mul(1024))
}

pub fn mib_g(m: i64) -> String {
    if m >= 10240 {
        format!("{}G", m / 1024)
    } else if m >= 100 {
        format!("{}.{}G", m / 1024, (m % 1024) * 10 / 1024)
    } else {
        "0G".to_string()
    }
}

pub fn short_model(name: &str) -> String {
    let mut s = name.to_string();
    for p in ["NVIDIA ", "GeForce ", "Quadro ", " (nvgpu)", "-PCIe"] {
        s = s.replace(p, "");
    }
    // strip -SXM<digits>
    while let Some(pos) = s.find("-SXM") {
        let rest = &s[pos + 4..];
        let n = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        s.replace_range(pos..pos + 4 + n, "");
    }
    // 80GB -> 80G
    if s.contains("GB") {
        let mut out = String::with_capacity(s.len());
        let bytes: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 'G' && i + 1 < bytes.len() && bytes[i + 1] == 'B' {
                out.push('G');
                i += 2;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        s = out;
    }
    // "A100-40" -> "A100 40"
    let mut out = String::with_capacity(s.len());
    let cs: Vec<char> = s.chars().collect();
    for i in 0..cs.len() {
        if cs[i] == '-'
            && i > 0
            && cs[i - 1].is_ascii_alphanumeric()
            && i + 1 < cs.len()
            && cs[i + 1].is_ascii_digit()
        {
            out.push(' ');
        } else {
            out.push(cs[i]);
        }
    }
    out.trim().to_string()
}

pub fn num(s: &str) -> i64 {
    s.trim().parse::<i64>().unwrap_or(-1)
}

pub fn fnum(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(-1.0)
}

pub fn fit(s: &str, w: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    if w == 0 {
        return String::new();
    }
    if s.width() <= w {
        return s.to_string();
    }
    if w <= 3 {
        return s.chars().take(w).collect();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > w - 3 {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push_str("...");
    out
}

pub fn pad(s: &str, w: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let n = w.saturating_sub(s.width());
    format!("{}{}", s, " ".repeat(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("/data*", "/data0"));
        assert!(glob_match("/mnt/*", "/mnt/mac"));
        assert!(!glob_match("/mnt/*", "/mnt"));
        assert!(glob_match("/", "/"));
        assert!(glob_match("/codes*", "/codes"));
    }

    #[test]
    fn models() {
        assert_eq!(short_model("NVIDIA A100-SXM4-80GB"), "A100 80G");
    }

    #[test]
    fn host_order_with_pins() {
        let got = order_hosts(
            vec![
                "6099".into(),
                "alpha".into(),
                "9998".into(),
                "9910".into(),
                "6098".into(),
                "beta".into(),
            ],
            &["6098".into()],
        );
        assert_eq!(got, vec!["6098", "9910", "9998", "6099", "alpha", "beta"]);

        // Without pins the numeric rule is the only ordering input.
        let got = order_hosts(vec!["6099".into(), "9998".into()], &[]);
        assert_eq!(got, vec!["9998", "6099"]);
    }

    #[test]
    fn filters_match_alias_hostname_gpu_and_mount() {
        let mut h = Host::new("gpu-a".into());
        h.online = true;
        h.info = Some(HostInfo {
            hostname: "node-17.cluster".into(),
            ..Default::default()
        });
        h.gpus = vec![Gpu {
            index: 0,
            name: "NVIDIA A100-SXM4-80GB".into(),
            ..Default::default()
        }];
        h.fs = vec![Fs {
            mount: "/scratch".into(),
            ..Default::default()
        }];

        assert!(host_visible(&h, &None, &[]));
        assert!(host_visible(&h, &Some("GPU-A".into()), &[]));
        assert!(host_visible(&h, &Some("node-17".into()), &[]));
        assert!(host_visible(&h, &Some("a100".into()), &[]));
        assert!(host_visible(&h, &Some("/scratch".into()), &[]));
        assert!(!host_visible(&h, &Some("h100".into()), &[]));
        assert!(!host_visible(&h, &None, &["cluster".into()]));
        assert!(!host_visible(&h, &Some("gpu-a".into()), &["gpu-a".into()]));
    }

    #[test]
    fn view_aliases() {
        assert_eq!(View::parse("free"), None);
        assert_eq!(View::parse("net"), Some(View::Net));
        assert_eq!(View::parse("network"), Some(View::Net));
        assert_eq!(View::parse("proxy"), Some(View::Net));
        assert_eq!(View::parse("agent"), Some(View::Agent));
        assert_eq!(View::parse("agents"), Some(View::Agent));
    }

    #[test]
    fn gpu_order_name_and_free() {
        let mk = |index, name: &str, used| Gpu {
            index,
            name: name.into(),
            mem_used: used,
            mem_total: 80000,
            util: 0,
            ..Default::default()
        };
        let gpus = vec![
            mk(0, "NVIDIA A100-SXM4-80GB", 70000),
            mk(1, "NVIDIA A800-SXM4-80GB", 10000),
            mk(2, "NVIDIA H100-SXM4-80GB", 20000),
        ];
        let names: Vec<i64> = sorted_gpus(&gpus, false).iter().map(|g| g.index).collect();
        assert_eq!(names, vec![0, 1, 2]);
        let free: Vec<i64> = sorted_gpus(&gpus, true).iter().map(|g| g.index).collect();
        assert_eq!(free, vec![1, 2, 0]);
    }

    #[test]
    fn job_fit_prefers_idle_groups_and_honours_util_ceiling() {
        let mk = |index, name: &str, util, used| Gpu {
            index,
            name: name.into(),
            util,
            mem_used: used,
            mem_total: 80000,
            ..Default::default()
        };
        let mut host = Host::new("test".into());
        host.gpus = vec![
            mk(0, "NVIDIA A100-SXM4-80GB", 95, 40000),
            mk(1, "NVIDIA A100-SXM4-80GB", 95, 40000),
            mk(2, "NVIDIA A100-SXM4-80GB", 95, 40000),
            mk(3, "NVIDIA A100-SXM4-80GB", 95, 40000),
            mk(4, "NVIDIA A800-SXM4-80GB", 0, 40000),
            mk(5, "NVIDIA A800-SXM4-80GB", 0, 40000),
        ];
        let need = Need {
            cards: 2,
            free_mib: 40000,
        };

        // Four busy A100s outnumber two idle A800s, but the idle group is the
        // one that can actually take work now.
        let groups = fit_groups(&host, &need, None, true);
        assert_eq!(groups[0].model, "A800 80G");
        assert_eq!(groups[0].cards.len(), 2);

        // Only the A100 group has four cards at all.
        let four = Need { cards: 4, ..need };
        let groups = fit_groups(&host, &four, None, true);
        assert_eq!(groups[0].model, "A100 80G");

        // A utilization ceiling removes the busy A100s entirely.
        let groups = fit_groups(&host, &four, Some(10), true);
        assert_eq!(groups[0].model, "A800 80G");
        assert!(groups.iter().all(|g| g.model != "A100 80G"));
    }

    #[test]
    fn total_plan_splits_free_vram_across_cards() {
        let mk = |index, free_g: i64, util| Gpu {
            index,
            name: "NVIDIA A100-SXM4-80GB".into(),
            util,
            mem_used: 81920 - free_g * 1024,
            mem_total: 81920,
            ..Default::default()
        };
        let plan = |gpus| {
            let mut h = Host::new("h".into());
            h.gpus = gpus;
            total_plan(&h, 80 * 1024, None)
        };

        let p = plan(vec![mk(0, 40, 0), mk(1, 40, 0)]);
        assert_eq!(p.available, 80 * 1024);
        assert_eq!(p.allocated(), 80 * 1024);
        assert_eq!(p.parts, vec![(0, 40 * 1024), (1, 40 * 1024)]);

        // Two roomy cards share the job evenly instead of maxing out the first.
        let p = plan(vec![mk(0, 48, 0), mk(1, 48, 0)]);
        assert_eq!(p.parts, vec![(0, 40 * 1024), (1, 40 * 1024)]);

        let p = plan(vec![mk(0, 20, 0), mk(1, 20, 0), mk(2, 20, 0), mk(3, 20, 0)]);
        assert_eq!(p.parts.len(), 4);

        let p = plan(vec![mk(0, 30, 0), mk(1, 30, 0), mk(2, 20, 0)]);
        assert_eq!(
            p.parts,
            vec![(0, 30 * 1024), (1, 30 * 1024), (2, 20 * 1024)]
        );

        // Idle cards are used before busier cards, even when the busy card has
        // more free VRAM.
        let mut h = Host::new("h".into());
        h.gpus = vec![mk(0, 100, 95), mk(1, 20, 0)];
        let p = total_plan(&h, 20 * 1024, None);
        assert_eq!(p.parts, vec![(1, 20 * 1024)]);

        // --max-util removes saturated cards from the pool entirely.
        let p = total_plan(&h, 20 * 1024, Some(50));
        assert_eq!(p.parts, vec![(1, 20 * 1024)]);
        let p = total_plan(&h, 40 * 1024, Some(50));
        assert_eq!(p.available, 20 * 1024);
        assert_eq!(p.parts, vec![(1, 20 * 1024)]);

        let p = plan(vec![mk(0, 20, 0)]);
        assert_eq!(p.available, 20 * 1024);
        assert_eq!(p.allocated(), 20 * 1024);
    }

    #[test]
    fn shared_storage_and_fs_roles() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let nas = Fs {
            mount: "/nas0".into(),
            fstype: "nfs4".into(),
            source: "192.0.2.10:/volume1/nas0".into(),
            ..Default::default()
        };
        assert_eq!(roles.classify_fs(&nas), Role::Shared);
        assert_eq!(roles.classify("/codes"), Role::Code);
        assert_eq!(roles.classify("/ssd/data"), Role::Data);
    }

    #[test]
    fn group_fit_requires_enough_ready_cards() {
        let mk = |index, util| Gpu {
            index,
            name: "NVIDIA A100-SXM4-80GB".into(),
            util,
            mem_used: 40960,
            mem_total: 81920,
            ..Default::default()
        };
        let mut h = Host::new("h".into());
        h.online = true;
        h.gpus = vec![mk(0, 0), mk(1, 0), mk(2, 95), mk(3, 95)];
        let need = Need {
            cards: 2,
            free_mib: 40960,
        };
        let groups = fit_groups(&h, &need, None, true);
        assert!(group_fits(&groups[0], &need, None));
        assert_eq!(group_ready(&groups[0].cards, None), 2);
        // The same group is accepted by an explicit ceiling, which filters
        // busy cards rather than treating them as ready.
        assert!(group_fits(&groups[0], &need, Some(50)));
    }
}

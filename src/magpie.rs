// Magpie network channel: a reverse-SSH tunnel from each remote host to the
// local Magpie gateway. This module only reads local LaunchAgent state and
// runs read-only probes; installing/stopping/uninstalling lives in proxy_ops.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::probe::SshOpts;
use crate::proxy::{
    self, is_loopback, split_host_port, valid_label, valid_upstream, ForwardState, Health,
    Listener, LocalService, LocalStatus, ProxySettings, Reach, RemoteProbe,
};

pub const DEFAULT_LABEL: &str = "local.remote-state.magpie";
pub const DEFAULT_UPSTREAM: &str = "127.0.0.1:3425";
pub const DEFAULT_REMOTE_PORT: u16 = 34250;
/// Name of the provider on a remote Magpie that points back at this Mac.
pub const REMOTE_PROVIDER: &str = "mac";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagpieSettings {
    /// LaunchAgent Label prefix; a service is `<label>.<host>`.
    pub label: String,
    /// Local Magpie gateway endpoint on this Mac.
    pub upstream: String,
    /// Fixed remote tunnel port used for new/rewritten plists.
    pub remote_port: u16,
    /// Per-host tunnel port overrides (`magpie port <alias> <port>`).
    pub ports: HashMap<String, u16>,
}

impl Default for MagpieSettings {
    fn default() -> Self {
        MagpieSettings {
            label: DEFAULT_LABEL.into(),
            upstream: DEFAULT_UPSTREAM.into(),
            remote_port: DEFAULT_REMOTE_PORT,
            ports: HashMap::new(),
        }
    }
}

impl MagpieSettings {
    pub fn apply(&mut self, key: &str, value: &str) {
        let value = value.trim();
        match key {
            "label" if valid_label(value) => self.label = value.to_string(),
            "upstream" if valid_upstream(value) => self.upstream = value.to_string(),
            "remote-port" => {
                if let Ok(port) = value.parse::<u16>() {
                    if port >= 1024 {
                        self.remote_port = port;
                    }
                }
            }
            _ => {}
        }
    }

    pub fn apply_port(&mut self, alias: &str, value: &str) {
        let alias = alias.trim();
        if !valid_label(alias) {
            return;
        }
        if let Ok(port) = value.trim().parse::<u16>() {
            if port >= 1024 {
                self.ports.insert(alias.to_ascii_lowercase(), port);
            }
        }
    }

    pub fn port_for(&self, alias: &str) -> u16 {
        self.ports
            .get(&alias.to_ascii_lowercase())
            .copied()
            .unwrap_or(self.remote_port)
    }

    pub fn upstream_port(&self) -> Option<u16> {
        split_host_port(&self.upstream).map(|(_, p)| p)
    }
}

// -------------------------------------------------------------- data model --

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ProviderCheck {
    /// The provider command could not be interpreted; do not hard-fail.
    #[default]
    Unknown,
    /// `mac` exists and its endpoint points at the local tunnel port.
    Points,
    /// `mac` exists but points somewhere else (detail is the observed URL).
    Mismatch(String),
    /// Magpie reports that no `mac` provider exists.
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagpieProbe {
    pub ssh_error: Option<String>,
    pub listeners: Vec<Listener>,
    /// HTTP check through the tunnel (`GET /api/hello` expecting 200 + magpie).
    pub reach: Reach,
    pub installed: bool,
    pub running: bool,
    pub version: Option<String>,
    pub provider: ProviderCheck,
}

impl Default for MagpieProbe {
    fn default() -> Self {
        MagpieProbe {
            ssh_error: None,
            listeners: Vec::new(),
            reach: Reach::Unchecked,
            installed: false,
            running: false,
            version: None,
            provider: ProviderCheck::Unknown,
        }
    }
}

impl MagpieProbe {
    pub fn tunnel_reachable(&self) -> bool {
        self.ssh_error.is_none() && matches!(self.reach, Reach::Ok { .. })
    }

    pub fn provider_ok(&self) -> bool {
        matches!(
            self.provider,
            ProviderCheck::Points | ProviderCheck::Unknown
        )
    }

    /// Tunnel works and remote Magpie is running with a compatible provider.
    pub fn remote_ready(&self) -> bool {
        self.installed && self.running && self.provider_ok()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteState {
    pub last: Option<MagpieProbe>,
    pub checked_at: Option<String>,
    pub checking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagpieState {
    pub local: LocalService,
    pub remote: RemoteState,
}

impl MagpieState {
    pub fn new(local: LocalService) -> MagpieState {
        MagpieState {
            local,
            remote: RemoteState::default(),
        }
    }

    pub fn tunnel_port(&self, settings: &MagpieSettings, alias: &str) -> u16 {
        self.local
            .port()
            .unwrap_or_else(|| settings.port_for(alias))
    }

    pub fn relevant_listeners<'a>(
        &'a self,
        settings: &MagpieSettings,
        alias: &str,
    ) -> Vec<&'a Listener> {
        let Some(probe) = &self.remote.last else {
            return Vec::new();
        };
        if probe.ssh_error.is_some() {
            return Vec::new();
        }
        let port = self.tunnel_port(settings, alias);
        probe.listeners.iter().filter(|l| l.port == port).collect()
    }

    pub fn warnings(&self, settings: &MagpieSettings, alias: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(e) = &self.local.parse_error {
            out.push(format!("LaunchAgent plist: {e}"));
        }
        if self.local.status == LocalStatus::Running {
            match &self.local.forward {
                Some(f) if f.upstream != settings.upstream => out.push(format!(
                    "tunnel upstream {} ≠ configured {}",
                    f.upstream, settings.upstream
                )),
                None => out.push("service has no -R tunnel argument".into()),
                _ => {}
            }
        }
        let Some(probe) = &self.remote.last else {
            return out;
        };
        if probe.ssh_error.is_some() {
            return out;
        }
        let port = self.tunnel_port(settings, alias);
        let listeners = self.relevant_listeners(settings, alias);
        if listeners.is_empty() {
            out.push(format!("tunnel port {port} is not listening"));
        }
        if let Some(exposed) = listeners.iter().find(|l| !is_loopback(&l.addr)) {
            out.push(format!(
                "listener exposed on {}:{} (not loopback; magpie tunnel still works, but the remote port is open to the remote network — check sshd GatewayPorts)",
                exposed.addr, exposed.port
            ));
        }
        if !probe.installed {
            out.push("remote magpie is not installed".into());
        } else {
            if !probe.running {
                out.push("remote magpie is not running".into());
            }
            match &probe.provider {
                ProviderCheck::Missing => {
                    out.push(format!("remote provider '{REMOTE_PROVIDER}' is not configured"))
                }
                ProviderCheck::Mismatch(detail) => out.push(format!(
                    "remote provider '{REMOTE_PROVIDER}' points to {detail}, expected 127.0.0.1:{port}"
                )),
                ProviderCheck::Points | ProviderCheck::Unknown => {}
            }
        }
        // A local plist that was left on a non-configured port still works if
        // the remote provider points at it, but the mismatch is worth saying.
        if let Some(p) = self.local.port() {
            let configured = settings.port_for(alias);
            if p != configured {
                out.push(format!(
                    "tunnel port {p} ≠ configured {configured} (set 'magpie port {alias} {p}' if intentional)"
                ));
            }
        }
        out
    }

    pub fn health(&self, settings: &MagpieSettings, alias: &str) -> Health {
        let warnings = self.warnings(settings, alias);
        let has_warn = !warnings.is_empty();
        if let Some(probe) = &self.remote.last {
            if probe.ssh_error.is_none() {
                match &probe.reach {
                    Reach::Ok { .. } => {
                        // The tunnel reaches this Mac's Magpie. Whether the
                        // remote Magpie is running and points back at the
                        // tunnel is a separate layer: reachable but not ready
                        // is a warning, never a red failure.
                        return if probe.remote_ready() && !has_warn {
                            Health::Ok
                        } else {
                            Health::Warn
                        };
                    }
                    Reach::Timeout | Reach::Failed(_) => {
                        return match self.local.status {
                            LocalStatus::Missing => Health::Missing,
                            LocalStatus::Stopped => {
                                if self.local.crash_looping() {
                                    Health::Fail
                                } else {
                                    Health::Stopped
                                }
                            }
                            LocalStatus::Running => Health::Fail,
                        };
                    }
                    Reach::Unchecked => {}
                }
            }
        }
        match self.local.status {
            LocalStatus::Missing => Health::Missing,
            LocalStatus::Stopped => {
                if self.local.crash_looping() {
                    Health::Fail
                } else {
                    Health::Stopped
                }
            }
            LocalStatus::Running => match &self.remote.last {
                None => {
                    if has_warn {
                        Health::Warn
                    } else {
                        Health::Unchecked
                    }
                }
                Some(probe) => {
                    if probe.ssh_error.is_some() {
                        Health::Fail
                    } else if has_warn {
                        Health::Warn
                    } else {
                        Health::Unchecked
                    }
                }
            },
        }
    }

    pub fn forward_state(&self, settings: &MagpieSettings, alias: &str) -> ForwardState {
        match self.health(settings, alias) {
            Health::Ok => ForwardState::Normal,
            Health::Warn => ForwardState::Warning,
            Health::Unchecked => ForwardState::Checking,
            Health::Missing | Health::Stopped => ForwardState::None,
            Health::Fail => ForwardState::Abnormal,
        }
    }
}

// --------------------------------------------------------------- scanning --

pub fn scan_local(names: &[String], settings: &MagpieSettings) -> Vec<LocalService> {
    proxy::scan_local_prefix(
        names,
        &settings.label,
        &proxy::launch_agents_dir(),
        &proxy::launchctl_cmd(),
    )
}

// ------------------------------------------------------------ remote probe --

/// Read-only Magpie probe. It scans the tunnel listener, calls the tunnel's
/// `/api/hello` with no ambient proxy, checks whether a remote `magpie` binary
/// exists/runs, and reads the `mac` provider endpoint. It writes nothing.
pub const MAGPIE_PROBE: &str = r#"#!/bin/sh
# remote-state read-only Magpie probe. Emits tab-separated typed records.
LC_ALL=C
export LC_ALL
set -f
gport="${RS_MAGPIE_PORT:--}"
case $gport in ''|*[!0-9]*) gport=- ;; esac
if [ "$gport" != "-" ]; then
    listens=""
    if command -v ss >/dev/null 2>&1; then
        listens=$(ss -ltn 2>/dev/null)
    elif command -v netstat >/dev/null 2>&1; then
        listens=$(netstat -ltn 2>/dev/null)
    fi
    if [ -n "$listens" ]; then
        printf '%s\n' "$listens" | awk -v p="$gport" '
            {
                for (i = 1; i <= NF; i++) {
                    a = $i
                    n = length(p)
                    if (length(a) > n + 1 && substr(a, length(a) - n) == ":" p) {
                        print substr(a, 1, length(a) - n - 1)
                        break
                    }
                }
            }' | sort -u | while read -r addr; do
            [ -n "$addr" ] && printf 'GL\t%s\t%s\n' "$gport" "$addr"
        done
    fi
fi
if [ "$gport" = "-" ]; then
    printf 'GC\t-\t000\t0\t-1\t0\n'
elif ! command -v curl >/dev/null 2>&1; then
    printf 'GC\t%s\t000\t0\t127\t0\n' "$gport"
else
    res=$(curl -sS --max-time 5 --noproxy '*' \
        -w '\n%{http_code} %{time_total}' \
        "http://127.0.0.1:$gport/api/hello" 2>/dev/null)
    rc=$?
    last=$(printf '%s\n' "$res" | tail -n 1)
    body=$(printf '%s\n' "$res" | sed '$d')
    code=${last%% *}
    t=${last##* }
    [ -n "$code" ] || code=000
    [ -n "$t" ] || t=0
    ident=0
    case $body in *magpie*) ident=1 ;; esac
    printf 'GC\t%s\t%s\t%s\t%s\t%s\n' "$gport" "$code" "$t" "$rc" "$ident"
fi

limited() {
    secs="$1"
    shift
    if command -v timeout >/dev/null 2>&1; then
        timeout "$secs" "$@"
    elif command -v gtimeout >/dev/null 2>&1; then
        gtimeout "$secs" "$@"
    else
        "$@"
    fi
}

magpie_bin=""
if [ -x "$HOME/.local/bin/magpie" ]; then
    magpie_bin="$HOME/.local/bin/magpie"
elif command -v magpie >/dev/null 2>&1; then
    magpie_bin=magpie
fi
if [ -n "$magpie_bin" ]; then
    printf 'GB\t1\n'
    status_json=$(limited 4 "$magpie_bin" status --json 2>/dev/null)
    running=0
    if printf '%s' "$status_json" | grep -Eq '"running"[[:space:]]*:[[:space:]]*true'; then
        running=1
    fi
    version=$(printf '%s\n' "$status_json" | sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$version" ] || version=-
    printf 'GM\t%s\t%s\n' "$running" "$version"
    pout=$(limited 4 "$magpie_bin" provider show mac 2>&1)
    prc=$?
    pstate=unknown
    pdetail=-
    if [ "$prc" -ne 0 ]; then
        case $pout in
            *"no provider"*) pstate=missing; pdetail=mac ;;
        esac
    else
        case $pout in
            *"127.0.0.1:$gport"*)
                pstate=points
                pdetail="127.0.0.1:$gport"
                ;;
            *)
                url=$(printf '%s\n' "$pout" | sed -n 's/.*\(https\{0,1\}:\/\/[^[:space:]]*\).*/\1/p' | head -n 1)
                if [ -n "$url" ]; then
                    pstate=mismatch
                    pdetail=$url
                fi
                ;;
        esac
    fi
    printf 'GP\t%s\t%s\n' "$pstate" "$pdetail"
else
    printf 'GB\t0\nGM\t0\t-\nGP\tunknown\t-\n'
fi
"#;

/// Read-only listener scan used before installing/starting a Magpie tunnel.
pub const LISTEN_PORTS: &str = r#"#!/bin/sh
LC_ALL=C
export LC_ALL
set -f
listens=""
if command -v ss >/dev/null 2>&1; then
    listens=$(ss -ltn 2>/dev/null)
elif command -v netstat >/dev/null 2>&1; then
    listens=$(netstat -ltn 2>/dev/null)
fi
[ -n "$listens" ] || { printf 'D\tports\n'; exit 0; }
printf '%s\n' "$listens" | awk '
    {
        for (i = 1; i <= NF; i++) {
            a = $i
            if (a ~ /:[0-9]+$/) {
                sub(/^.*:/, "", a)
                print a
            }
        }
    }' | sort -n -u | while read -r p; do
    case $p in ''|*[!0-9]*) continue ;; esac
    [ "$p" -ge 1 ] && [ "$p" -le 65535 ] && printf 'P\t%s\n' "$p"
done
printf 'D\tports\n'
"#;

fn clean_detail(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string()
}

fn parse_magpie_reach(code_s: &str, time_s: &str, rc_s: &str, ident_s: &str) -> Reach {
    let rc = rc_s.trim().parse::<i32>().unwrap_or(-1);
    if rc < 0 {
        return Reach::Unchecked;
    }
    let code = code_s.trim().parse::<u16>().unwrap_or(0);
    let ident = ident_s.trim() == "1";
    if rc == 0 {
        if code == 200 && ident {
            let secs = time_s.trim().parse::<f64>().unwrap_or(0.0);
            let latency_ms = (secs.max(0.0) * 1000.0).round() as u64;
            return Reach::Ok { code, latency_ms };
        }
        if code == 200 {
            return Reach::Failed("not magpie".into());
        }
        return Reach::Failed(format!("http {code:03}"));
    }
    match rc {
        28 => Reach::Timeout,
        6 => Reach::Failed("resolve failed".into()),
        7 => Reach::Failed("connection refused".into()),
        127 => Reach::Failed("curl missing".into()),
        _ => Reach::Failed(format!("curl exit {rc}")),
    }
}

pub fn parse_probe(text: &str) -> MagpieProbe {
    let mut probe = MagpieProbe::default();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.first().copied() {
            Some("GL") if f.len() >= 3 => {
                if let Ok(port) = f[1].trim().parse::<u16>() {
                    let addr = clean_detail(f[2]);
                    if !addr.is_empty()
                        && probe.listeners.len() < 24
                        && !probe
                            .listeners
                            .iter()
                            .any(|l| l.port == port && l.addr == addr)
                    {
                        probe.listeners.push(Listener { port, addr });
                    }
                }
            }
            Some("GC") if f.len() >= 6 => {
                probe.reach = parse_magpie_reach(f[2], f[3], f[4], f[5]);
            }
            Some("GB") if f.len() >= 2 => {
                probe.installed = f[1].trim() == "1";
            }
            Some("GM") if f.len() >= 3 => {
                probe.running = f[1].trim() == "1";
                let v = clean_detail(f[2]);
                probe.version = if v.is_empty() || v == "-" {
                    None
                } else {
                    Some(v)
                };
            }
            Some("GP") if f.len() >= 2 => {
                let detail = f.get(2).map(|s| clean_detail(s)).unwrap_or_default();
                probe.provider = match f[1].trim() {
                    "points" => ProviderCheck::Points,
                    "mismatch" if !detail.is_empty() && detail != "-" => {
                        ProviderCheck::Mismatch(detail)
                    }
                    "missing" => ProviderCheck::Missing,
                    _ => ProviderCheck::Unknown,
                };
            }
            _ => {}
        }
    }
    probe
}

pub fn parse_ports(text: &str) -> HashSet<u16> {
    let mut out = HashSet::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.first() == Some(&"P") && f.len() >= 2 {
            if let Ok(p) = f[1].trim().parse::<u16>() {
                out.insert(p);
            }
        }
    }
    out
}

fn probe_timeout(opts: &SshOpts) -> Duration {
    // curl (5s) plus two bounded magpie CLI calls, with headroom.
    Duration::from_secs(opts.probe_timeout.max(20))
}

pub fn probe_remote(
    alias: &str,
    opts: &SshOpts,
    tunnel_port: u16,
    upstream_port: u16,
) -> MagpieProbe {
    let remote_cmd = format!(
        "RS_MAGPIE_PORT='{}' RS_MAGPIE_UPSTREAM_PORT='{}' sh -s",
        tunnel_port, upstream_port
    );
    match proxy::run_ssh_script(alias, opts, &remote_cmd, MAGPIE_PROBE, probe_timeout(opts)) {
        Ok(text) => parse_probe(&text),
        Err(e) => MagpieProbe {
            ssh_error: Some(e),
            ..Default::default()
        },
    }
}

/// Run both read-only channel probes in one SSH session so a host with both
/// services installed costs one extra connection, not two.
pub fn probe_net_remote(
    alias: &str,
    opts: &SshOpts,
    proxy_env: &str,
    proxy_port: Option<u16>,
    magpie_port: u16,
    magpie_upstream_port: u16,
) -> (RemoteProbe, MagpieProbe) {
    if !proxy::valid_remote_env(proxy_env) {
        let err = "invalid remote proxy env path".to_string();
        return (
            RemoteProbe {
                ssh_error: Some(err.clone()),
                ..Default::default()
            },
            MagpieProbe {
                ssh_error: Some(err),
                ..Default::default()
            },
        );
    }
    let port_arg = proxy_port.map(|p| p.to_string()).unwrap_or_default();
    let remote_cmd = format!(
        "RS_PROXY_ENV='{}' RS_PROXY_PORT='{}' RS_MAGPIE_PORT='{}' RS_MAGPIE_UPSTREAM_PORT='{}' sh -s",
        proxy_env, port_arg, magpie_port, magpie_upstream_port
    );
    let script = format!("{}\n{}\n", proxy::PROXY_PROBE, MAGPIE_PROBE);
    match proxy::run_ssh_script(alias, opts, &remote_cmd, &script, probe_timeout(opts)) {
        Ok(text) => (proxy::parse_probe(&text), parse_probe(&text)),
        Err(e) => (
            RemoteProbe {
                ssh_error: Some(e.clone()),
                ..Default::default()
            },
            MagpieProbe {
                ssh_error: Some(e),
                ..Default::default()
            },
        ),
    }
}

pub fn remote_listen_ports(alias: &str, opts: &SshOpts) -> Result<HashSet<u16>, String> {
    let out = proxy::run_ssh_script(
        alias,
        opts,
        "sh -s",
        LISTEN_PORTS,
        Duration::from_secs(opts.probe_timeout.max(12)),
    )
    .map_err(|e| format!("remote port check failed: {e}"))?;
    Ok(parse_ports(&out))
}

// ------------------------------------------------------- local gateways ----

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalGatewayCheck {
    pub ok: bool,
    /// Version for Magpie, or a short failure reason otherwise.
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalGateways {
    pub checked: bool,
    pub proxy: LocalGatewayCheck,
    pub magpie: LocalGatewayCheck,
}

fn connect_upstream(upstream: &str, timeout: Duration) -> Result<TcpStream, String> {
    let Some((host, port)) = split_host_port(upstream) else {
        return Err("invalid upstream".into());
    };
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|_| "resolve failed".to_string())?
        .collect();
    let mut last_err = "unreachable".to_string();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                last_err = match e.kind() {
                    std::io::ErrorKind::ConnectionRefused => "connection refused".into(),
                    std::io::ErrorKind::TimedOut => "timeout".into(),
                    _ => e.to_string(),
                }
            }
        }
    }
    Err(last_err)
}

fn decode_chunked(mut rest: &str) -> String {
    let mut out = String::new();
    while let Some((size_line, tail)) = rest.split_once("\r\n") {
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        if tail.len() < size {
            out.push_str(tail);
            break;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].strip_prefix("\r\n").unwrap_or(&tail[size..]);
    }
    out
}

fn check_local_magpie(upstream: &str) -> LocalGatewayCheck {
    let timeout = Duration::from_millis(1200);
    let mut stream = match connect_upstream(upstream, timeout) {
        Ok(s) => s,
        Err(e) => {
            return LocalGatewayCheck {
                ok: false,
                detail: e,
            }
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET /api/hello HTTP/1.1\r\nHost: {upstream}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return LocalGatewayCheck {
            ok: false,
            detail: "write failed".into(),
        };
    }
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while buf.len() < 16 * 1024 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return LocalGatewayCheck {
            ok: false,
            detail: "no response".into(),
        };
    };
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body)
    } else {
        body.to_string()
    };
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return LocalGatewayCheck {
            ok: false,
            detail: format!("http {status:03}"),
        };
    }
    let version = serde_json::from_str::<serde_json::Value>(body.trim())
        .ok()
        .and_then(|v| {
            if v.get("name").and_then(|n| n.as_str()) == Some("magpie") {
                Some(
                    v.get("version")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            } else {
                None
            }
        });
    match version {
        Some(v) => LocalGatewayCheck {
            ok: true,
            detail: v,
        },
        None => LocalGatewayCheck {
            ok: false,
            detail: "not magpie".into(),
        },
    }
}

/// Check the two Mac-side endpoints once per baseline. These are local TCP /
/// HTTP calls with short timeouts and never inherit an ambient proxy.
pub fn check_local_gateways(proxy: &ProxySettings, magpie: &MagpieSettings) -> LocalGateways {
    let timeout = Duration::from_millis(800);
    let proxy_chk = match connect_upstream(&proxy.upstream, timeout) {
        Ok(_) => LocalGatewayCheck {
            ok: true,
            detail: String::new(),
        },
        Err(e) => LocalGatewayCheck {
            ok: false,
            detail: e,
        },
    };
    LocalGateways {
        checked: true,
        proxy: proxy_chk,
        magpie: check_local_magpie(&magpie.upstream),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::Forward;

    fn local(alias: &str, status: LocalStatus, port: Option<u16>) -> LocalService {
        let mut l = LocalService::missing(format!("{}.{}", DEFAULT_LABEL, alias));
        l.status = status;
        l.pid = (status == LocalStatus::Running).then_some(123);
        l.forward = port.map(|port| Forward {
            raw: format!("127.0.0.1:{port}:127.0.0.1:3425"),
            bind: "127.0.0.1".into(),
            port,
            upstream: DEFAULT_UPSTREAM.into(),
        });
        l
    }

    fn probe(port: u16) -> MagpieProbe {
        MagpieProbe {
            listeners: vec![Listener {
                port,
                addr: "127.0.0.1".into(),
            }],
            reach: Reach::Ok {
                code: 200,
                latency_ms: 5,
            },
            installed: true,
            running: true,
            version: Some("0.1.6776".into()),
            provider: ProviderCheck::Points,
            ssh_error: None,
        }
    }

    fn state(local: LocalService, probe: Option<MagpieProbe>) -> MagpieState {
        let mut st = MagpieState::new(local);
        st.remote.last = probe;
        st.remote.checked_at = Some("12:00:00".into());
        st
    }

    #[test]
    fn settings_parse_and_validate_port_overrides() {
        let mut s = MagpieSettings::default();
        assert_eq!(s.label, DEFAULT_LABEL);
        assert_eq!(s.upstream, DEFAULT_UPSTREAM);
        assert_eq!(s.remote_port, DEFAULT_REMOTE_PORT);
        assert_eq!(s.port_for("gpu-a"), 34250);
        s.apply("label", "com.example.magpie");
        s.apply("upstream", "127.0.0.1:4000");
        s.apply("remote-port", "34260");
        s.apply_port("GPU-A", "34261");
        assert_eq!(s.label, "com.example.magpie");
        assert_eq!(s.upstream, "127.0.0.1:4000");
        assert_eq!(s.remote_port, 34260);
        assert_eq!(s.port_for("gpu-a"), 34261);
        // Invalid directives are ignored.
        s.apply("label", "bad label");
        s.apply("upstream", "127.0.0.1");
        s.apply("remote-port", "80");
        s.apply_port("../x", "34270");
        s.apply_port("gpu-a", "80");
        assert_eq!(s.label, "com.example.magpie");
        assert_eq!(s.upstream, "127.0.0.1:4000");
        assert_eq!(s.remote_port, 34260);
        assert_eq!(s.port_for("gpu-a"), 34261);
    }

    #[test]
    fn parses_probe_records() {
        let text = "\
GL\t34250\t127.0.0.1
GC\t34250\t200\t0.012\t0\t1
GB\t1
GM\t1\t0.1.6776
GP\tpoints\t127.0.0.1:34250
";
        let p = parse_probe(text);
        assert!(p.tunnel_reachable());
        assert!(p.remote_ready());
        assert_eq!(p.version.as_deref(), Some("0.1.6776"));
        assert_eq!(
            p.listeners,
            vec![Listener {
                port: 34250,
                addr: "127.0.0.1".into()
            }]
        );
        assert_eq!(p.provider, ProviderCheck::Points);

        let mismatch = parse_probe("GC\t34250\t200\t0.01\t0\t1\nGB\t1\nGM\t1\t-\nGP\tmismatch\thttp://100.64.0.1:3425/v1\n");
        assert!(mismatch.tunnel_reachable());
        assert!(!mismatch.remote_ready());
        assert_eq!(
            mismatch.provider,
            ProviderCheck::Mismatch("http://100.64.0.1:3425/v1".into())
        );

        let missing =
            parse_probe("GC\t34250\t200\t0.01\t0\t1\nGB\t1\nGM\t1\t1.0\nGP\tmissing\tmac\n");
        assert!(!missing.remote_ready());

        let unknown =
            parse_probe("GC\t34250\t200\t0.01\t0\t1\nGB\t1\nGM\t1\t1.0\nGP\tunknown\t-\n");
        assert!(
            unknown.remote_ready(),
            "unknown provider must not hard-fail"
        );

        let bad_identity = parse_probe("GC\t34250\t200\t0.01\t0\t0\n");
        assert_eq!(bad_identity.reach, Reach::Failed("not magpie".into()));
        let refused = parse_probe("GC\t34250\t000\t0.01\t7\t0\n");
        assert_eq!(refused.reach, Reach::Failed("connection refused".into()));
        let timeout = parse_probe("GC\t34250\t000\t0.01\t28\t0\n");
        assert_eq!(timeout.reach, Reach::Timeout);
    }

    #[test]
    fn health_separates_tunnel_from_remote_readiness() {
        let s = MagpieSettings::default();
        let ok = state(
            local("h", LocalStatus::Running, Some(34250)),
            Some(probe(34250)),
        );
        assert_eq!(ok.health(&s, "h"), Health::Ok);
        assert_eq!(ok.forward_state(&s, "h"), ForwardState::Normal);

        let mut not_ready = probe(34250);
        not_ready.running = false;
        let st = state(
            local("h", LocalStatus::Running, Some(34250)),
            Some(not_ready),
        );
        assert_eq!(st.health(&s, "h"), Health::Warn);
        assert_eq!(st.forward_state(&s, "h"), ForwardState::Warning);
        assert!(st
            .warnings(&s, "h")
            .iter()
            .any(|w| w.contains("not running")));

        let mut mismatch = probe(34250);
        mismatch.provider = ProviderCheck::Mismatch("http://192.0.2.1:3425/v1".into());
        let st = state(
            local("h", LocalStatus::Running, Some(34250)),
            Some(mismatch),
        );
        assert_eq!(st.health(&s, "h"), Health::Warn);
        assert!(st.warnings(&s, "h").iter().any(|w| w.contains("points to")));

        let mut exposed = probe(34250);
        exposed.listeners[0].addr = "0.0.0.0".into();
        let st = state(local("h", LocalStatus::Running, Some(34250)), Some(exposed));
        assert_eq!(st.health(&s, "h"), Health::Warn);
        assert!(st
            .warnings(&s, "h")
            .iter()
            .any(|w| w.contains("listener exposed")));

        let mut timeout = probe(34250);
        timeout.reach = Reach::Timeout;
        let st = state(local("h", LocalStatus::Running, Some(34250)), Some(timeout));
        assert_eq!(st.health(&s, "h"), Health::Fail);

        let stopped = state(local("h", LocalStatus::Stopped, Some(34250)), None);
        assert_eq!(stopped.health(&s, "h"), Health::Stopped);
        assert_eq!(stopped.forward_state(&s, "h"), ForwardState::None);

        let missing = state(local("h", LocalStatus::Missing, None), None);
        assert_eq!(missing.health(&s, "h"), Health::Missing);
    }

    #[test]
    fn stopped_service_with_working_old_tunnel_is_still_usable() {
        let s = MagpieSettings::default();
        let st = state(
            local("h", LocalStatus::Stopped, Some(34250)),
            Some(probe(34250)),
        );
        assert_eq!(st.health(&s, "h"), Health::Ok);
    }

    #[test]
    fn probe_scripts_are_valid_posix_shell() {
        let combined = format!("{}\n{}\n", proxy::PROXY_PROBE, MAGPIE_PROBE);
        for (name, script) in [
            ("combined", combined.as_str()),
            ("magpie", MAGPIE_PROBE),
            ("ports", LISTEN_PORTS),
        ] {
            let out = std::process::Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(script)
                .output()
                .expect("run sh -n");
            assert!(
                out.status.success(),
                "{name} script syntax: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn parses_port_list() {
        let ports = parse_ports("P\t22\nP\t34250\nD\tports\n");
        assert!(ports.contains(&22) && ports.contains(&34250) && ports.len() == 2);
    }
}

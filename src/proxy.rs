// Local reverse-SSH proxy services (macOS LaunchAgents) and the read-only
// remote check that proves traffic really reaches the internet through the
// tunnel. Nothing in this module installs, starts, stops or uninstalls a
// service; it only reads local plist/launchd state and runs a self-contained
// path probe over ssh.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::hosts::home_dir;
use crate::probe::SshOpts;

pub const DEFAULT_LABEL: &str = "local.remote-state.proxy";
pub const DEFAULT_UPSTREAM: &str = "127.0.0.1:7897";
pub const DEFAULT_PORT_BASE: u16 = 27890;
pub const DEFAULT_REMOTE_ENV: &str = ".config/proxy.env";

/// Local-only settings for the reverse proxy view. The defaults are generic;
/// site-specific label prefixes and endpoints belong in the local config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxySettings {
    /// LaunchAgent Label prefix; a service is `<label>.<host>`.
    pub label: String,
    /// Upstream endpoint on this Mac that the remote SSH server forwards to.
    pub upstream: String,
    /// Base port for newly assigned tunnels (used by future install actions).
    pub port_base: u16,
    /// Remote proxy description path, relative to the remote home directory.
    pub remote_env: String,
}

impl Default for ProxySettings {
    fn default() -> Self {
        ProxySettings {
            label: DEFAULT_LABEL.into(),
            upstream: DEFAULT_UPSTREAM.into(),
            port_base: DEFAULT_PORT_BASE,
            remote_env: DEFAULT_REMOTE_ENV.into(),
        }
    }
}

impl ProxySettings {
    /// Apply one `proxy <key> <value>` config line. Invalid values are ignored
    /// so a typo cannot point the scanner at an arbitrary file or service.
    pub fn apply(&mut self, key: &str, value: &str) {
        let value = value.trim();
        match key {
            "label" if valid_label(value) => self.label = value.to_string(),
            "upstream" if valid_upstream(value) => self.upstream = value.to_string(),
            "port-base" => {
                if let Ok(port) = value.parse::<u16>() {
                    if port >= 1024 {
                        self.port_base = port;
                    }
                }
            }
            "remote-env" if valid_remote_env(value) => self.remote_env = value.to_string(),
            _ => {}
        }
    }
}

fn clean(s: &str) -> String {
    if s.chars().any(|c| c.is_control()) {
        s.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    } else {
        s.to_string()
    }
}

pub fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['.', '-'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn split_host_port(s: &str) -> Option<(&str, u16)> {
    let s = s.trim();
    let (host, port) = s.rsplit_once(':')?;
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\''))
    {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host, port))
}

pub fn valid_upstream(s: &str) -> bool {
    split_host_port(s).is_some() && s == s.trim()
}

/// The remote env path is expanded under `$HOME` on the host; only a clean
/// relative path is accepted because it is embedded in the remote probe command.
pub fn valid_remote_env(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('/')
        && !s.contains('\\')
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"'))
        && s.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// Parsed `-R` argument of the reverse tunnel. `port` is the listening port on
/// the remote host; `upstream` is the Mac-side target (for example Clash).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forward {
    pub raw: String,
    pub bind: String,
    pub port: u16,
    pub upstream: String,
}

pub fn parse_forward(spec: &str) -> Option<Forward> {
    let raw = spec.trim();
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split(':').collect();
    let (bind, port, upstream) = match parts.as_slice() {
        [bind, port, host, hostport] => (*bind, *port, format!("{host}:{hostport}")),
        [port, host, hostport] => ("127.0.0.1", *port, format!("{host}:{hostport}")),
        _ => return None,
    };
    let port: u16 = port.parse().ok()?;
    if port == 0 || bind.is_empty() || split_host_port(&upstream).is_none() {
        return None;
    }
    Some(Forward {
        raw: raw.to_string(),
        bind: bind.to_string(),
        port,
        upstream,
    })
}

fn forward_from_args(args: &[String]) -> Option<Forward> {
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == "-R" {
            if let Some(f) = parse_forward(&args[i + 1]) {
                return Some(f);
            }
        }
        i += 1;
    }
    None
}

// ------------------------------------------------------------- plist parse --

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Plist {
    label: Option<String>,
    args: Vec<String>,
    stdout: Option<String>,
    stderr: Option<String>,
}

enum Tok {
    Open(String),
    Close(String),
    SelfClose,
    Text(String),
}

fn tokenize_plist(xml: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = xml.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if xml[i..].starts_with("<!--") {
                if let Some(end) = xml[i + 4..].find("-->") {
                    i += 4 + end + 3;
                } else {
                    break;
                }
                continue;
            }
            if xml[i..].starts_with("<?") {
                if let Some(end) = xml[i + 2..].find("?>") {
                    i += 2 + end + 2;
                } else {
                    break;
                }
                continue;
            }
            if xml[i..].starts_with("<!") {
                if let Some(end) = xml[i..].find('>') {
                    i += end + 1;
                } else {
                    break;
                }
                continue;
            }
            let Some(end) = xml[i..].find('>') else {
                break;
            };
            let raw = xml[i + 1..i + end].trim();
            let raw = raw.split_whitespace().next().unwrap_or(raw);
            if let Some(name) = raw.strip_prefix('/') {
                out.push(Tok::Close(name.to_string()));
            } else if raw.ends_with('/') {
                out.push(Tok::SelfClose);
            } else if !raw.is_empty() {
                out.push(Tok::Open(raw.to_string()));
            }
            i += end + 1;
        } else {
            let end = xml[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            out.push(Tok::Text(xml[i..end].to_string()));
            i = end;
        }
    }
    out
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(end) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        let ent = &rest[1..end];
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
        } else {
            out.push_str(&rest[..=end]);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_plist(text: &str) -> Result<Plist, String> {
    if text.starts_with("bplist") {
        return Err("binary plist is not supported; use an XML LaunchAgent plist".into());
    }
    if !text.contains("<plist") {
        return Err("not an XML plist".into());
    }
    let mut out = Plist::default();
    let mut stack: Vec<String> = Vec::new();
    let mut arrays: Vec<Option<String>> = Vec::new();
    let mut last_key: Option<String> = None;
    let mut buf = String::new();

    for tok in tokenize_plist(text) {
        match tok {
            Tok::Text(t) => {
                if matches!(stack.last().map(String::as_str), Some("key" | "string")) {
                    buf.push_str(&t);
                }
            }
            Tok::Open(name) => {
                if name == "key" || name == "string" {
                    buf.clear();
                }
                if name == "array" {
                    arrays.push(last_key.clone());
                }
                stack.push(name);
            }
            Tok::Close(name) => {
                if name == "key" {
                    last_key = Some(xml_unescape(&buf));
                } else if name == "string" {
                    let value = xml_unescape(&buf);
                    let in_array = stack.iter().rev().nth(1).is_some_and(|p| p == "array");
                    if in_array {
                        if arrays.last().and_then(|k| k.as_deref()) == Some("ProgramArguments") {
                            out.args.push(value);
                        }
                    } else {
                        match last_key.as_deref() {
                            Some("Label") => out.label = Some(value),
                            Some("StandardOutPath") => out.stdout = Some(value),
                            Some("StandardErrorPath") => out.stderr = Some(value),
                            _ => {}
                        }
                    }
                } else if name == "array" {
                    arrays.pop();
                    last_key = None;
                }
                stack.pop();
                if name == "key" || name == "string" {
                    buf.clear();
                }
            }
            Tok::SelfClose => {}
        }
    }
    Ok(out)
}

// --------------------------------------------------------- local discovery --

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalStatus {
    #[default]
    Missing,
    Stopped,
    Running,
}

/// What we know about one host's Mac-side LaunchAgent without connecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalService {
    pub status: LocalStatus,
    pub label: String,
    pub plist: Option<PathBuf>,
    pub pid: Option<u32>,
    pub program: Option<String>,
    pub forward: Option<Forward>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub parse_error: Option<String>,
    /// Last meaningful line from the LaunchAgent's stderr log, read only when
    /// the job is not running to explain why it stopped.
    pub last_error: Option<String>,
    /// Non-zero exit status reported by `launchctl list` for a loaded but not
    /// running job. With KeepAlive this is the crash-loop signature.
    pub last_exit: Option<i32>,
    /// LaunchAgent runs the remote tunnel-owner helper (K1), not old `ssh -N`.
    pub owner_helper: bool,
}

impl LocalService {
    pub(crate) fn missing(label: String) -> LocalService {
        LocalService {
            status: LocalStatus::Missing,
            label,
            plist: None,
            pid: None,
            program: None,
            forward: None,
            stdout: None,
            stderr: None,
            parse_error: None,
            last_error: None,
            last_exit: None,
            owner_helper: false,
        }
    }

    /// launchd is likely retrying this job: loaded, not running, and the last
    /// exit status was non-zero.
    pub fn crash_looping(&self) -> bool {
        self.status == LocalStatus::Stopped && self.last_exit.is_some_and(|code| code != 0)
    }

    /// Token identifying the local state a remote check belongs to. Running
    /// services use their PID, stopped services use 0, and hosts without a
    /// plist are not probed. A result is applied only while the local state
    /// still carries the same token.
    pub fn probe_token(&self) -> Option<u32> {
        match self.status {
            LocalStatus::Running => self.pid.filter(|p| *p != 0),
            LocalStatus::Stopped => Some(0),
            LocalStatus::Missing => None,
        }
    }

    pub fn matches_probe_token(&self, token: u32) -> bool {
        self.probe_token() == Some(token)
    }

    pub fn port(&self) -> Option<u16> {
        self.forward.as_ref().map(|f| f.port)
    }
}

pub(crate) fn launch_agents_dir() -> PathBuf {
    if let Ok(v) = std::env::var("REMOTE_STATE_LAUNCH_AGENTS") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    home_dir().join("Library/LaunchAgents")
}

pub(crate) fn launchctl_cmd() -> String {
    std::env::var("REMOTE_STATE_LAUNCHCTL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "launchctl".into())
}

/// Parse `launchctl list`: `PID<TAB>Status<TAB>Label`, where PID is `-` for a
/// loaded but not running job.
fn parse_launchctl_list(text: &str) -> HashMap<String, (Option<u32>, Option<i32>)> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        let (pid_s, status_s, label) = if cols.len() >= 3 {
            (cols[0].trim(), cols[1].trim(), cols[2].trim().to_string())
        } else {
            let mut it = line.split_whitespace();
            let (Some(p), Some(st)) = (it.next(), it.next()) else {
                continue;
            };
            let l = it.collect::<Vec<_>>().join(" ");
            if l.is_empty() {
                continue;
            }
            (p, st, l)
        };
        if pid_s.eq_ignore_ascii_case("PID") || label.is_empty() {
            continue;
        }
        let pid = pid_s.parse::<u32>().ok().filter(|p| *p > 0);
        let status = status_s.parse::<i32>().ok();
        out.insert(label, (pid, status));
    }
    out
}

/// Read the tail of a LaunchAgent's stderr log and return the last meaningful
/// line, skipping OpenSSH's `**` advisory banners. Only a small tail is read;
/// a missing, unreadable or relative path simply yields `None`.
fn read_last_launch_error(path: &str) -> Option<String> {
    let path = path.trim();
    if !path.starts_with('/') {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let window = len.min(8192);
    file.seek(SeekFrom::End(-(window as i64))).ok()?;
    let mut buf = Vec::with_capacity(window as usize);
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines().rev() {
        let line = clean(line.trim());
        if line.is_empty() || line.starts_with("**") {
            continue;
        }
        if line.starts_with("Warning: Permanently added") {
            continue;
        }
        let msg = line.strip_prefix("Error: ").unwrap_or(&line).trim();
        if msg.is_empty() {
            continue;
        }
        return Some(msg.chars().take(200).collect());
    }
    None
}

pub(crate) fn scan_local_with(
    names: &[String],
    settings: &ProxySettings,
    dir: &Path,
    launchctl: &str,
) -> Vec<LocalService> {
    scan_local_prefix(names, &settings.label, dir, launchctl)
}

/// Shared LaunchAgent scan for any channel label prefix. A service for host
/// `<alias>` is `<label_prefix>.<alias>.plist` and its launchd label is
/// `<label_prefix>.<alias>` unless the plist itself declares another Label.
pub(crate) fn scan_local_prefix(
    names: &[String],
    label_prefix: &str,
    dir: &Path,
    launchctl: &str,
) -> Vec<LocalService> {
    let prefix = format!("{label_prefix}.");
    let mut plists: HashMap<String, PathBuf> = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().to_string();
            let Some(rest) = fname
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(".plist"))
            else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            plists
                .entry(rest.to_ascii_lowercase())
                .or_insert_with(|| ent.path());
        }
    }

    let expected_label = |alias: &str| format!("{label_prefix}.{alias}");
    let mut locals: Vec<LocalService> = names
        .iter()
        .map(|n| LocalService::missing(expected_label(n)))
        .collect();

    let any_match = names
        .iter()
        .any(|n| plists.contains_key(&n.to_ascii_lowercase()));
    let launched = if any_match {
        match Command::new(launchctl).arg("list").output() {
            Ok(o) if o.status.success() => {
                parse_launchctl_list(&String::from_utf8_lossy(&o.stdout))
            }
            _ => HashMap::new(),
        }
    } else {
        HashMap::new()
    };

    for (i, name) in names.iter().enumerate() {
        let Some(path) = plists.get(&name.to_ascii_lowercase()) else {
            continue;
        };
        let mut local = LocalService::missing(expected_label(name));
        local.plist = Some(path.clone());
        let mut label = expected_label(name);
        match std::fs::read_to_string(path) {
            Ok(text) => match parse_plist(&text) {
                Ok(p) => {
                    if let Some(l) = p.label.filter(|l| !l.trim().is_empty()) {
                        label = clean(l.trim());
                    }
                    local.program = p.args.first().map(|s| clean(s));
                    local.forward = forward_from_args(&p.args);
                    local.owner_helper = crate::tunnel_owner::args_have_owner_helper(&p.args);
                    local.stdout = p.stdout.map(|s| clean(&s));
                    local.stderr = p.stderr.map(|s| clean(&s));
                    if p.args.is_empty() {
                        local.parse_error = Some("plist has no ProgramArguments".into());
                    }
                }
                Err(e) => local.parse_error = Some(e),
            },
            Err(e) => local.parse_error = Some(format!("cannot read plist: {e}")),
        }
        local.label = label.clone();
        match launched.get(&label) {
            Some((Some(pid), _)) => {
                local.status = LocalStatus::Running;
                local.pid = Some(*pid);
            }
            Some((None, status)) => {
                local.status = LocalStatus::Stopped;
                local.last_exit = *status;
            }
            None => local.status = LocalStatus::Stopped,
        }
        if local.status == LocalStatus::Stopped {
            local.last_error = local.stderr.as_deref().and_then(read_last_launch_error);
        }
        locals[i] = local;
    }
    locals
}

/// Read LaunchAgent plists and launchd state for every host. This only touches
/// local files and `launchctl list`; it never connects to a host.
pub fn scan_local(names: &[String], settings: &ProxySettings) -> Vec<LocalService> {
    scan_local_with(names, settings, &launch_agents_dir(), &launchctl_cmd())
}

// ------------------------------------------------------------ remote probe --

/// Read-only remote script. It reads the proxy env file, checks the listening
/// socket bind address, and makes one HTTPS request through the declared
/// loopback proxy. It never writes anything on the remote side.
pub const PROXY_PROBE: &str = r#"#!/bin/sh
# remote-state read-only proxy probe. Emits tab-separated typed records.
LC_ALL=C
export LC_ALL
set -f
envfile="$HOME/${RS_PROXY_ENV:-.config/proxy.env}"
env_ok=0
envport=""
if [ -f "$envfile" ] && [ -r "$envfile" ]; then
    env_ok=1
    envport=$(grep -E '^[[:space:]]*(export[[:space:]]+)?(http|https|HTTP|HTTPS)_proxy=' "$envfile" 2>/dev/null |
        sed -n 's/.*127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' | head -n 1)
    case $envport in ''|*[!0-9]*) envport="" ;; esac
fi
printf 'E\t%s\t%s\n' "$env_ok" "${envport:--}"
expected="${RS_PROXY_PORT:--}"
case $expected in ''|*[!0-9]*) expected=- ;; esac
testport="$envport"
[ -n "$testport" ] || testport="$expected"
[ "$testport" = "-" ] && testport=""
list_ports=""
[ "$expected" != "-" ] && list_ports="$expected"
if [ -n "$envport" ] && [ "$envport" != "$expected" ]; then
    list_ports="$list_ports $envport"
fi
if [ -n "$list_ports" ]; then
    listens=""
    if command -v ss >/dev/null 2>&1; then
        listens=$(ss -ltn 2>/dev/null)
    elif command -v netstat >/dev/null 2>&1; then
        listens=$(netstat -ltn 2>/dev/null)
    fi
    if [ -n "$listens" ]; then
        for p in $list_ports; do
            printf '%s\n' "$listens" | awk -v p="$p" '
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
                [ -n "$addr" ] && printf 'L\t%s\t%s\n' "$p" "$addr"
            done
        done
    fi
fi
if [ -z "$testport" ]; then
    printf 'C\t-\t000\t0\t-1\n'
elif ! command -v curl >/dev/null 2>&1; then
    printf 'C\t%s\t000\t0\t127\n' "$testport"
else
    res=$(curl -sS --max-time 8 --noproxy '' -x "http://127.0.0.1:$testport" \
        -o /dev/null -w '%{http_code} %{time_total}' \
        https://www.google.com/generate_204 2>/dev/null)
    rc=$?
    code=${res%% *}
    t=${res##* }
    [ -n "$code" ] || code=000
    [ -n "$t" ] || t=0
    printf 'C\t%s\t%s\t%s\t%s\n' "$testport" "$code" "$t" "$rc"
fi
"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub port: u16,
    pub addr: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    #[default]
    Unchecked,
    Ok {
        code: u16,
        latency_ms: u64,
    },
    Timeout,
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteProbe {
    /// SSH/transport failure: env and listener facts are unknown in this case.
    pub ssh_error: Option<String>,
    pub env_present: bool,
    pub env_port: Option<u16>,
    pub listeners: Vec<Listener>,
    pub reach: Reach,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteState {
    pub last: Option<RemoteProbe>,
    /// Local wall-clock time (HH:MM:SS) when the last check completed.
    pub checked_at: Option<String>,
    pub checking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyState {
    pub local: LocalService,
    pub remote: RemoteState,
}

impl ProxyState {
    pub fn new(local: LocalService) -> ProxyState {
        ProxyState {
            local,
            remote: RemoteState::default(),
        }
    }
}

fn parse_reach(testport: &str, code_s: &str, time_s: &str, rc_s: &str) -> Reach {
    let rc = rc_s.trim().parse::<i32>().unwrap_or(-1);
    if rc < 0 {
        // No usable proxy port (for example plist and env both lack one).
        return Reach::Unchecked;
    }
    let _ = testport;
    let code = code_s.trim().parse::<u16>().unwrap_or(0);
    if rc == 0 {
        if code == 204 {
            let secs = time_s.trim().parse::<f64>().unwrap_or(0.0);
            let latency_ms = (secs.max(0.0) * 1000.0).round() as u64;
            return Reach::Ok { code, latency_ms };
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

pub fn parse_probe(text: &str) -> RemoteProbe {
    let mut probe = RemoteProbe::default();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.first().copied() {
            Some("E") if f.len() >= 3 => {
                probe.env_present = f[1].trim() == "1";
                probe.env_port = f[2].trim().parse::<u16>().ok().filter(|p| *p > 0);
            }
            Some("L") if f.len() >= 3 => {
                if let Ok(port) = f[1].trim().parse::<u16>() {
                    let addr = clean(f[2].trim());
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
            Some("C") if f.len() >= 5 => {
                probe.reach = parse_reach(f[1], f[2], f[3], f[4]);
            }
            _ => {}
        }
    }
    probe
}

fn ssh_error(stderr: &str, code: Option<i32>) -> String {
    let needles = [
        "permission denied",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "no route to host",
        "could not resolve",
        "host key verification",
        "connection closed by",
    ];
    for line in stderr.lines().rev() {
        let low = line.to_ascii_lowercase();
        if needles.iter().any(|n| low.contains(n)) {
            return clean(line.trim());
        }
    }
    if let Some(l) = stderr.lines().rev().find(|l| !l.trim().is_empty()) {
        return clean(l.trim());
    }
    match code {
        Some(c) => format!("ssh failed (rc={c})"),
        None => "ssh failed".to_string(),
    }
}

pub(crate) fn run_ssh_script(
    alias: &str,
    opts: &SshOpts,
    remote_cmd: &str,
    script: &str,
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = Command::new(&opts.ssh);
    cmd.args(opts.args())
        .arg(alias)
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run ssh: {e}"))?;
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(script.as_bytes());
    }
    let mut out_pipe = child.stdout.take().unwrap();
    let out_h = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out_pipe.read_to_end(&mut v);
        v
    });
    let mut err_pipe = child.stderr.take().unwrap();
    let err_h = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err_pipe.read_to_end(&mut v);
        v
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break None,
        }
    };
    let out = out_h.join().unwrap_or_default();
    let err = err_h.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err);
    let ok = matches!(&status, Some(s) if s.success()) && !out.is_empty();
    if !ok {
        let mut msg = if timed_out {
            format!("timed out after {}s", timeout.as_secs())
        } else {
            ssh_error(&stderr, status.as_ref().and_then(|s| s.code()))
        };
        if opts.debug && !stderr.trim().is_empty() {
            msg = format!(
                "{} | {}",
                msg,
                clean(stderr.trim()).replace(['\t', '\n'], " ")
            );
        }
        return Err(msg);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Run the read-only proxy probe for one host. This is the only place the
/// proxy view opens an SSH connection again after the baseline scan.
pub fn probe_remote(
    alias: &str,
    opts: &SshOpts,
    remote_env: &str,
    expected_port: Option<u16>,
) -> RemoteProbe {
    if !valid_remote_env(remote_env) {
        return RemoteProbe {
            ssh_error: Some("invalid remote proxy env path".into()),
            ..Default::default()
        };
    }
    let port_arg = expected_port.map(|p| p.to_string()).unwrap_or_default();
    let remote_cmd = format!(
        "RS_PROXY_ENV='{}' RS_PROXY_PORT='{}' sh -s",
        remote_env, port_arg
    );
    let timeout = Duration::from_secs(opts.probe_timeout.max(12));
    match run_ssh_script(alias, opts, &remote_cmd, PROXY_PROBE, timeout) {
        Ok(text) => parse_probe(&text),
        Err(e) => RemoteProbe {
            ssh_error: Some(e),
            ..Default::default()
        },
    }
}

// ---------------------------------------------------------------- health ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// `proxy_on` is usable: the remote env declares a port and an end-to-end
    /// HTTPS request through it returned 204, with no configuration warnings.
    /// This is true even when the local LaunchAgent is stopped or crash-looping
    /// while an older tunnel still serves the remote port.
    Ok,
    /// `proxy_on` is not usable while the forwarding service itself is running
    /// (reach failed/timed out, or SSH could not complete).
    Fail,
    /// Something is inconsistent or unconfirmed: reachable but with warnings
    /// (env missing/mismatched, listener exposed, upstream differs, ...), or
    /// an HTTP check passed without a usable remote proxy env for `proxy_on`.
    Warn,
    /// Service installed; reachability has not been checked yet (or is in flight).
    Unchecked,
    /// Forwarding service plist exists but is not running, and the proxy path
    /// is not usable through an existing remote tunnel.
    Stopped,
    /// No LaunchAgent plist and no working remote proxy path.
    Missing,
}

impl Health {
    pub fn glyph(self) -> &'static str {
        match self {
            Health::Ok => "✓",
            Health::Fail => "✗",
            Health::Warn => "!",
            Health::Unchecked => "?",
            Health::Stopped => "off",
            Health::Missing => "–",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Health::Ok => "ok",
            Health::Fail => "fail",
            Health::Warn => "warn",
            Health::Unchecked => "unchecked",
            Health::Stopped => "stopped",
            Health::Missing => "missing",
        }
    }
}

/// Compact answer used by the host-heading badge in `all`/`gpu`/`reserve`.
/// The detailed `Health` distinctions are shown in the `net` view and JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwardState {
    /// Channel is usable (end-to-end check passing, no configuration
    /// warnings), regardless of whether the local LaunchAgent is running.
    Normal,
    /// Reachable but partial/degraded: configuration warning, exposed
    /// listener, or (for Magpie) remote Magpie/provider not ready yet.
    Warning,
    /// Installed but the path is unreachable/SSH failed.
    Abnormal,
    /// Service installed; the one-time check has not finished yet.
    Checking,
    /// No usable service (missing, or stopped with no working old tunnel).
    None,
}

impl ForwardState {
    pub fn glyph(self) -> &'static str {
        match self {
            ForwardState::Normal => "✓",
            ForwardState::Warning => "!",
            ForwardState::Abnormal => "✗",
            ForwardState::Checking => "…",
            ForwardState::None => "–",
        }
    }
}

/// Detailed counts for the `net` header and copied snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProxyCounts {
    pub total: usize,
    pub ok: usize,
    pub warn: usize,
    pub fail: usize,
    pub unchecked: usize,
    pub stopped: usize,
    pub missing: usize,
}

impl ProxyCounts {
    pub fn add(&mut self, h: Health) {
        self.total += 1;
        match h {
            Health::Ok => self.ok += 1,
            Health::Warn => self.warn += 1,
            Health::Fail => self.fail += 1,
            Health::Unchecked => self.unchecked += 1,
            Health::Stopped => self.stopped += 1,
            Health::Missing => self.missing += 1,
        }
    }
}

pub fn is_loopback(addr: &str) -> bool {
    let a = addr.trim();
    if a.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = a
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(a);
    bare.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

impl ProxyState {
    pub fn relevant_listeners(&self) -> Vec<&Listener> {
        let Some(probe) = &self.remote.last else {
            return Vec::new();
        };
        if probe.ssh_error.is_some() {
            return Vec::new();
        }
        let port = self
            .local
            .port()
            .or(probe.env_port)
            .or_else(|| probe.listeners.first().map(|l| l.port));
        match port {
            Some(p) => probe.listeners.iter().filter(|l| l.port == p).collect(),
            None => probe.listeners.iter().collect(),
        }
    }

    /// Human-readable configuration warnings. These never classify a failed
    /// reachability check as healthy; they explain the yellow `!` state and add
    /// detail to the `net` view note line.
    pub fn warnings(&self, settings: &ProxySettings) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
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
        if !probe.env_present {
            out.push(format!("remote {} missing", settings.remote_env));
        } else if probe.env_port.is_none() {
            out.push(format!(
                "remote {} has no loopback proxy port",
                settings.remote_env
            ));
        }
        if let (Some(env_port), Some(tunnel_port)) = (probe.env_port, self.local.port()) {
            if env_port != tunnel_port {
                out.push(format!("env port {env_port} ≠ tunnel port {tunnel_port}"));
            }
        }
        let listeners = self.relevant_listeners();
        if let Some(exp) = self.local.port() {
            if !listeners.iter().any(|l| l.port == exp) {
                out.push(format!("tunnel port {exp} is not listening"));
            }
        }
        if let Some(exposed) = probe.listeners.iter().find(|l| !is_loopback(&l.addr)) {
            out.push(format!(
                "listener exposed on {}:{} (not loopback; proxy_on still works, but the remote port is open to the remote network — check sshd GatewayPorts)",
                exposed.addr, exposed.port
            ));
        }
        out
    }

    /// Collapse the detailed health into the compact host-heading badge:
    /// normal, abnormal, checking or no service. Warnings count as abnormal.
    pub fn forward_state(&self, settings: &ProxySettings) -> ForwardState {
        match self.health(settings) {
            Health::Ok => ForwardState::Normal,
            Health::Warn => ForwardState::Warning,
            Health::Unchecked => ForwardState::Checking,
            Health::Missing | Health::Stopped => ForwardState::None,
            Health::Fail => ForwardState::Abnormal,
        }
    }

    pub fn health(&self, settings: &ProxySettings) -> Health {
        let warnings = self.warnings(settings);
        let has_warn = !warnings.is_empty();
        // The primary question is whether `proxy_on` actually works: a remote
        // env with a loopback port that passes the HTTPS check. Local launchd
        // state is secondary, because an older tunnel can keep serving after
        // the LaunchAgent has stopped or started crash-looping.
        if let Some(probe) = &self.remote.last {
            if probe.ssh_error.is_none()
                && probe.env_present
                && probe.env_port.is_some()
                && matches!(probe.reach, Reach::Ok { .. })
            {
                return if has_warn { Health::Warn } else { Health::Ok };
            }
        }
        // Not usable (or not confirmed): diagnose the forwarding service.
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
                        return Health::Fail;
                    }
                    match &probe.reach {
                        Reach::Timeout | Reach::Failed(_) => Health::Fail,
                        Reach::Ok { .. } => Health::Warn,
                        Reach::Unchecked => {
                            if has_warn {
                                Health::Warn
                            } else {
                                Health::Unchecked
                            }
                        }
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn settings() -> ProxySettings {
        ProxySettings {
            label: "com.example.remote_proxy".into(),
            upstream: "127.0.0.1:7897".into(),
            port_base: 27890,
            remote_env: ".config/proxy.env".into(),
        }
    }

    const SAMPLE_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>KeepAlive</key>
    <true/>
    <key>Label</key>
    <string>com.example.remote_proxy.node-a</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Users/alice/.local/bin/ssh-node-a</string>
        <string>-F</string>
        <string>/dev/null</string>
        <string>-R</string>
        <string>127.0.0.1:27894:127.0.0.1:7897</string>
        <string>node-a</string>
    </array>
    <key>StandardErrorPath</key>
    <string>/tmp/remote_proxy-node-a.err.log</string>
    <key>StandardOutPath</key>
    <string>/tmp/remote_proxy-node-a.out.log</string>
</dict>
</plist>
"#;

    #[test]
    fn settings_defaults_and_validation() {
        let s = ProxySettings::default();
        assert_eq!(s.label, DEFAULT_LABEL);
        assert_eq!(s.upstream, DEFAULT_UPSTREAM);
        assert_eq!(s.port_base, DEFAULT_PORT_BASE);
        assert_eq!(s.remote_env, DEFAULT_REMOTE_ENV);

        let mut s = settings();
        s.apply("port-base", "30000");
        s.apply("upstream", "127.0.0.1:8080");
        s.apply("remote-env", ".config/other.env");
        s.apply("label", "com.example.proxy");
        assert_eq!(s.port_base, 30000);
        assert_eq!(s.upstream, "127.0.0.1:8080");
        assert_eq!(s.remote_env, ".config/other.env");
        assert_eq!(s.label, "com.example.proxy");

        // Invalid values are ignored rather than embedded in commands/paths.
        s.apply("label", "bad label");
        s.apply("label", "../escape");
        s.apply("upstream", "127.0.0.1");
        s.apply("port-base", "80");
        s.apply("remote-env", "/etc/passwd");
        s.apply("remote-env", "../secret");
        s.apply("remote-env", ".config/a b");
        assert_eq!(s.label, "com.example.proxy");
        assert_eq!(s.upstream, "127.0.0.1:8080");
        assert_eq!(s.port_base, 30000);
        assert_eq!(s.remote_env, ".config/other.env");
    }

    #[test]
    fn parses_forward_specs() {
        let f = parse_forward("127.0.0.1:27894:127.0.0.1:7897").unwrap();
        assert_eq!(f.bind, "127.0.0.1");
        assert_eq!(f.port, 27894);
        assert_eq!(f.upstream, "127.0.0.1:7897");
        let f = parse_forward("27894:localhost:7897").unwrap();
        assert_eq!(f.bind, "127.0.0.1");
        assert_eq!(f.port, 27894);
        assert_eq!(f.upstream, "localhost:7897");
        assert!(parse_forward("0.0.0.0:27894:127.0.0.1:7897").is_some());
        assert!(parse_forward("bad").is_none());
        assert!(parse_forward("127.0.0.1:0:127.0.0.1:7897").is_none());
        assert!(parse_forward("127.0.0.1:99999:127.0.0.1:7897").is_none());
    }

    #[test]
    fn parses_xml_plist_fields_and_entities() {
        let p = parse_plist(SAMPLE_PLIST).unwrap();
        assert_eq!(p.label.as_deref(), Some("com.example.remote_proxy.node-a"));
        assert_eq!(p.args[0], "/Users/alice/.local/bin/ssh-node-a");
        assert_eq!(forward_from_args(&p.args).unwrap().port, 27894);
        assert_eq!(
            p.stdout.as_deref(),
            Some("/tmp/remote_proxy-node-a.out.log")
        );
        assert_eq!(
            p.stderr.as_deref(),
            Some("/tmp/remote_proxy-node-a.err.log")
        );

        let escaped = parse_plist(
            r#"<plist><dict><key>Label</key><string>a&amp;b</string>
               <key>ProgramArguments</key><array><string>x</string></array></dict></plist>"#,
        )
        .unwrap();
        assert_eq!(escaped.label.as_deref(), Some("a&b"));
        assert_eq!(escaped.args, vec!["x"]);
        assert!(parse_plist("bplist00").is_err());
        assert!(parse_plist("hello").is_err());
    }

    #[test]
    fn parses_launchctl_list_rows() {
        let map = parse_launchctl_list(
            "PID\tStatus\tLabel\n95661\t0\tcom.example.remote_proxy.a\n-\t0\tcom.example.remote_proxy.b\n12\t78\tcom.example.remote_proxy.c\n",
        );
        assert_eq!(
            map.get("com.example.remote_proxy.a"),
            Some(&(Some(95661), Some(0)))
        );
        assert_eq!(
            map.get("com.example.remote_proxy.b"),
            Some(&(None, Some(0)))
        );
        assert_eq!(
            map.get("com.example.remote_proxy.c"),
            Some(&(Some(12), Some(78)))
        );
    }

    #[test]
    fn parses_remote_probe_records_and_failures() {
        let ok = parse_probe(
            "E\t1\t27894\nL\t27894\t127.0.0.1\nL\t27894\t0.0.0.0\nC\t27894\t204\t0.014\t0\n",
        );
        assert!(ok.env_present);
        assert_eq!(ok.env_port, Some(27894));
        assert_eq!(ok.listeners.len(), 2);
        assert_eq!(
            ok.reach,
            Reach::Ok {
                code: 204,
                latency_ms: 14
            }
        );

        let timeout = parse_probe("E\t1\t27894\nC\t27894\t000\t8.001\t28\n");
        assert_eq!(timeout.reach, Reach::Timeout);

        let bad = parse_probe("E\t1\t27894\nC\t27894\t502\t0.2\t0\n");
        assert_eq!(bad.reach, Reach::Failed("http 502".into()));

        let no_env = parse_probe("E\t0\t-\nC\t27894\t204\t0.01\t0\n");
        assert!(!no_env.env_present);
        assert_eq!(no_env.env_port, None);

        let no_port = parse_probe("E\t1\t-\nC\t-\t000\t0\t-1\n");
        assert!(no_port.env_present);
        assert_eq!(no_port.env_port, None);
        assert_eq!(no_port.reach, Reach::Unchecked);
    }

    fn running_state(probe: Option<RemoteProbe>) -> ProxyState {
        let local = LocalService {
            status: LocalStatus::Running,
            label: "com.example.remote_proxy.node-a".into(),
            plist: Some(PathBuf::from("/tmp/x.plist")),
            pid: Some(123),
            program: Some("/usr/local/bin/ssh-node-a".into()),
            forward: parse_forward("127.0.0.1:27894:127.0.0.1:7897"),
            stdout: None,
            stderr: None,
            parse_error: None,
            last_error: None,
            last_exit: None,
            owner_helper: false,
        };
        let checked_at = probe.as_ref().map(|_| "12:00:00".into());
        ProxyState {
            local,
            remote: RemoteState {
                last: probe,
                checked_at,
                checking: false,
            },
        }
    }

    #[test]
    fn health_classifies_reachability_and_configuration_warnings() {
        let s = settings();
        let ok_probe = parse_probe("E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n");
        let st = running_state(Some(ok_probe));
        assert_eq!(st.health(&s), Health::Ok);
        assert!(st.warnings(&s).is_empty());

        let mut exposed = parse_probe("E\t1\t27894\nL\t27894\t0.0.0.0\nC\t27894\t204\t0.014\t0\n");
        exposed.listeners = vec![Listener {
            port: 27894,
            addr: "0.0.0.0".into(),
        }];
        let st = running_state(Some(exposed));
        assert_eq!(st.health(&s), Health::Warn);
        assert!(st.warnings(&s).iter().any(|w| w.contains("exposed")));

        let mismatch = parse_probe(
            "E\t1\t27899\nL\t27894\t127.0.0.1\nL\t27899\t127.0.0.1\nC\t27899\t204\t0.014\t0\n",
        );
        let st = running_state(Some(mismatch));
        assert_eq!(st.health(&s), Health::Warn);
        assert!(st.warnings(&s).iter().any(|w| w.contains("env port 27899")));

        let missing_env = parse_probe("E\t0\t-\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n");
        let st = running_state(Some(missing_env));
        assert_eq!(st.health(&s), Health::Warn);
        assert!(st.warnings(&s).iter().any(|w| w.contains("missing")));

        let timeout = parse_probe("E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t000\t8.0\t28\n");
        let st = running_state(Some(timeout));
        assert_eq!(st.health(&s), Health::Fail);

        let ssh = RemoteProbe {
            ssh_error: Some("Connection timed out".into()),
            ..Default::default()
        };
        let st = running_state(Some(ssh));
        assert_eq!(st.health(&s), Health::Fail);

        let st = running_state(None);
        assert_eq!(st.health(&s), Health::Unchecked);

        let mut stopped = st.clone();
        stopped.local.status = LocalStatus::Stopped;
        assert_eq!(stopped.health(&s), Health::Stopped);
        stopped.local.status = LocalStatus::Missing;
        assert_eq!(stopped.health(&s), Health::Missing);

        // A stopped LaunchAgent can still have an older tunnel serving the
        // remote port. If proxy_on works, the host is healthy; launchd state is
        // only a diagnostic.
        let ok_probe = parse_probe("E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n");
        let mut stopped_works = running_state(Some(ok_probe.clone()));
        stopped_works.local.status = LocalStatus::Stopped;
        stopped_works.local.last_error =
            Some("remote port forwarding failed for listen port 27894".into());
        assert_eq!(stopped_works.health(&s), Health::Ok);
        assert!(stopped_works.warnings(&s).is_empty());
        assert_eq!(stopped_works.forward_state(&s), ForwardState::Normal);

        // If HTTP succeeds only via the expected tunnel port but the remote
        // proxy.env that proxy_on sources is missing, proxy_on is not usable.
        let missing_env = parse_probe("E\t0\t-\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n");
        let mut stopped_without_env = running_state(Some(missing_env));
        stopped_without_env.local.status = LocalStatus::Stopped;
        assert_eq!(stopped_without_env.health(&s), Health::Stopped);
    }

    #[test]
    fn forward_state_collapses_health_to_normal_abnormal_checking_none() {
        let s = settings();
        let ok_probe = parse_probe("E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n");
        let ok = running_state(Some(ok_probe.clone()));
        assert_eq!(ok.forward_state(&s), ForwardState::Normal);

        let timeout = parse_probe("E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t000\t8.0\t28\n");
        let mut bad = running_state(Some(timeout));
        assert_eq!(bad.forward_state(&s), ForwardState::Abnormal);

        // Stopped locally but an existing tunnel still works -> normal.
        let mut stopped_ok = running_state(Some(ok_probe.clone()));
        stopped_ok.local.status = LocalStatus::Stopped;
        assert_eq!(stopped_ok.forward_state(&s), ForwardState::Normal);

        let mut exposed_probe = ok.remote.last.clone().unwrap();
        exposed_probe.listeners = vec![Listener {
            port: 27894,
            addr: "0.0.0.0".into(),
        }];
        let exposed = running_state(Some(exposed_probe));
        assert_eq!(exposed.health(&s), Health::Warn);
        assert_eq!(exposed.forward_state(&s), ForwardState::Warning);

        let checking = running_state(None);
        assert_eq!(checking.forward_state(&s), ForwardState::Checking);

        bad.local.status = LocalStatus::Stopped;
        assert_eq!(bad.forward_state(&s), ForwardState::None);
        bad.local.status = LocalStatus::Missing;
        assert_eq!(bad.forward_state(&s), ForwardState::None);

        let mut counts = ProxyCounts::default();
        for h in [
            Health::Ok,
            Health::Warn,
            Health::Fail,
            Health::Stopped,
            Health::Unchecked,
            Health::Missing,
        ] {
            counts.add(h);
        }
        assert_eq!(
            counts,
            ProxyCounts {
                total: 6,
                ok: 1,
                warn: 1,
                fail: 1,
                unchecked: 1,
                stopped: 1,
                missing: 1,
            }
        );
    }

    #[test]
    fn reads_last_meaningful_launch_error_from_stderr_tail() {
        let dir = std::env::temp_dir().join(format!("rs-proxy-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("err.log");
        std::fs::write(
            &log,
            "Error: older failure\n\
             ** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
             Error: remote port forwarding failed for listen port 27894\n\
             ** This session may be vulnerable to \"store now, decrypt later\" attacks.\n\
             ** The server may need to be upgraded. See https://openssh.com/pq.html\n",
        )
        .unwrap();
        assert_eq!(
            read_last_launch_error(log.to_str().unwrap()).as_deref(),
            Some("remote port forwarding failed for listen port 27894")
        );
        assert!(read_last_launch_error(dir.join("missing.log").to_str().unwrap()).is_none());
        assert!(read_last_launch_error("relative.err").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_local_reads_plists_and_fake_launchctl() {
        let dir = std::env::temp_dir().join(format!("rs-proxy-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("com.example.remote_proxy.node-a.plist"),
            SAMPLE_PLIST,
        )
        .unwrap();
        let launchctl = dir.join("launchctl");
        std::fs::write(
            &launchctl,
            "#!/bin/sh\nprintf 'PID\\tStatus\\tLabel\\n4242\\t0\\tcom.example.remote_proxy.node-a\\n'\\n",
        )
        .unwrap();
        std::fs::set_permissions(&launchctl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let names = vec!["node-a".to_string(), "node-b".to_string()];
        let locals = scan_local_with(&names, &settings(), &agents, launchctl.to_str().unwrap());
        assert_eq!(locals[0].status, LocalStatus::Running);
        assert_eq!(locals[0].pid, Some(4242));
        assert_eq!(locals[0].port(), Some(27894));
        assert_eq!(
            locals[0].stdout.as_deref(),
            Some("/tmp/remote_proxy-node-a.out.log")
        );
        assert_eq!(locals[1].status, LocalStatus::Missing);
        assert!(locals[1].plist.is_none());

        // Without launchctl the plist is still discovered, but not running.
        let locals = scan_local_with(
            &names,
            &settings(),
            &agents,
            dir.join("no-such-launchctl").to_str().unwrap(),
        );
        assert_eq!(locals[0].status, LocalStatus::Stopped);
        assert!(locals[0].forward.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

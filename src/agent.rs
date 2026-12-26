// Agent view: read-only Magpie/agent state for each host plus the small
// pieces of Magpie's CLI that can be called locally (gateway keys). Active
// changes live in agent_ops.rs.

use std::collections::HashMap;
use std::env;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::hosts::home_dir;
use crate::magpie::{self, MagpieProbe, ProviderCheck};
use crate::probe::SshOpts;
use crate::proxy::{self, ProxyState};

pub const AGENT_IDS: [&str; 4] = ["claude", "pi", "codex", "agy"];
pub const AGENT_NAMES: [&str; 4] = ["Claude Code", "Pi", "Codex", "agy"];
/// Magpie's row name for `agy` (Antigravity CLI). Other detected `magpie ls`
/// rows are appended after the four fixed harnesses.
pub const AGY_MAGPIE_NAME: &str = "Antigravity CLI";

pub fn is_core_agent(id: &str) -> bool {
    AGENT_IDS.contains(&id)
}

pub fn core_agent_name(id: &str) -> Option<&'static str> {
    AGENT_IDS
        .iter()
        .position(|x| *x == id)
        .map(|i| AGENT_NAMES[i])
}

/// The four harnesses that are always listed (even when absent).
pub fn core_agent_rows() -> Vec<AgentRow> {
    AGENT_IDS
        .iter()
        .enumerate()
        .map(|(i, id)| AgentRow {
            id: (*id).to_string(),
            name: AGENT_NAMES[i].to_string(),
            installed: false,
            cli_missing: false,
            model: None,
        })
        .collect()
}

/// Stable selector/id derived from a `magpie ls` display name, for example
/// `OpenCode` -> `opencode`, `VS Code` -> `vs-code`, `T3 Code` -> `t3-code`.
pub fn agent_id_from_name(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "agent".into()
    } else {
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub installed: bool,
    /// Magpie's config exists but its CLI binary is missing.
    pub cli_missing: bool,
    /// Current model as reported by Magpie, if any.
    pub model: Option<String>,
}

impl AgentRow {
    pub fn display_name(&self) -> String {
        self.name.clone()
    }

    /// Selector accepted by `magpie <agent> ...`: the canonical id for the
    /// four built-ins, and the display name from `magpie ls` for dynamically
    /// detected harnesses (Magpie accepts names such as `OpenCode` or
    /// `VS Code`, while a slug like `vs-code` is not a valid selector).
    pub fn magpie_selector(&self) -> &str {
        if is_core_agent(&self.id) {
            &self.id
        } else {
            &self.name
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentProbe {
    pub ssh_error: Option<String>,
    /// The read-only tunnel/Magpie part of the same SSH round trip.
    pub magpie: MagpieProbe,
    pub magpie_bin: Option<String>,
    pub role: Option<String>,
    pub provider: ProviderCheck,
    pub provider_root: Option<String>,
    pub provider_key_set: bool,
    pub provider_models: Vec<String>,
    pub provider_fetched: Option<String>,
    pub daemon_installed: bool,
    pub daemon_state: String,
    pub daemon_proxy_port: Option<u16>,
    pub daemon_path_ok: bool,
    pub linger: Option<bool>,
    pub agents: Vec<AgentRow>,
}

impl AgentProbe {
    pub fn installed(&self) -> bool {
        self.magpie.installed
    }

    pub fn running(&self) -> bool {
        self.magpie.running
    }

    pub fn version(&self) -> Option<&str> {
        self.magpie.version.as_deref()
    }

    pub fn daemon_active(&self) -> bool {
        self.daemon_state == "active"
    }

    pub fn provider_exists(&self) -> bool {
        !matches!(self.provider, ProviderCheck::Missing)
    }

    pub fn agent(&self, id: &str) -> Option<&AgentRow> {
        self.agents.iter().find(|a| a.id == id)
    }

    pub fn row(&self, id: &str) -> AgentRow {
        self.agent(id).cloned().unwrap_or_else(|| AgentRow {
            id: id.to_string(),
            name: core_agent_name(id).unwrap_or(id).to_string(),
            installed: false,
            cli_missing: false,
            model: None,
        })
    }

    /// All rows to display: four fixed harnesses plus any extra detected
    /// `magpie ls` entries. Older/synthetic probes without rows fall back to
    /// the fixed four.
    pub fn rows_or_core(&self) -> Vec<AgentRow> {
        if self.agents.is_empty() {
            core_agent_rows()
        } else {
            self.agents.clone()
        }
    }

    pub fn default_model(&self) -> Option<String> {
        self.provider_models
            .iter()
            .find(|m| m.starts_with("mac/auto/"))
            .or_else(|| self.provider_models.first())
            .cloned()
    }

    /// Extra diagnostics that are not already visible in the three compact
    /// fact lines. Facts such as "not running", "linger off", a missing or
    /// mismatched provider and an empty model list are rendered inline once,
    /// so repeating them here would make every host block noisy. The only
    /// extra warning kept is daemon proxy-env drift, which has no inline
    /// counterpart.
    pub fn warnings(&self, _tunnel_port: u16, proxy_port: Option<u16>) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(e) = &self.ssh_error {
            out.push(format!("ssh: {e}"));
            return out;
        }
        if !self.installed() {
            return out;
        }
        if let Some(p) = proxy_port {
            if let Some(d) = self.daemon_proxy_port {
                if d != p {
                    out.push(format!(
                        "daemon env proxy 127.0.0.1:{d} ≠ current proxy 127.0.0.1:{p} (Apply refreshes the daemon)"
                    ));
                }
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentState {
    pub last: Option<AgentProbe>,
    pub checked_at: Option<String>,
    pub checking: bool,
}

impl AgentState {
    pub fn new() -> AgentState {
        AgentState::default()
    }
}

/// Magpie's remote-magpie provider root normalization: bare host:port gets
/// http://, trailing slashes and API paths are removed.
pub fn normalize_root(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut s = if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    };
    while s.ends_with('/') {
        s.pop();
    }
    for suffix in [
        "/v1/messages/count_tokens",
        "/v1/messages",
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/systemone",
        "/v1/embeddings",
        "/v1/rerank",
        "/v1/decisions",
        "/v1/audio/transcriptions",
        "/v1/audio/translations",
        "/v1/audio/speech",
        "/v1/images/generations",
        "/v1/images/edits",
        "/v1/videos",
        "/v1",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    if s.is_empty() || !s.contains("://") {
        None
    } else {
        Some(s)
    }
}

pub fn desired_root(tunnel_port: u16) -> String {
    format!("http://127.0.0.1:{tunnel_port}")
}

/// Strip ANSI CSI/OSC sequences and control characters from a CLI line.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for x in chars.by_ref() {
                        if ('@'..='~').contains(&x) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(x) = chars.next() {
                        if x == '\x07' {
                            break;
                        }
                        if x == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {
                    let _ = chars.next();
                }
            }
            continue;
        }
        if !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn clean(s: &str) -> String {
    strip_ansi(s).trim().to_string()
}

/// Model column of a `magpie ls` row: the first value before `·`. Rows such
/// as desktop integrations print `provider magpie` or `—`; those are not
/// model references and are left empty.
fn ls_row_model(rest: &str) -> Option<String> {
    // The first table column ends at a run of two or more spaces (Magpie's
    // tabwriter separates columns that way). The model is either that whole
    // column (`demo-current`, `—`, `provider magpie`) or its first value
    // before the `·` separator (`magpie/auto/demo · small ...`).
    let trimmed = rest.trim();
    let end = trimmed.find("  ").unwrap_or(trimmed.len());
    let first = trimmed[..end].trim();
    let usable = !first.is_empty()
        && first != "—"
        && !first.contains("CLI not found")
        && !first.contains("effort")
        && !first.to_ascii_lowercase().starts_with("provider ")
        && !first.eq_ignore_ascii_case("not detected");
    if usable {
        Some(first.chars().take(120).collect())
    } else {
        None
    }
}

fn parse_ls_line(line: &str) -> Option<(String, String)> {
    let l = clean(line);
    if l.is_empty() {
        return None;
    }
    // Columns are separated by runs of two or more spaces (magpie's table
    // writer); names themselves may contain single spaces.
    let mut parts = l.split("  ").map(str::trim).filter(|p| !p.is_empty());
    let name = parts.next()?.to_string();
    let rest = l[name.len()..].trim().to_string();
    Some((name, rest))
}

fn row_name_matches(row: &str, name: &str) -> bool {
    let Some(rest) = row.strip_prefix(name) else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

fn parse_provider_url(line: &str) -> Option<&str> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() >= 2 && matches!(f[0], "chat" | "responses" | "anthropic") {
        Some(f[1])
    } else {
        None
    }
}

/// Parse the combined MAGPIE_PROBE + AGENT_PROBE_EXTRA output. Unknown or
/// unparseable lines are ignored; a malformed provider record degrades to
/// ProviderCheck::Unknown instead of a hard failure.
pub fn parse_probe(text: &str) -> AgentProbe {
    let magpie = magpie::parse_probe(text);
    let mut out = AgentProbe {
        magpie,
        daemon_state: "none".into(),
        provider: ProviderCheck::Unknown,
        agents: core_agent_rows(),
        ..Default::default()
    };
    let mut ls_rows: Vec<(String, String)> = Vec::new();
    let mut model_outputs: HashMap<String, (i32, String)> = HashMap::new();
    let mut provider_lines: Vec<String> = Vec::new();
    let mut provider_rc: Option<i32> = None;
    let mut provider_err = String::new();
    let mut provider_seen_cmd = false;
    let mut provider_url: Option<String> = None;
    let mut provider_key = false;
    let mut provider_models: Vec<String> = Vec::new();
    let mut provider_fetched: Option<String> = None;
    for raw in text.lines() {
        let f: Vec<&str> = raw.split('\t').collect();
        match f.first().copied() {
            Some("AX") if f.len() >= 2 => {
                let b = clean(f[1]);
                if !b.is_empty() && b != "-" {
                    out.magpie_bin = Some(b);
                }
            }
            Some("AR") if f.len() >= 2 => {
                let r = clean(f[1]);
                if !r.is_empty() && r != "-" {
                    out.role = Some(r);
                }
            }
            Some("AL") if f.len() >= 2 => {
                let line = f[1..].join("\t");
                if let Some(row) = parse_ls_line(&line) {
                    ls_rows.push(row);
                }
            }
            Some("AM") if f.len() >= 4 => {
                let id = clean(f[1]);
                let rc = f[2].trim().parse::<i32>().unwrap_or(-1);
                let text = clean(&f[3..].join("\t"));
                model_outputs.insert(id, (rc, text));
            }
            Some("PX") if f.len() >= 2 => {
                provider_seen_cmd = true;
                provider_rc = f[1].trim().parse::<i32>().ok();
                provider_err = f.get(2).map(|s| clean(s)).unwrap_or_default();
            }
            Some("PV") if f.len() >= 2 => {
                let line = clean(&f[1..].join("\t"));
                if !line.is_empty() {
                    provider_lines.push(line);
                }
            }
            Some("AD") if f.len() >= 5 => {
                out.daemon_installed = f[1].trim() == "1";
                let st = clean(f[2]);
                out.daemon_state = if st.is_empty() { "none".into() } else { st };
                out.daemon_proxy_port = f[3].trim().parse::<u16>().ok().filter(|p| *p > 0);
                out.daemon_path_ok = f[4].trim() == "1";
            }
            Some("AI") if f.len() >= 2 => {
                out.linger = match f[1].trim() {
                    "yes" => Some(true),
                    "no" => Some(false),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    // Agents: rows in `magpie ls` are detected agents only. The four fixed
    // harnesses always appear; any additional detected row (for example
    // OpenCode) is appended after them using a stable slug and the model from
    // the ls row. No extra per-agent CLI query is run for extra rows, so the
    // probe stays read-only and bounded.
    let mut used_ls = vec![false; ls_rows.len()];
    for row in &mut out.agents {
        let target = if row.id == "agy" {
            AGY_MAGPIE_NAME
        } else {
            row.name.as_str()
        };
        let found = ls_rows
            .iter()
            .enumerate()
            .find(|(i, (name, _))| !used_ls[*i] && row_name_matches(name, target));
        let found = found.map(|(i, row_ref)| {
            used_ls[i] = true;
            row_ref
        });
        if let Some((_, rest)) = found {
            if rest.contains("CLI not found") {
                row.cli_missing = true;
            } else {
                row.installed = true;
            }
        }
        if let Some((rc, text)) = model_outputs.get(&row.id) {
            if *rc == 0 && !text.is_empty() {
                let value = text
                    .rsplit_once(" model ")
                    .map(|(_, v)| v.trim())
                    .unwrap_or(text.trim());
                if !value.is_empty() && value != "default" && value != "—" {
                    row.model = Some(value.chars().take(120).collect());
                }
            }
        }
        if row.model.is_none() {
            if let Some((_, rest)) = found {
                row.model = ls_row_model(rest);
            }
        }
    }
    let mut used_ids: Vec<String> = out.agents.iter().map(|r| r.id.clone()).collect();
    for (idx, (name, rest)) in ls_rows.iter().enumerate() {
        if used_ls[idx] {
            continue;
        }
        let low = rest.to_ascii_lowercase();
        let cli_missing = rest.contains("CLI not found");
        if low.contains("not detected") && !cli_missing {
            continue;
        }
        // `magpie ls` can also list the desktop `Antigravity` row (and a
        // duplicate CLI alias). `agy` is already represented by the core
        // `Antigravity CLI` row, and the UI displays it only as `agy`.
        if name.eq_ignore_ascii_case("Antigravity") || name.eq_ignore_ascii_case(AGY_MAGPIE_NAME) {
            continue;
        }
        let base = agent_id_from_name(name);
        let mut id = base.clone();
        let mut n = 2usize;
        while used_ids.iter().any(|u| u == &id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        used_ids.push(id.clone());
        out.agents.push(AgentRow {
            id,
            name: name.clone(),
            installed: !cli_missing,
            cli_missing,
            model: ls_row_model(rest),
        });
    }
    for line in &provider_lines {
        if let Some(u) = parse_provider_url(line) {
            if provider_url.is_none() {
                provider_url = Some(u.to_string());
            }
        }
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("key ") {
            let rest = rest.trim();
            if !rest.is_empty() && rest != "—" && rest != "-" {
                provider_key = true;
            }
        }
        if let Some(first) = t.split_whitespace().next() {
            if first.starts_with("mac/") && provider_models.len() < 200 {
                provider_models.push(first.chars().take(160).collect());
            }
        }
        if let Some(rest) = t.strip_prefix("models ") {
            let rest = rest.trim();
            if let Some((_, fetched)) = rest.rsplit_once("fetched ") {
                provider_fetched = Some(format!("fetched {}", fetched.trim()));
            } else if rest.starts_with("10 exposed") || rest.contains("exposed") {
                provider_fetched = Some(rest.chars().take(80).collect());
            }
        }
    }
    // Also accept model lines printed outside PV (defensive).
    if !provider_seen_cmd && out.magpie.installed {
        provider_err = "provider probe missing".into();
    }
    if provider_seen_cmd && provider_rc.unwrap_or(1) != 0 {
        let low = provider_err.to_ascii_lowercase();
        if low.contains("no provider")
            || low.contains("not found")
            || low.contains("not configured")
        {
            out.provider = ProviderCheck::Missing;
        } else {
            out.provider = ProviderCheck::Unknown;
        }
    } else if provider_seen_cmd {
        if let Some(u) = provider_url.clone() {
            let root = normalize_root(&u);
            out.provider_root = root.clone();
            out.provider = match root {
                Some(_) => ProviderCheck::Mismatch(u),
                None => ProviderCheck::Unknown,
            };
        } else if !provider_lines.is_empty() || provider_rc == Some(0) {
            out.provider = ProviderCheck::Unknown;
        }
        out.provider_key_set = provider_key;
        out.provider_models = provider_models;
        out.provider_fetched = provider_fetched;
    }
    out
}

/// Re-classify a provider after parsing its root. Mismatch stores the
/// normalized root, which is what both the UI and the writer compare.
pub fn classify_provider(probe: &mut AgentProbe, tunnel_port: u16) {
    let Some(root) = probe.provider_root.as_deref() else {
        return;
    };
    let want = desired_root(tunnel_port);
    probe.provider = if root.eq_ignore_ascii_case(&want) {
        ProviderCheck::Points
    } else {
        ProviderCheck::Mismatch(root.to_string())
    };
}

pub fn parse_agent_probe(text: &str, tunnel_port: u16) -> AgentProbe {
    let mut p = parse_probe(text);
    classify_provider(&mut p, tunnel_port);
    p
}

// ------------------------------------------------------------- probe shell --

/// Extra records appended after magpie::MAGPIE_PROBE in the same `sh -s`
/// session. It emits only tab-separated typed records; no secret is read.
pub const AGENT_PROBE_EXTRA: &str = r#"
if [ -n "$magpie_bin" ]; then
    __rs_bin=$(command -v "$magpie_bin" 2>/dev/null || printf '%s' "$magpie_bin")
    printf 'AX\t%s\n' "$__rs_bin"
    __rs_role=$(limited 4 "$magpie_bin" status --json 2>/dev/null | sed -n 's/.*"role"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    printf 'AR\t%s\n' "${__rs_role:--}"
    limited 5 "$magpie_bin" ls 2>/dev/null | while IFS= read -r __rs_line; do
        printf 'AL\t%s\n' "$__rs_line"
    done
    for __rs_id in claude pi codex agy; do
        __rs_raw=$(limited 4 "$magpie_bin" "$__rs_id" model 2>/dev/null)
        __rs_rc=$?
        __rs_out=$(printf '%s\n' "$__rs_raw" | tr '\n' ' ')
        printf 'AM\t%s\t%s\t%s\n' "$__rs_id" "$__rs_rc" "$__rs_out"
    done
    __rs_pout=$(limited 5 "$magpie_bin" provider show mac 2>&1)
    __rs_prc=$?
    __rs_pline=$(printf '%s\n' "$__rs_pout" | head -n 1)
    printf 'PX\t%s\t%s\n' "$__rs_prc" "$__rs_pline"
    if [ "$__rs_prc" -eq 0 ]; then
        printf '%s\n' "$__rs_pout" | while IFS= read -r __rs_line; do
            printf 'PV\t%s\n' "$__rs_line"
        done
    fi
else
    printf 'AX\t-\nAR\t-\n'
fi
__rs_unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/magpie.service"
if [ -f "$__rs_unit" ]; then
    __rs_inst=1
    __rs_state=$(systemctl --user is-active magpie.service 2>/dev/null | head -n 1)
    case $__rs_state in ''|*[!a-z-]*) __rs_state=unknown ;; esac
    __rs_prox=$(grep -E '^Environment="(http|https|HTTP|HTTPS|all|ALL)_proxy=' "$__rs_unit" 2>/dev/null | sed -n 's/.*127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' | head -n 1)
    case $__rs_prox in ''|*[!0-9]*) __rs_prox=- ;; esac
    if grep -q '^Environment="[^"]*PATH=[^"]*\.local/bin' "$__rs_unit" 2>/dev/null; then __rs_path=1; else __rs_path=0; fi
else
    __rs_inst=0; __rs_state=none; __rs_prox=-; __rs_path=0
fi
printf 'AD\t%s\t%s\t%s\t%s\n' "$__rs_inst" "$__rs_state" "$__rs_prox" "$__rs_path"
__rs_user="${USER:-$(id -un)}"
__rs_linger=$(loginctl show-user "$__rs_user" -p Linger --value 2>/dev/null | head -n 1)
if [ -z "$__rs_linger" ]; then
    __rs_linger=$(loginctl show-user "$__rs_user" -p Linger 2>/dev/null | sed -n 's/^Linger=//p' | head -n 1)
fi
case $__rs_linger in yes|no) ;; *) __rs_linger=- ;; esac
printf 'AI\t%s\n' "$__rs_linger"
"#;

fn probe_timeout(opts: &SshOpts) -> Duration {
    // The combined script runs several bounded Magpie CLI commands.
    Duration::from_secs(opts.probe_timeout.max(28))
}

pub fn probe_remote(
    alias: &str,
    opts: &SshOpts,
    tunnel_port: u16,
    upstream_port: u16,
) -> AgentProbe {
    let remote_cmd = format!(
        "RS_MAGPIE_PORT='{}' RS_MAGPIE_UPSTREAM_PORT='{}' sh -s",
        tunnel_port, upstream_port
    );
    let script = format!("{}\n{}\n", magpie::MAGPIE_PROBE, AGENT_PROBE_EXTRA);
    match proxy::run_ssh_script(alias, opts, &remote_cmd, &script, probe_timeout(opts)) {
        Ok(text) => parse_agent_probe(&text, tunnel_port),
        Err(e) => AgentProbe {
            ssh_error: Some(e),
            magpie: MagpieProbe {
                ssh_error: Some("agent probe failed".into()),
                ..Default::default()
            },
            daemon_state: "none".into(),
            provider: ProviderCheck::Unknown,
            agents: core_agent_rows(),
            ..Default::default()
        },
    }
}

// --------------------------------------------------------- local Magpie ----

/// Local Mac Magpie program. REMOTE_STATE_MAGPIE overrides it for tests.
pub fn local_magpie_program() -> String {
    if let Ok(v) = env::var("REMOTE_STATE_MAGPIE") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    let home = home_dir().join(".local/bin/magpie");
    if home.is_file() {
        return home.display().to_string();
    }
    if let Ok(path) = env::var("PATH") {
        for dir in env::split_paths(&path) {
            let p = dir.join("magpie");
            if p.is_file() {
                return p.display().to_string();
            }
        }
    }
    "magpie".into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayKey {
    pub id: String,
    pub name: String,
    pub state: String,
    pub masked: String,
    pub access: String,
}

/// Parse `magpie gateway-key list` (tabwriter columns, no JSON in Magpie).
pub fn parse_gateway_keys(text: &str) -> Vec<GatewayKey> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = clean(raw);
        if line.is_empty() || line.starts_with("ID ") || line.starts_with("ID\t") {
            continue;
        }
        let cols: Vec<&str> = line
            .split("  ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if cols.len() < 4 {
            continue;
        }
        let id = cols[0].to_string();
        if id.is_empty() || id == "ID" {
            continue;
        }
        let access = cols.last().copied().unwrap_or("").to_string();
        out.push(GatewayKey {
            id,
            name: cols[1].to_string(),
            state: cols[2].to_string(),
            masked: cols[3].to_string(),
            access,
        });
    }
    out
}

pub fn list_local_gateway_keys(
    program: &str,
    timeout: Duration,
) -> Result<Vec<GatewayKey>, String> {
    let mut child = Command::new(program)
        .args(["gateway-key", "list"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let out = wait_output(&mut child, timeout)?;
    if !out.status.success() {
        return Err(format!(
            "{} gateway-key list failed: {}",
            program,
            clean(&String::from_utf8_lossy(&out.stderr))
        ));
    }
    Ok(parse_gateway_keys(&String::from_utf8_lossy(&out.stdout)))
}

fn wait_output(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                use std::io::Read;
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = o.read_to_end(&mut stdout);
                }
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_end(&mut stderr);
                }
                let status = child.wait().map_err(|e| format!("wait failed: {e}"))?;
                return Ok(std::process::Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    }
}

/// Run a local Magpie command that prints the new secret once on stdout.
/// The returned secret is kept in memory only by the caller.
pub fn local_key_secret(
    program: &str,
    action: &str,
    arg: &str,
    timeout: Duration,
) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(["gateway-key", action, arg])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let out = wait_output(&mut child, timeout)?;
    if !out.status.success() {
        return Err(format!(
            "magpie gateway-key {action} failed: {}",
            clean(&String::from_utf8_lossy(&out.stderr))
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let secret = text.trim().to_string();
    if secret.is_empty() || secret.contains('\n') {
        return Err("magpie gateway-key returned no single secret line".into());
    }
    Ok(secret)
}

/// Remove a local Magpie gateway key by id. The id is validated before it is
/// passed to the CLI so a table value can never become an option or extra
/// argument; Magpie's CLI is the only path (internal secret files are never
/// read).
pub fn remove_local_gateway_key(program: &str, id: &str, timeout: Duration) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty()
        || id.len() > 128
        || id.starts_with('-')
        || id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid local gateway key id".into());
    }
    let mut child = Command::new(program)
        .args(["gateway-key", "remove", id])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let out = wait_output(&mut child, timeout)?;
    if !out.status.success() {
        return Err(format!(
            "magpie gateway-key remove failed: {}",
            clean(&String::from_utf8_lossy(&out.stderr))
        ));
    }
    Ok(())
}

/// Remote proxy port from a single probe, only when its end-to-end check
/// passed. A missing or mismatched port is never guessed.
pub fn proxy_port_for_probe(probe: Option<&crate::proxy::RemoteProbe>) -> Option<u16> {
    let probe = probe?;
    if probe.ssh_error.is_some() {
        return None;
    }
    if !matches!(probe.reach, crate::proxy::Reach::Ok { .. }) {
        return None;
    }
    probe.env_port
}

/// Last-known local tunnel health helper used for proxy fallback decisions.
pub fn proxy_port_for_remote(
    proxy: Option<&ProxyState>,
    settings: &crate::proxy::ProxySettings,
) -> Option<u16> {
    let st = proxy?;
    let probe = st.remote.last.as_ref()?;
    if probe.ssh_error.is_some() {
        return None;
    }
    if !matches!(probe.reach, crate::proxy::Reach::Ok { .. }) {
        return None;
    }
    let _ = settings;
    probe.env_port.or_else(|| st.local.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
GL\t34250\t127.0.0.1
GC\t34250\t200\t0.012\t0\t1
GB\t1
GM\t1\t0.1.6896
GP\tpoints\t127.0.0.1:34250
AX\t/home/u/.local/bin/magpie
AR\tserve
AL\t  Claude Code               mac/auto/demo-fast[1m]  ·  effort —  ~/.claude/settings.json
AL\t  Codex                     demo-current  ·  effort medium  ~/.codex/config.toml
AL\t  Antigravity CLI           —  ·  effort —  ~/.gemini/antigravity-cli/settings.json
AL\t  Antigravity               not detected
AL\t  Pi                        magpie/group/demo  ·  thinking —  ~/.pi/agent/settings.json
AM\tclaude\t0\tClaude Code model mac/auto/demo-fast[1m]
AM\tpi\t0\tPi model magpie/group/demo
AM\tcodex\t0\tCodex model demo-current
AM\tagy\t0\tAntigravity CLI model default
PX\t0\t  Remote magpie  mac
PV\t  Remote magpie  mac
PV\t  chat       http://127.0.0.1:34250/v1
PV\t  responses  http://127.0.0.1:34250/v1
PV\t  anthropic  http://127.0.0.1:34250
PV\t  key        sk-…abcd
PV\t  refresh    every 10m  the gateway fetches its list by itself
PV\t  models     2 exposed of 2 from 127.0.0.1:34250 · fetched 8m ago
PV\t             mac/auto/demo-fast  Demo Fast · routing group
PV\t             mac/group/demo  demo · routing group
PV\t  used by    Claude Code, Pi
AD\t1\tactive\t7897\t1
AI\tno
";

    #[test]
    fn parses_full_probe_and_four_agents() {
        let p = parse_agent_probe(SAMPLE, 34250);
        assert!(p.installed() && p.running());
        assert_eq!(p.version(), Some("0.1.6896"));
        assert_eq!(p.role.as_deref(), Some("serve"));
        assert_eq!(p.magpie_bin.as_deref(), Some("/home/u/.local/bin/magpie"));
        assert_eq!(p.provider, ProviderCheck::Points);
        assert!(p.provider_key_set);
        assert_eq!(p.provider_models.len(), 2);
        assert_eq!(p.provider_fetched.as_deref(), Some("fetched 8m ago"));
        assert!(p.daemon_installed && p.daemon_active());
        assert_eq!(p.daemon_proxy_port, Some(7897));
        assert!(p.daemon_path_ok);
        assert_eq!(p.linger, Some(false));
        let claude = p.agent("claude").unwrap();
        assert!(claude.installed);
        assert_eq!(claude.model.as_deref(), Some("mac/auto/demo-fast[1m]"));
        let pi = p.agent("pi").unwrap();
        assert!(pi.installed);
        assert_eq!(pi.model.as_deref(), Some("magpie/group/demo"));
        let codex = p.agent("codex").unwrap();
        assert_eq!(codex.model.as_deref(), Some("demo-current"));
        let agy = p.agent("agy").unwrap();
        assert!(agy.installed);
        assert_eq!(agy.model, None);
        assert_eq!(p.default_model().as_deref(), Some("mac/auto/demo-fast"));
        // Linger and provider state are rendered inline; only daemon env
        // drift is an extra warning.
        assert!(p.warnings(34250, Some(7897)).is_empty());
        assert_eq!(p.agent("agy").unwrap().display_name(), "agy");
    }

    #[test]
    fn ansi_and_cli_missing_are_handled() {
        let text = "\
GB\t1\nGM\t1\t0.1.1\nGP\tmissing\tmac\nAX\tmagpie\nAR\t-\nAL\t  \x1b[1mClaude Code\x1b[0m   CLI not found   ~/.claude/settings.json\nAL\t  Codex   demo-current\nPX\t1\tno provider \"mac\"\nAD\t0\tnone\t-\t0\nAI\t-\n";
        let p = parse_agent_probe(text, 34250);
        assert_eq!(p.provider, ProviderCheck::Missing);
        let c = p.agent("claude").unwrap();
        assert!(!c.installed && c.cli_missing);
        let codex = p.agent("codex").unwrap();
        assert!(codex.installed);
        assert_eq!(codex.model.as_deref(), Some("demo-current"));
        assert!(!p.daemon_installed);
    }

    #[test]
    fn extra_magpie_ls_rows_are_parsed_after_the_four_core_harnesses() {
        let text = "\
GB\t1\nGM\t1\t0.1.1\nAX\tmagpie\nAR\t-\n\
AL\t  Claude Code   mac/auto/x  ·  effort —  ~/.claude/settings.json\n\
AL\t  OpenCode   magpie/auto/demo  ·  small x  ·  effort —  ~/.config/opencode/opencode.jsonc\n\
AL\t  VS Code   —   ~/Library/Application Support/Code/User/settings.json\n\
AL\t  Raycast   provider magpie\n\
AL\t  Antigravity   not detected\n\
AL\t  Antigravity   —  ·  effort —  ~/.antigravity/settings.json\n\
AL\t  New Agent   CLI not found   ~/.new-agent/settings.json\n\
PX\t1\tno provider \"mac\"\nAD\t0\tnone\t-\t0\nAI\t-\n";
        let p = parse_agent_probe(text, 34250);
        let ids: Vec<&str> = p.agents.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "claude",
                "pi",
                "codex",
                "agy",
                "opencode",
                "vs-code",
                "raycast",
                "new-agent"
            ]
        );
        let opencode = p.agent("opencode").unwrap();
        assert_eq!(opencode.name, "OpenCode");
        assert!(opencode.installed);
        assert_eq!(opencode.model.as_deref(), Some("magpie/auto/demo"));
        assert_eq!(opencode.magpie_selector(), "OpenCode");
        let vscode = p.agent("vs-code").unwrap();
        assert_eq!(vscode.name, "VS Code");
        assert!(vscode.installed);
        assert_eq!(vscode.model, None);
        assert_eq!(vscode.magpie_selector(), "VS Code");
        let raycast = p.agent("raycast").unwrap();
        assert_eq!(raycast.model, None);
        let missing = p.agent("new-agent").unwrap();
        assert!(missing.cli_missing && !missing.installed);
        assert!(p.agent("antigravity").is_none());
        assert_eq!(p.agent("claude").unwrap().magpie_selector(), "claude");
        assert_eq!(p.rows_or_core().len(), 8);
    }

    #[test]
    fn provider_roots_follow_magpie_normalization() {
        assert_eq!(
            normalize_root("127.0.0.1:34250").as_deref(),
            Some("http://127.0.0.1:34250")
        );
        assert_eq!(
            normalize_root("http://127.0.0.1:34250/v1/messages/").as_deref(),
            Some("http://127.0.0.1:34250")
        );
        assert_eq!(
            normalize_root("https://example.test:3425/v1/chat/completions").as_deref(),
            Some("https://example.test:3425")
        );
        let mut p = parse_probe(
            "GB\t1\nGM\t1\t1\nPX\t0\tx\nPV\t  chat http://127.0.0.1:34250/v1\nAD\t0\tnone\t-\t0\n",
        );
        classify_provider(&mut p, 34250);
        assert_eq!(p.provider, ProviderCheck::Points);
        let mut old =
            parse_probe("PX\t0\tx\nPV\t  chat http://192.0.2.5:3425/v1\nAD\t0\tnone\t-\t0\n");
        classify_provider(&mut old, 34250);
        assert_eq!(
            old.provider,
            ProviderCheck::Mismatch("http://192.0.2.5:3425".into())
        );
    }

    #[test]
    fn parses_gateway_key_table_with_spaces_in_names() {
        let text = "ID  NAME  STATE  GATEWAY KEY  LIMIT  MODELS  ACCOUNTS  ACCESS\nabc123  My Laptop  enabled  sk-…abcd  none  all  all  full\nxyz  old  disabled  sk-…9999  none  all  all  full\n";
        let keys = parse_gateway_keys(text);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].id, "abc123");
        assert_eq!(keys[0].name, "My Laptop");
        assert_eq!(keys[0].masked, "sk-…abcd");
        assert_eq!(keys[1].state, "disabled");
    }

    fn fake_magpie_program(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let prog = dir.join("fake-magpie");
        std::fs::write(&prog, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        prog
    }

    #[test]
    fn local_gateway_key_list_and_add_use_cli_only() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agent-local-keys-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("args.log");
        let prog = fake_magpie_program(
            &dir,
            &format!(
                r#"printf '%s\n' "$*" >> {log}
case "$1 $2" in
  "gateway-key list")
    printf 'ID  NAME  STATE  GATEWAY KEY  LIMIT  MODELS  ACCOUNTS  ACCESS\n'
    printf 'k1  laptop  enabled  sk-…abcd  none  all  all  full\n'
    printf 'k2  old  disabled  sk-…9999  none  all  all  read-only\n' ;;
  "gateway-key add")
    case "$3" in
      fresh-name) echo "sk-new-secret-value" ;;
      multi) printf 'line1\nline2\n' ;;
      *) echo "name is taken" >&2; exit 1 ;;
    esac ;;
  "gateway-key remove")
    case "$3" in
      k1) echo "removed k1" ;;
      *) echo "key not found" >&2; exit 1 ;;
    esac ;;
  *) exit 2 ;;
esac"#,
                log = log.display()
            ),
        );
        let keys = list_local_gateway_keys(prog.to_str().unwrap(), Duration::from_secs(5)).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].name, "laptop");
        assert_eq!(keys[1].access, "read-only");
        let secret = local_key_secret(
            prog.to_str().unwrap(),
            "add",
            "fresh-name",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(secret, "sk-new-secret-value");
        let dup = local_key_secret(
            prog.to_str().unwrap(),
            "add",
            "taken",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(dup.contains("name is taken"), "{dup}");
        let multi = local_key_secret(
            prog.to_str().unwrap(),
            "add",
            "multi",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(multi.contains("single secret line"), "{multi}");
        remove_local_gateway_key(prog.to_str().unwrap(), "k1", Duration::from_secs(5)).unwrap();
        let missing =
            remove_local_gateway_key(prog.to_str().unwrap(), "missing", Duration::from_secs(5))
                .unwrap_err();
        assert!(missing.contains("key not found"), "{missing}");
        let bad =
            remove_local_gateway_key(prog.to_str().unwrap(), "--help", Duration::from_secs(5))
                .unwrap_err();
        assert!(bad.contains("invalid local gateway key id"), "{bad}");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(calls.contains("gateway-key list"), "{calls}");
        assert!(calls.contains("gateway-key remove k1"), "{calls}");
        assert!(
            !calls.contains("gateway-key remove --help"),
            "invalid ids must not reach the CLI: {calls}"
        );
        assert!(calls.contains("gateway-key add fresh-name"), "{calls}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_port_for_probe_requires_ok_reach_and_env_port() {
        use crate::proxy::{Listener, Reach, RemoteProbe};
        let ok = RemoteProbe {
            ssh_error: None,
            env_present: true,
            env_port: Some(7897),
            listeners: vec![Listener {
                port: 7897,
                addr: "127.0.0.1".into(),
            }],
            reach: Reach::Ok {
                code: 204,
                latency_ms: 12,
            },
        };
        assert_eq!(proxy_port_for_probe(Some(&ok)), Some(7897));
        let mut failed = ok.clone();
        failed.reach = Reach::Failed("http 502".into());
        assert_eq!(proxy_port_for_probe(Some(&failed)), None);
        let mut timeout = ok.clone();
        timeout.reach = Reach::Timeout;
        assert_eq!(proxy_port_for_probe(Some(&timeout)), None);
        let mut err = ok.clone();
        err.ssh_error = Some("closed".into());
        assert_eq!(proxy_port_for_probe(Some(&err)), None);
        let mut no_env = ok.clone();
        no_env.env_port = None;
        assert_eq!(proxy_port_for_probe(Some(&no_env)), None);
        assert_eq!(proxy_port_for_probe(None), None);
    }

    #[test]
    fn probe_extra_is_valid_posix_shell() {
        let combined = format!("{}\n{}\n", magpie::MAGPIE_PROBE, AGENT_PROBE_EXTRA);
        let out = Command::new("sh")
            .arg("-n")
            .arg("-c")
            .arg(&combined)
            .output()
            .expect("run sh -n");
        assert!(
            out.status.success(),
            "agent probe syntax: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

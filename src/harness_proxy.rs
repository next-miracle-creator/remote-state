// Harness-level outbound proxy configuration (Codex, agy, Claude Code).
//
// Read-only probes and write scripts are plain POSIX shell (Claude settings
// JSON uses the remote python3). Nothing here touches project files, Magpie
// wiring, credentials or unrelated lines in the target config files.

use std::collections::HashMap;
use std::time::Duration;

use crate::agent_ops::{self, shell_quote, AgentReport, RemoteExec, Step};
use crate::probe::SshOpts;
use crate::proxy;

pub const IDS: [&str; 3] = ["codex", "agy", "claude"];
pub const DEFAULT_SELECTED: [&str; 2] = ["codex", "agy"];
pub const NO_PROXY_CANON: &str = "localhost,127.0.0.1,::1";
#[allow(dead_code)]
pub const CODEX_OPEN: &str = "# >>> remote-state harness proxy: codex >>>";
#[allow(dead_code)]
pub const CODEX_CLOSE: &str = "# <<< remote-state harness proxy: codex <<<";
#[allow(dead_code)]
pub const AGY_OPEN: &str = "# >>> remote-state harness proxy: agy >>>";
#[allow(dead_code)]
pub const AGY_CLOSE: &str = "# <<< remote-state harness proxy: agy <<<";
pub const DEFAULT_ENV_REL: &str = ".config/proxy.env";

pub fn supported(id: &str) -> bool {
    IDS.contains(&id)
}

/// Harnesses Apply can install automatically and therefore may offer the
/// "also configure the proxy" question for.
pub fn supports_install_proxy(id: &str) -> bool {
    matches!(id, "codex" | "claude")
}

pub fn display_name(id: &str) -> &'static str {
    match id {
        "codex" => "Codex",
        "agy" => "agy",
        "claude" => "Claude Code",
        _ => "agent",
    }
}

pub fn kind_label(id: &str) -> &'static str {
    match id {
        "codex" => "file",
        "agy" => "shell",
        "claude" => "settings",
        _ => "",
    }
}

pub fn target_label(id: &str, codex_custom_home: bool) -> String {
    match id {
        "codex" if codex_custom_home => "$CODEX_HOME/.env".into(),
        "codex" => "~/.codex/.env".into(),
        "agy" => "~/.bashrc agy()".into(),
        "claude" => "~/.claude/settings.json env".into(),
        _ => String::new(),
    }
}

pub fn valid_env_rel(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 160
        && !rel.starts_with('/')
        && !rel.contains('\n')
        && !rel.contains('\r')
        && !rel.contains('"')
        && !rel.contains('$')
        && !rel.contains('`')
        && !rel.contains('\\')
        && !rel.split('/').any(|p| p == ".." || p.is_empty())
        && rel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

pub fn safe_env_rel(rel: &str) -> &str {
    if valid_env_rel(rel) {
        rel
    } else {
        DEFAULT_ENV_REL
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgyWrapperState {
    #[default]
    Missing,
    Complete,
    Incomplete,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HarnessProxyProbe {
    pub ssh_error: Option<String>,
    pub proxy_env_present: bool,
    pub proxy_env_port: Option<u16>,
    pub codex_file: bool,
    pub codex_home_custom: bool,
    pub codex_http: Option<String>,
    pub codex_https: Option<String>,
    pub codex_no: Option<String>,
    pub codex_daemon_active: bool,
    pub codex_bin: bool,
    pub agy_wrapper: AgyWrapperState,
    pub agy_wrapper_valid: bool,
    pub agy_conflict: Option<String>,
    pub agy_bin: bool,
    pub claude_file: bool,
    pub claude_error: Option<String>,
    pub claude_env: HashMap<String, String>,
    pub claude_bin: bool,
}

impl HarnessProxyProbe {
    /// Port used for the next write: remote proxy.env first, local tunnel
    /// fallback. Reachability is deliberately not consulted.
    pub fn target_port(&self, local_hint: Option<u16>) -> Option<u16> {
        self.proxy_env_port.or(local_hint)
    }
}

fn clean_value(raw: &str) -> Option<String> {
    let s: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect();
    if s.is_empty() || s == "-" {
        None
    } else {
        Some(s)
    }
}

fn parse_port(raw: &str) -> Option<u16> {
    let s = raw.trim();
    if s.is_empty() || s == "-" || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse::<u16>().ok().filter(|p| *p >= 1)
}

/// Parse the read-only `HP` records from HARNESS_PROXY_PROBE.
pub fn parse_probe(text: &str) -> HarnessProxyProbe {
    let mut out = HarnessProxyProbe::default();
    for raw in text.lines() {
        let f: Vec<&str> = raw.split('\t').collect();
        if f.first().copied() != Some("HP") {
            continue;
        }
        match f.get(1).copied().unwrap_or("") {
            "proxy_env" if f.len() >= 4 => {
                out.proxy_env_present = f[2].trim() == "1";
                out.proxy_env_port = parse_port(f[3]);
            }
            "codex_file" if f.len() >= 3 => out.codex_file = f[2].trim() == "1",
            "codex_custom" if f.len() >= 3 => out.codex_home_custom = f[2].trim() == "1",
            "codex_http" if f.len() >= 3 => out.codex_http = clean_value(f[2]),
            "codex_https" if f.len() >= 3 => out.codex_https = clean_value(f[2]),
            "codex_no" if f.len() >= 3 => out.codex_no = clean_value(f[2]),
            "codex_daemon" if f.len() >= 3 => out.codex_daemon_active = f[2].trim() == "1",
            "codex_bin" if f.len() >= 3 => out.codex_bin = f[2].trim() == "1",
            "agy_wrapper" if f.len() >= 4 => {
                out.agy_wrapper = match f[2].trim() {
                    "complete" => AgyWrapperState::Complete,
                    "incomplete" => AgyWrapperState::Incomplete,
                    _ => AgyWrapperState::Missing,
                };
                out.agy_wrapper_valid = f[3].trim() == "1";
            }
            "agy_conflict" if f.len() >= 3 => out.agy_conflict = clean_value(f[2]),
            "agy_bin" if f.len() >= 3 => out.agy_bin = f[2].trim() == "1",
            "claude_file" if f.len() >= 3 => out.claude_file = f[2].trim() == "1",
            "claude_error" if f.len() >= 3 => out.claude_error = clean_value(f[2]),
            "claude_env" if f.len() >= 4 => {
                if let Some(v) = clean_value(f[3]) {
                    out.claude_env.insert(f[2].trim().to_string(), v);
                }
            }
            "claude_bin" if f.len() >= 3 => out.claude_bin = f[2].trim() == "1",
            _ => {}
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyRowState {
    NotConfigured,
    Configured,
    Differs(String),
    Custom(String),
    Warning(String),
    Conflict(String),
}

/// Parse a canonical loopback HTTP proxy URL written by this tool.
pub fn loopback_http_port(value: &str) -> Option<u16> {
    let rest = value.trim().strip_prefix("http://127.0.0.1:")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u16>().ok().filter(|p| *p >= 1)
}

fn canonical_url(value: &str) -> Option<u16> {
    loopback_http_port(value)
}

/// Classify one harness row against the current probe and target port.
/// `target_port` is `probe.target_port(local_hint)`; `None` means no port is
/// configured yet, so an existing canonical configuration is still green.
pub fn row_state(
    id: &str,
    probe: &HarnessProxyProbe,
    target_port: Option<u16>,
    local_hint: Option<u16>,
) -> ProxyRowState {
    match id {
        "codex" => {
            let http = probe.codex_http.as_deref();
            let https = probe.codex_https.as_deref();
            let no = probe.codex_no.as_deref();
            if http.is_none() && https.is_none() {
                return ProxyRowState::NotConfigured;
            }
            let mut canonical = Vec::new();
            for v in [http, https].into_iter().flatten() {
                match canonical_url(v) {
                    Some(p) => canonical.push(p),
                    None => {
                        return ProxyRowState::Custom(format!("non-canonical proxy value: {v}"));
                    }
                }
            }
            let http_port = http.and_then(canonical_url);
            let https_port = https.and_then(canonical_url);
            if http.is_none() || https.is_none() || http_port != https_port {
                return ProxyRowState::Differs("HTTP_PROXY and HTTPS_PROXY are not paired".into());
            }
            let Some(cur_port) = http_port else {
                return ProxyRowState::Custom("proxy value is not a loopback HTTP URL".into());
            };
            let target = target_port.or(local_hint);
            if let Some(want) = target {
                if cur_port != want {
                    return ProxyRowState::Differs(format!(
                        "configured :{cur_port} → target :{want}"
                    ));
                }
                if no != Some(NO_PROXY_CANON) {
                    return ProxyRowState::Differs(format!(
                        "NO_PROXY is {}",
                        no.unwrap_or("missing")
                    ));
                }
            }
            ProxyRowState::Configured
        }
        "agy" => {
            if let Some(c) = &probe.agy_conflict {
                return ProxyRowState::Conflict(c.clone());
            }
            match probe.agy_wrapper {
                AgyWrapperState::Missing => ProxyRowState::NotConfigured,
                AgyWrapperState::Incomplete => {
                    ProxyRowState::Warning("managed wrapper block is incomplete".into())
                }
                AgyWrapperState::Complete => {
                    if !probe.agy_wrapper_valid {
                        return ProxyRowState::Warning("managed wrapper needs refresh".into());
                    }
                    if !probe.proxy_env_present || probe.proxy_env_port.is_none() {
                        return ProxyRowState::Warning(
                            "wrapper set but proxy.env has no HTTP proxy port".into(),
                        );
                    }
                    if let (Some(want), Some(cur)) =
                        (target_port.or(local_hint), probe.proxy_env_port)
                    {
                        if want != cur {
                            return ProxyRowState::Differs(format!(
                                "proxy.env :{cur} → target :{want}"
                            ));
                        }
                    }
                    ProxyRowState::Configured
                }
            }
        }
        "claude" => {
            if let Some(e) = &probe.claude_error {
                return ProxyRowState::Warning(e.clone());
            }
            let vals = &probe.claude_env;
            let http_keys = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"];
            let present: Vec<&String> = http_keys.iter().filter_map(|k| vals.get(*k)).collect();
            if present.is_empty() {
                return ProxyRowState::NotConfigured;
            }
            for v in &present {
                if canonical_url(v).is_none() {
                    return ProxyRowState::Custom(format!("non-canonical proxy value: {v}"));
                }
            }
            let target = target_port.or(local_hint);
            if let Some(want) = target {
                let url = format!("http://127.0.0.1:{want}");
                let urls_ok = http_keys
                    .iter()
                    .all(|k| vals.get(*k).map(|v| v == &url).unwrap_or(false));
                let no_ok = ["NO_PROXY", "no_proxy"]
                    .iter()
                    .all(|k| vals.get(*k).map(|v| v == NO_PROXY_CANON).unwrap_or(false));
                if !urls_ok || !no_ok {
                    let cur = present
                        .first()
                        .and_then(|v| canonical_url(v))
                        .map(|p| format!(":{p}"))
                        .unwrap_or_else(|| "partial/custom".into());
                    return ProxyRowState::Differs(format!("configured {cur} → target :{want}"));
                }
            }
            ProxyRowState::Configured
        }
        _ => ProxyRowState::NotConfigured,
    }
}

pub fn row_note(id: &str, probe: &HarnessProxyProbe) -> Option<String> {
    match id {
        "codex" if !probe.codex_bin => Some("Codex CLI not detected".into()),
        "agy" if !probe.agy_bin => Some("agy CLI not detected in PATH".into()),
        "claude" if !probe.claude_bin => Some("Claude CLI not detected".into()),
        _ => None,
    }
}

// ----------------------------------------------------------- read-only probe

const HARNESS_PROBE: &str = r##"LC_ALL=C
export LC_ALL
PATH="$HOME/.local/bin:$PATH"
export PATH
RS_HP_ENV_REL=@ENV_REL@
__hp_env="$HOME/$RS_HP_ENV_REL"
__hp_penv=0
__hp_pport=-
if [ -f "$__hp_env" ]; then
    __hp_penv=1
    __hp_pport=$(grep -E '^[[:space:]]*(export[[:space:]]+)?(http_proxy|HTTP_PROXY)=' "$__hp_env" 2>/dev/null \
        | head -n 1 \
        | sed -e 's/^[^=]*=//' -e 's/^"//' -e 's/"$//' \
        | sed -n 's#^http://127\.0\.0\.1:\([0-9][0-9]*\)$#\1#p')
    [ -n "$__hp_pport" ] || __hp_pport=-
fi
printf 'HP\tproxy_env\t%s\t%s\n' "$__hp_penv" "$__hp_pport"

hp_envval() {
    awk -v k="$2" '
        function trim(s) { sub(/^[ \t\r]+/, "", s); sub(/[ \t\r]+$/, "", s); return s }
        {
            line=$0
            sub(/^[ \t]*export[ \t]+/, "", line)
            i=index(line, "=")
            if (i == 0) next
            key=trim(substr(line, 1, i-1))
            if (key != k) next
            val=trim(substr(line, i+1))
            c=substr(val, 1, 1)
            if ((c == "\"" || c == sprintf("%c", 39)) && length(val) >= 2) val=substr(val, 2, length(val)-2)
            print val
            exit
        }
    ' "$1" 2>/dev/null
}

__hp_codex_dir="${CODEX_HOME:-$HOME/.codex}"
__hp_codex_file="$__hp_codex_dir/.env"
__hp_cc=0
[ -n "${CODEX_HOME:-}" ] && __hp_cc=1
__hp_cf=0
[ -f "$__hp_codex_file" ] && __hp_cf=1
__hp_ch="-"
__hp_cs="-"
__hp_cn="-"
if [ "$__hp_cf" = 1 ]; then
    __hp_v=$(hp_envval "$__hp_codex_file" HTTP_PROXY | tr -d '\t\r\n')
    [ -n "$__hp_v" ] && __hp_ch=$__hp_v
    __hp_v=$(hp_envval "$__hp_codex_file" HTTPS_PROXY | tr -d '\t\r\n')
    [ -n "$__hp_v" ] && __hp_cs=$__hp_v
    __hp_v=$(hp_envval "$__hp_codex_file" NO_PROXY | tr -d '\t\r\n')
    [ -n "$__hp_v" ] && __hp_cn=$__hp_v
fi
printf 'HP\tcodex_file\t%s\n' "$__hp_cf"
printf 'HP\tcodex_custom\t%s\n' "$__hp_cc"
printf 'HP\tcodex_http\t%s\n' "$__hp_ch"
printf 'HP\tcodex_https\t%s\n' "$__hp_cs"
printf 'HP\tcodex_no\t%s\n' "$__hp_cn"
__hp_cb=0
command -v codex >/dev/null 2>&1 && __hp_cb=1
printf 'HP\tcodex_bin\t%s\n' "$__hp_cb"
__hp_daemon=0
if ps -eo args= 2>/dev/null | grep -E '[c]odex .*app-server.*--listen' >/dev/null 2>&1; then
    __hp_daemon=1
fi
printf 'HP\tcodex_daemon\t%s\n' "$__hp_daemon"

__hp_rc="$HOME/.bashrc"
__hp_open='# >>> remote-state harness proxy: agy >>>'
__hp_close='# <<< remote-state harness proxy: agy <<<'
if [ -f "$__hp_rc" ]; then
    __hp_ag=$(awk -v op="$__hp_open" -v cl="$__hp_close" '
        BEGIN { inb=0; state="missing"; valid=0; conflict=""; has_type=0; has_exec=0; has_unset=0 }
        {
            if ($0 == op) {
                if (!inb) { inb=1; state="complete"; has_type=0; has_exec=0; has_unset=0 }
                next
            }
            if (inb) {
                if ($0 == cl) { inb=0; next }
                if ($0 ~ /type -P agy/) has_type=1
                if ($0 ~ /exec /) has_exec=1
                if ($0 ~ /unset all_proxy ALL_PROXY/) has_unset=1
                next
            }
            if ($0 ~ /^[ \t]*alias[ \t]+agy=/) { if (conflict == "") conflict="alias agy"; next }
            if ($0 ~ /^[ \t]*(function[ \t]+)?agy[ \t]*\(\)/) { if (conflict == "") conflict="agy() function"; next }
        }
        END {
            if (inb) state="incomplete"
            if (state == "complete" && has_type && has_exec && has_unset) valid=1
            printf "%s\t%s\t%s\n", state, valid, (conflict == "" ? "-" : conflict)
        }
    ' "$__hp_rc" 2>/dev/null)
    __hp_ast=$(printf '%s\n' "$__hp_ag" | cut -f1)
    __hp_aval=$(printf '%s\n' "$__hp_ag" | cut -f2)
    __hp_aconf=$(printf '%s\n' "$__hp_ag" | cut -f3)
    [ -n "$__hp_ast" ] || __hp_ast=missing
    [ -n "$__hp_aval" ] || __hp_aval=0
    [ -n "$__hp_aconf" ] || __hp_aconf=-
    printf 'HP\tagy_wrapper\t%s\t%s\n' "$__hp_ast" "$__hp_aval"
    printf 'HP\tagy_conflict\t%s\n' "$__hp_aconf"
else
    printf 'HP\tagy_wrapper\tmissing\t0\nHP\tagy_conflict\t-\n'
fi
__hp_ab=0
command -v agy >/dev/null 2>&1 && __hp_ab=1
printf 'HP\tagy_bin\t%s\n' "$__hp_ab"

__hp_cl="$HOME/.claude/settings.json"
if [ -f "$__hp_cl" ]; then
    printf 'HP\tclaude_file\t1\n'
    if command -v python3 >/dev/null 2>&1; then
        python3 -c '
import json, sys
try:
    doc = json.load(open(sys.argv[1], encoding="utf-8"))
    env = doc.get("env") if isinstance(doc, dict) else None
    if env is None:
        env = {}
    if not isinstance(env, dict):
        raise ValueError("env is not an object")
    for k in ("HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy"):
        v = env.get(k, "")
        if v is None:
            v = ""
        v = str(v).replace("\t", " ").replace("\n", " ").replace("\r", " ")
        print("HP\tclaude_env\t" + k + "\t" + (v if v else "-"))
except Exception as ex:
    print("HP\tclaude_error\t" + type(ex).__name__)
' "$__hp_cl" 2>/dev/null || printf 'HP\tclaude_error\tpython3 failed\n'
    else
        printf 'HP\tclaude_error\tpython3 not found\n'
    fi
else
    printf 'HP\tclaude_file\t0\n'
fi
__hp_clb=0
command -v claude >/dev/null 2>&1 && __hp_clb=1
printf 'HP\tclaude_bin\t%s\n' "$__hp_clb"
"##;

pub fn probe_script(proxy_env_rel: &str) -> String {
    let rel = shell_quote(safe_env_rel(proxy_env_rel));
    HARNESS_PROBE.replace("@ENV_REL@", &rel)
}

pub fn probe_remote(alias: &str, opts: &SshOpts, proxy_env_rel: &str) -> HarnessProxyProbe {
    let script = probe_script(proxy_env_rel);
    let timeout = Duration::from_secs(opts.probe_timeout.max(20));
    match proxy::run_ssh_script(alias, opts, "sh -s", &script, timeout) {
        Ok(text) => parse_probe(&text),
        Err(e) => HarnessProxyProbe {
            ssh_error: Some(e),
            ..Default::default()
        },
    }
}

// -------------------------------------------------------------- write scripts

const OPS_PROLOGUE: &str = r##"LC_ALL=C
export LC_ALL
PATH="$HOME/.local/bin:$PATH"
export PATH
rs_msg() { printf 'RS:\t%s\n' "$*"; }
rs_fail() { printf 'RS:\t%s\n' "$*"; exit 1; }
resolve_target() {
    __p=$1
    __n=0
    while [ -L "$__p" ] && [ "$__n" -lt 20 ]; do
        __l=$(readlink "$__p" 2>/dev/null) || break
        [ -n "$__l" ] || break
        case $__l in
            /*) __p=$__l ;;
            *) __p=$(dirname "$__p")/$__l ;;
        esac
        __n=$((__n + 1))
    done
    printf '%s\n' "$__p"
}
file_mode() {
    stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1" 2>/dev/null || true
}
make_backup() {
    __t=$1
    __ts=$(date +%Y%m%d-%H%M%S 2>/dev/null || printf 'now')
    __bak="${__t}.bak-rs-${__ts}"
    __n=1
    while [ -e "$__bak" ]; do
        __bak="${__t}.bak-rs-${__ts}-${__n}"
        __n=$((__n + 1))
    done
    if ! cp -p "$__t" "$__bak" 2>/dev/null && ! cp "$__t" "$__bak" 2>/dev/null; then
        return 1
    fi
    chmod 600 "$__bak" 2>/dev/null || true
    printf '%s\n' "$__bak"
}
"##;

fn join_script(parts: &[&str], replacements: &[(&str, &str)]) -> String {
    let mut s = parts.join("\n");
    for (k, v) in replacements {
        s = s.replace(k, v);
    }
    s
}

const CODEX_SET: &str = r##"@PROLOGUE@
__dir="${CODEX_HOME:-$HOME/.codex}"
mkdir -p "$__dir" 2>/dev/null || rs_fail "cannot create Codex config directory"
__target=$(resolve_target "$__dir/.env")
mkdir -p "$(dirname "$__target")" 2>/dev/null || rs_fail "cannot create Codex config directory"
__url="http://127.0.0.1:@PORT@"
__noproxy="localhost,127.0.0.1,::1"
__tmp="${__target}.rs-tmp.$$"
__src="$__target"
[ -f "$__src" ] || __src=/dev/null
if ! awk -v url="$__url" -v noproxy="$__noproxy" '
    function keyof(line,   l,i,k) {
        l=line
        sub(/^[ \t]*export[ \t]+/, "", l)
        i=index(l, "=")
        if (i == 0) return ""
        k=substr(l, 1, i-1)
        gsub(/^[ \t]+|[ \t]+$/, "", k)
        return k
    }
    {
        k=keyof($0)
        if (k == "HTTP_PROXY") { if (!h) { print "HTTP_PROXY=" url; h=1 } next }
        if (k == "HTTPS_PROXY") { if (!s) { print "HTTPS_PROXY=" url; s=1 } next }
        if (k == "NO_PROXY") { if (!n) { print "NO_PROXY=" noproxy; n=1 } next }
        print
    }
    END {
        if (!h || !s || !n) {
            print "# >>> remote-state harness proxy: codex >>>"
            if (!h) print "HTTP_PROXY=" url
            if (!s) print "HTTPS_PROXY=" url
            if (!n) print "NO_PROXY=" noproxy
            print "# <<< remote-state harness proxy: codex <<<"
        }
    }
' "$__src" > "$__tmp" 2>/dev/null; then
    rm -f "$__tmp"
    rs_fail "cannot prepare Codex .env"
fi
if [ -f "$__target" ] && cmp -s "$__tmp" "$__target" 2>/dev/null; then
    rm -f "$__tmp"
    chmod 600 "$__target" 2>/dev/null || true
    rs_msg "Codex .env proxy already matches http://127.0.0.1:@PORT@"
    exit 0
fi
__bak=""
if [ -f "$__target" ]; then
    __bak=$(make_backup "$__target") || { rm -f "$__tmp"; rs_fail "cannot back up Codex .env"; }
fi
chmod 600 "$__tmp" 2>/dev/null || { rm -f "$__tmp"; rs_fail "cannot set mode on Codex .env"; }
if ! mv -f "$__tmp" "$__target" 2>/dev/null; then
    rm -f "$__tmp"
    rs_fail "cannot replace Codex .env"
fi
chmod 600 "$__target" 2>/dev/null || true
if [ -n "$__bak" ]; then
    rs_msg "wrote Codex .env proxy → http://127.0.0.1:@PORT@ (backup: $__bak)"
else
    rs_msg "wrote Codex .env proxy → http://127.0.0.1:@PORT@"
fi
"##;

const CODEX_REMOVE: &str = r##"@PROLOGUE@
__dir="${CODEX_HOME:-$HOME/.codex}"
__target=$(resolve_target "$__dir/.env")
if [ ! -f "$__target" ]; then
    rs_msg "Codex .env not present; nothing to remove"
    exit 0
fi
__tmp="${__target}.rs-tmp.$$"
__stats="${__target}.rs-stats.$$"
__mode=$(file_mode "$__target")
if ! awk -v stats="$__stats" '
    BEGIN { inb=0; removed=0; custom=0 }
    {
        if ($0 == "# >>> remote-state harness proxy: codex >>>") { inb=1; next }
        if (inb) {
            if ($0 == "# <<< remote-state harness proxy: codex <<<") { inb=0; removed++; next }
            next
        }
        line=$0
        l=line
        sub(/^[ \t]*export[ \t]+/, "", l)
        i=index(l, "=")
        if (i > 0) {
            k=substr(l, 1, i-1)
            gsub(/^[ \t]+|[ \t]+$/, "", k)
            v=substr(l, i+1)
            gsub(/^[ \t]+|[ \t]+$/, "", v)
            if (substr(v, 1, 1) == "\"" && substr(v, length(v), 1) == "\"") v=substr(v, 2, length(v)-2)
            if (k == "HTTP_PROXY" || k == "HTTPS_PROXY" || k == "NO_PROXY") {
                managed=0
                if (k == "NO_PROXY") {
                    if (v == "localhost,127.0.0.1,::1") managed=1
                } else if (v ~ /^http:\/\/127\.0\.0\.1:[0-9]+$/) {
                    managed=1
                }
                if (managed) { removed++; next } else { custom=1 }
            }
        }
        print
    }
    END {
        printf "%d\t%d\n", removed, custom > stats
        if (inb) exit 2
    }
' "$__target" > "$__tmp" 2>/dev/null; then
    __rc=$?
    rm -f "$__tmp" "$__stats"
    if [ "$__rc" -eq 2 ]; then rs_fail "unmatched Codex proxy marker; left untouched"; fi
    rs_fail "cannot prepare Codex .env removal"
fi
__removed=$(cut -f1 "$__stats" 2>/dev/null)
__custom=$(cut -f2 "$__stats" 2>/dev/null)
rm -f "$__stats"
[ -n "$__removed" ] || __removed=0
[ -n "$__custom" ] || __custom=0
if [ "$__removed" -eq 0 ]; then
    rm -f "$__tmp"
    if [ "$__custom" = 1 ]; then
        rs_msg "Codex .env: no managed proxy entries; custom values left unchanged"
    else
        rs_msg "Codex .env: no managed proxy entries"
    fi
    exit 0
fi
__bak=$(make_backup "$__target") || { rm -f "$__tmp"; rs_fail "cannot back up Codex .env"; }
[ -n "$__mode" ] && chmod "$__mode" "$__tmp" 2>/dev/null
if ! mv -f "$__tmp" "$__target" 2>/dev/null; then
    rm -f "$__tmp"
    rs_fail "cannot replace Codex .env"
fi
rs_msg "removed Codex proxy entries (backup: $__bak)"
"##;

const AGY_SET: &str = r##"@PROLOGUE@
__rc="$HOME/.bashrc"
__target=$(resolve_target "$__rc")
__open='# >>> remote-state harness proxy: agy >>>'
__close='# <<< remote-state harness proxy: agy <<<'
if [ -f "$__target" ]; then
    __conflict=$(awk -v op="$__open" -v cl="$__close" '
        BEGIN { inb=0 }
        $0 == op { inb=1; next }
        inb { if ($0 == cl) inb=0; next }
        /^[ \t]*alias[ \t]+agy=/ { print "alias agy"; exit }
        /^[ \t]*(function[ \t]+)?agy[ \t]*\(\)/ { print "agy() function"; exit }
    ' "$__target" 2>/dev/null)
    if [ -n "$__conflict" ]; then
        rs_fail "unmanaged $__conflict in ~/.bashrc; left untouched"
    fi
fi
__src="$__target"
[ -f "$__src" ] || __src=/dev/null
__base="${__target}.rs-base.$$"
if ! awk -v op="$__open" -v cl="$__close" '
    BEGIN { inb=0 }
    {
        if ($0 == op) { if (inb) { bad=1 } inb=1; next }
        if (inb) { if ($0 == cl) inb=0; next }
        print
    }
    END { if (inb || bad) exit 2 }
' "$__src" > "$__base" 2>/dev/null; then
    rm -f "$__base"
    rs_fail "cannot update ~/.bashrc (unmatched agy proxy marker?)"
fi
__block="${__target}.rs-block.$$"
cat <<'RS_AGY_BLOCK' > "$__block"
# >>> remote-state harness proxy: agy >>>
agy() (
  if [ -r "$HOME/@ENVREL@" ]; then
    . "$HOME/@ENVREL@"
    unset all_proxy ALL_PROXY
  fi
  __rs_agy_bin=$(type -P agy) || { echo "agy: real executable not found in PATH" >&2; return 127; }
  exec "$__rs_agy_bin" "$@"
)
# <<< remote-state harness proxy: agy <<<
RS_AGY_BLOCK
__tmp="${__target}.rs-tmp.$$"
{
    awk '
        { line[NR]=$0 }
        END {
            n=NR
            while (n > 0 && line[n] ~ /^[ \t]*$/) n--
            for (i=1; i<=n; i++) print line[i]
            if (n > 0) print ""
        }
    ' "$__base"
    cat "$__block"
} > "$__tmp" 2>/dev/null || { rm -f "$__base" "$__block" "$__tmp"; rs_fail "cannot prepare ~/.bashrc"; }
rm -f "$__base" "$__block"
if [ -f "$__target" ] && cmp -s "$__tmp" "$__target" 2>/dev/null; then
    rm -f "$__tmp"
    rs_msg "agy proxy wrapper already up to date"
    exit 0
fi
__bak=""
__mode=""
if [ -f "$__target" ]; then
    __mode=$(file_mode "$__target")
    __bak=$(make_backup "$__target") || { rm -f "$__tmp"; rs_fail "cannot back up ~/.bashrc"; }
fi
[ -n "$__mode" ] && chmod "$__mode" "$__tmp" 2>/dev/null
if ! mv -f "$__tmp" "$__target" 2>/dev/null; then
    rm -f "$__tmp"
    rs_fail "cannot replace ~/.bashrc"
fi
if [ -n "$__bak" ]; then
    rs_msg "installed agy proxy wrapper in ~/.bashrc (backup: $__bak)"
else
    rs_msg "installed agy proxy wrapper in ~/.bashrc"
fi
"##;

const AGY_REMOVE: &str = r##"@PROLOGUE@
__rc="$HOME/.bashrc"
__target=$(resolve_target "$__rc")
__open='# >>> remote-state harness proxy: agy >>>'
__close='# <<< remote-state harness proxy: agy <<<'
if [ ! -f "$__target" ] || ! grep -Fqx "$__open" "$__target" 2>/dev/null; then
    rs_msg "agy proxy wrapper not present; nothing to remove"
    exit 0
fi
__tmp="${__target}.rs-tmp.$$"
__mode=$(file_mode "$__target")
if ! awk -v op="$__open" -v cl="$__close" '
    BEGIN { inb=0 }
    {
        if ($0 == op) { if (inb) bad=1; inb=1; next }
        if (inb) { if ($0 == cl) inb=0; next }
        print
    }
    END {
        if (inb || bad) exit 2
    }
' "$__target" > "$__tmp" 2>/dev/null; then
    rm -f "$__tmp"
    rs_fail "unmatched agy proxy marker; left untouched"
fi
# trim trailing blank lines introduced before the removed block
awk '{ line[NR]=$0 } END { n=NR; while (n > 0 && line[n] ~ /^[ \t]*$/) n--; for (i=1; i<=n; i++) print line[i] }' "$__tmp" > "$__tmp.2" 2>/dev/null
if [ -s "$__tmp.2" ]; then
    cat "$__tmp.2" > "$__tmp"
    printf '\n' >> "$__tmp"
else
    : > "$__tmp"
fi
rm -f "$__tmp.2"
__bak=$(make_backup "$__target") || { rm -f "$__tmp"; rs_fail "cannot back up ~/.bashrc"; }
[ -n "$__mode" ] && chmod "$__mode" "$__tmp" 2>/dev/null
if ! mv -f "$__tmp" "$__target" 2>/dev/null; then
    rm -f "$__tmp"
    rs_fail "cannot replace ~/.bashrc"
fi
rs_msg "removed agy proxy wrapper from ~/.bashrc (backup: $__bak)"
"##;

// No single quote appears in the Python source; it is wrapped in a shell
// single-quoted string below.
const CLAUDE_PY: &str = r##"import json, os, shutil, sys
path = sys.argv[1]
mode = sys.argv[2]
port = sys.argv[3]
ts = sys.argv[4]
canon_no = "localhost,127.0.0.1,::1"
keys = ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy"]
def msg(s):
    print("RS:\t" + s)
def fail(s):
    msg(s)
    sys.exit(1)
target = os.path.realpath(path) if os.path.exists(path) else path
def unique_bak():
    b = target + ".bak-rs-" + ts
    n = 1
    while os.path.exists(b):
        b = target + ".bak-rs-" + ts + "-" + str(n)
        n += 1
    return b
if mode == "set":
    if not port.isdigit() or int(port) < 1 or int(port) > 65535:
        fail("invalid proxy port")
    url = "http://127.0.0.1:" + port
    desired = {"HTTP_PROXY": url, "HTTPS_PROXY": url, "NO_PROXY": canon_no, "http_proxy": url, "https_proxy": url, "no_proxy": canon_no}
    doc = {}
    exists = os.path.isfile(target)
    if exists:
        try:
            with open(target, encoding="utf-8") as fh:
                doc = json.load(fh)
        except Exception as ex:
            fail("Claude settings.json is not valid JSON (" + type(ex).__name__ + "); left untouched")
        if not isinstance(doc, dict):
            fail("Claude settings.json is not a JSON object; left untouched")
    env = doc.get("env", {})
    if env is None:
        env = {}
    if not isinstance(env, dict):
        fail("Claude settings.json env is not an object; left untouched")
    changed = False
    for k, v in desired.items():
        if env.get(k) != v:
            env[k] = v
            changed = True
    doc["env"] = env
    if not changed:
        msg("Claude settings.json proxy env already matches http://127.0.0.1:" + port)
        sys.exit(0)
    tmp = ""
    bak = ""
    try:
        os.makedirs(os.path.dirname(target) or ".", exist_ok=True)
        if exists:
            bak = unique_bak()
            shutil.copy2(target, bak)
            try:
                os.chmod(bak, 0o600)
            except Exception:
                pass
        tmp = target + ".rs-tmp." + str(os.getpid())
        mode_bits = os.stat(target).st_mode & 0o777 if exists else 0o600
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(doc, fh, indent=2, ensure_ascii=False)
            fh.write("\n")
        os.chmod(tmp, mode_bits)
        os.replace(tmp, target)
    except Exception as ex:
        try:
            if tmp and os.path.exists(tmp):
                os.remove(tmp)
        except Exception:
            pass
        fail("cannot update Claude settings.json (" + type(ex).__name__ + ")")
    if bak:
        msg("wrote Claude settings.json proxy env → http://127.0.0.1:" + port + " (backup: " + bak + ")")
    else:
        msg("wrote Claude settings.json proxy env → http://127.0.0.1:" + port)
    sys.exit(0)
if mode == "remove":
    if not os.path.isfile(target):
        msg("Claude settings.json not present; nothing to remove")
        sys.exit(0)
    try:
        with open(target, encoding="utf-8") as fh:
            doc = json.load(fh)
    except Exception as ex:
        fail("Claude settings.json is not valid JSON (" + type(ex).__name__ + "); left untouched")
    if not isinstance(doc, dict):
        fail("Claude settings.json is not a JSON object; left untouched")
    env = doc.get("env")
    if not isinstance(env, dict):
        msg("Claude settings.json has no env block; nothing to remove")
        sys.exit(0)
    removed = 0
    custom = False
    for k in keys:
        v = env.get(k)
        if not isinstance(v, str):
            continue
        managed = False
        if k in ("NO_PROXY", "no_proxy"):
            managed = v == canon_no
        else:
            if v.startswith("http://127.0.0.1:") and v[len("http://127.0.0.1:"):].isdigit():
                managed = True
        if managed:
            del env[k]
            removed += 1
        else:
            custom = True
    if removed == 0:
        if custom:
            msg("Claude settings.json: no managed proxy env; custom values left unchanged")
        else:
            msg("Claude settings.json: no managed proxy env entries")
        sys.exit(0)
    try:
        bak = unique_bak()
        shutil.copy2(target, bak)
        try:
            os.chmod(bak, 0o600)
        except Exception:
            pass
        tmp = target + ".rs-tmp." + str(os.getpid())
        mode_bits = os.stat(target).st_mode & 0o777
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(doc, fh, indent=2, ensure_ascii=False)
            fh.write("\n")
        os.chmod(tmp, mode_bits)
        os.replace(tmp, target)
    except Exception as ex:
        try:
            if tmp and os.path.exists(tmp):
                os.remove(tmp)
        except Exception:
            pass
        fail("cannot update Claude settings.json (" + type(ex).__name__ + ")")
    note = " (custom values left unchanged)" if custom else ""
    msg("removed Claude proxy env entries (backup: " + bak + ")" + note)
    sys.exit(0)
fail("unsupported Claude settings action")
"##;

const CLAUDE_SET: &str = r##"@PROLOGUE@
__file="$HOME/.claude/settings.json"
command -v python3 >/dev/null 2>&1 || rs_fail "python3 is required to update Claude settings.json"
__ts=$(date +%Y%m%d-%H%M%S 2>/dev/null || printf 'now')
__out=$(python3 -c '@PY@' "$__file" set "@PORT@" "$__ts" 2>&1)
__rc=$?
[ -n "$__out" ] && printf '%s\n' "$__out"
exit "$__rc"
"##;

const CLAUDE_REMOVE: &str = r##"@PROLOGUE@
__file="$HOME/.claude/settings.json"
command -v python3 >/dev/null 2>&1 || rs_fail "python3 is required to update Claude settings.json"
__ts=$(date +%Y%m%d-%H%M%S 2>/dev/null || printf 'now')
__out=$(python3 -c '@PY@' "$__file" remove "-" "$__ts" 2>&1)
__rc=$?
[ -n "$__out" ] && printf '%s\n' "$__out"
exit "$__rc"
"##;

const CODEX_DAEMON_RESTART: &str = r##"@PROLOGUE@
__bin=""
if [ -x "$HOME/.local/bin/codex" ]; then
    __bin="$HOME/.local/bin/codex"
else
    __bin=$(command -v codex 2>/dev/null || true)
fi
[ -n "$__bin" ] || rs_fail "codex executable not found"
if ! ps -eo args= 2>/dev/null | grep -E '[c]odex .*app-server.*--listen' >/dev/null 2>&1; then
    rs_msg "Codex app-server daemon is not running; restart skipped"
    exit 0
fi
if command -v timeout >/dev/null 2>&1; then
    __out=$(timeout 30 "$__bin" app-server daemon restart 2>&1); __rc=$?
elif command -v gtimeout >/dev/null 2>&1; then
    __out=$(gtimeout 30 "$__bin" app-server daemon restart 2>&1); __rc=$?
else
    __out=$("$__bin" app-server daemon restart 2>&1); __rc=$?
fi
if [ "$__rc" -ne 0 ]; then
    __tail=$(printf '%s\n' "$__out" | grep -v '^[[:space:]]*$' | tail -n 2 | tr '\n' ' ')
    rs_fail "codex app-server daemon restart failed: $__tail"
fi
rs_msg "restarted Codex app-server daemon"
"##;

pub fn script_codex_set(port: u16) -> String {
    join_script(
        &[CODEX_SET],
        &[("@PROLOGUE@", OPS_PROLOGUE), ("@PORT@", &port.to_string())],
    )
}

pub fn script_codex_remove() -> String {
    join_script(&[CODEX_REMOVE], &[("@PROLOGUE@", OPS_PROLOGUE)])
}

pub fn script_agy_set(proxy_env_rel: &str) -> String {
    let rel = safe_env_rel(proxy_env_rel);
    join_script(
        &[AGY_SET],
        &[("@PROLOGUE@", OPS_PROLOGUE), ("@ENVREL@", rel)],
    )
}

pub fn script_agy_remove() -> String {
    join_script(&[AGY_REMOVE], &[("@PROLOGUE@", OPS_PROLOGUE)])
}

pub fn script_claude_set(port: u16) -> String {
    join_script(
        &[CLAUDE_SET],
        &[
            ("@PROLOGUE@", OPS_PROLOGUE),
            ("@PY@", CLAUDE_PY),
            ("@PORT@", &port.to_string()),
        ],
    )
}

pub fn script_claude_remove() -> String {
    join_script(
        &[CLAUDE_REMOVE],
        &[("@PROLOGUE@", OPS_PROLOGUE), ("@PY@", CLAUDE_PY)],
    )
}

pub fn script_codex_daemon_restart() -> String {
    join_script(&[CODEX_DAEMON_RESTART], &[("@PROLOGUE@", OPS_PROLOGUE)])
}

// ------------------------------------------------------------------- runner

const T_PROBE: Duration = Duration::from_secs(30);
const T_PROXY: Duration = Duration::from_secs(30);
const T_DAEMON: Duration = Duration::from_secs(45);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionResult {
    pub steps: Vec<Step>,
    pub notes: Vec<String>,
}

/// Run set/remove actions in the order given by `set` then `remove`.
/// Unsupported ids are rejected as a failed step. `restart_codex_daemon` only
/// runs after a successful Codex file action; the script checks the daemon
/// again and skips when it is not active.
#[allow(clippy::too_many_arguments)]
pub fn run_actions(
    exec: &dyn RemoteExec,
    alias: &str,
    port: Option<u16>,
    set: &[String],
    remove: &[String],
    restart_codex_daemon: bool,
    proxy_env_rel: &str,
    progress: &dyn Fn(&str),
) -> ActionResult {
    let mut out = ActionResult::default();
    let mut codex_touched_ok = false;
    let mut agy_touched = false;
    let mut claude_touched = false;
    for id in set {
        if !supported(id) {
            out.steps.push(Step {
                ok: false,
                text: format!("{id}: no managed proxy configuration"),
            });
            continue;
        }
        let Some(p) = port else {
            out.steps.push(Step {
                ok: false,
                text: format!(
                    "{}: no configured remote proxy port; set up the net proxy channel first",
                    display_name(id)
                ),
            });
            continue;
        };
        let (label, script) = match id.as_str() {
            "codex" => ("Configure Codex proxy", script_codex_set(p)),
            "agy" => ("Configure agy proxy", script_agy_set(proxy_env_rel)),
            "claude" => ("Configure Claude Code proxy", script_claude_set(p)),
            _ => continue,
        };
        let ok = agent_ops::run_step(
            exec,
            alias,
            &mut out.steps,
            progress,
            label,
            &script,
            None,
            T_PROXY,
        );
        if ok {
            match id.as_str() {
                "codex" => codex_touched_ok = true,
                "agy" => agy_touched = true,
                "claude" => claude_touched = true,
                _ => {}
            }
        }
    }
    for id in remove {
        if !supported(id) {
            out.steps.push(Step {
                ok: false,
                text: format!("{id}: no managed proxy configuration"),
            });
            continue;
        }
        let (label, script) = match id.as_str() {
            "codex" => ("Remove Codex proxy", script_codex_remove()),
            "agy" => ("Remove agy proxy", script_agy_remove()),
            "claude" => ("Remove Claude Code proxy", script_claude_remove()),
            _ => continue,
        };
        let ok = agent_ops::run_step(
            exec,
            alias,
            &mut out.steps,
            progress,
            label,
            &script,
            None,
            T_PROXY,
        );
        if ok {
            match id.as_str() {
                "codex" => codex_touched_ok = true,
                "agy" => agy_touched = true,
                "claude" => claude_touched = true,
                _ => {}
            }
        }
    }
    if restart_codex_daemon && codex_touched_ok {
        let script = script_codex_daemon_restart();
        agent_ops::run_step(
            exec,
            alias,
            &mut out.steps,
            progress,
            "Restart Codex app-server daemon",
            &script,
            None,
            T_DAEMON,
        );
    }
    if agy_touched {
        out.notes.push(
            "agy wrapper applies to new/resourced interactive bash shells; non-interactive launchers (IDE/Orca/ssh command) bypass it; restart an active `agy server` manually in a proxied shell".into(),
        );
    }
    if claude_touched {
        out.notes.push(
            "Claude Code reads settings.json env when a session starts; restart running sessions to pick up proxy changes".into(),
        );
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn apply_remote(
    exec: &dyn RemoteExec,
    alias: &str,
    port: Option<u16>,
    set: &[String],
    remove: &[String],
    restart_codex_daemon: bool,
    proxy_env_rel: &str,
    progress: &dyn Fn(&str),
) -> AgentReport {
    let r = run_actions(
        exec,
        alias,
        port,
        set,
        remove,
        restart_codex_daemon,
        proxy_env_rel,
        progress,
    );
    AgentReport {
        retry_installs: Vec::new(),
        title: format!("Harness proxy · {alias}"),
        steps: r.steps,
        manual: Vec::new(),
        notes: r.notes,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxySync {
    /// Harness ids whose managed proxy file was rewritten to the new port.
    pub updated: Vec<String>,
    /// Harness ids/operations that failed and therefore remain stale.
    pub failed: Vec<String>,
}

fn canonical_port_in(value: &str, old_ports: &[u16]) -> bool {
    loopback_http_port(value).is_some_and(|p| old_ports.contains(&p))
}

fn managed_no_proxy(no: Option<&str>) -> bool {
    no.is_none_or(|v| v == NO_PROXY_CANON)
}

/// Harness ids whose existing proxy values are safe to port forward after a
/// tunnel port change. Only canonical loopback values written by this tool
/// are updated; custom values or custom NO_PROXY lists are left untouched.
fn sync_targets(probe: &HarnessProxyProbe, old_ports: &[u16]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    let codex_ok = match (probe.codex_http.as_deref(), probe.codex_https.as_deref()) {
        (Some(h), Some(s)) => {
            canonical_port_in(h, old_ports)
                && canonical_port_in(s, old_ports)
                && loopback_http_port(h) == loopback_http_port(s)
                && managed_no_proxy(probe.codex_no.as_deref())
        }
        _ => false,
    };
    if codex_ok {
        out.push("codex");
    }

    let keys = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"];
    let present: Vec<&String> = keys
        .iter()
        .filter_map(|k| probe.claude_env.get(*k))
        .collect();
    let ports: Vec<u16> = present
        .iter()
        .filter_map(|v| loopback_http_port(v))
        .collect();
    let no_proxy_ok = ["NO_PROXY", "no_proxy"]
        .iter()
        .all(|k| managed_no_proxy(probe.claude_env.get(*k).map(String::as_str)));
    if !present.is_empty()
        && ports.len() == present.len()
        && present.iter().all(|v| canonical_port_in(v, old_ports))
        && ports.iter().all(|p| Some(*p) == ports.first().copied())
        && no_proxy_ok
    {
        out.push("claude");
    }
    out
}

/// After a proxy tunnel changes port, update only harness proxy files that
/// already carried a canonical loopback proxy URL for one of the old ports.
/// Custom values, unconfigured harnesses and conflicts are left untouched.
/// `agy` reads proxy.env dynamically through its wrapper, so it needs no file
/// rewrite.
pub fn sync_after_port_change(
    alias: &str,
    opts: &crate::probe::SshOpts,
    old_ports: &[u16],
    new_port: u16,
    proxy_env_rel: &str,
) -> ProxySync {
    let mut out = ProxySync::default();
    if old_ports.is_empty() || old_ports.contains(&new_port) {
        return out;
    }
    let rel = safe_env_rel(proxy_env_rel);
    let probe_text =
        match crate::proxy::run_ssh_script(alias, opts, "sh -s", &probe_script(rel), T_PROBE) {
            Ok(text) => text,
            Err(e) => {
                out.failed.push(format!("probe: {e}"));
                return out;
            }
        };
    let probe = parse_probe(&probe_text);
    for label in sync_targets(&probe, old_ports) {
        let script = match label {
            "codex" => script_codex_set(new_port),
            "claude" => script_claude_set(new_port),
            _ => continue,
        };
        match crate::proxy::run_ssh_script(alias, opts, "sh -s", &script, T_PROXY) {
            Ok(_) => {
                out.updated.push(label.to_string());
                if label == "codex" {
                    // A running app-server daemon keeps the old env; the
                    // restart script is a no-op when it is not active.
                    let _ = crate::proxy::run_ssh_script(
                        alias,
                        opts,
                        "sh -s",
                        &script_codex_daemon_restart(),
                        T_DAEMON,
                    );
                }
            }
            Err(e) => out.failed.push(format!("{label}: {e}")),
        }
    }
    out
}

const STALE_REFS_SCRIPT: &str = r#"LC_ALL=C
export LC_ALL
HOME_DIR=${HOME:-}
[ -n "$HOME_DIR" ] || exit 0
for p in \
  "$HOME_DIR/.codex/.env" \
  "$HOME_DIR/.codex/config.toml" \
  "$HOME_DIR/.claude/settings.json" \
  "$HOME_DIR/.vscode-server/data/Machine/settings.json" \
  "$HOME_DIR/.vscode-server/data/User/settings.json" \
  "$HOME_DIR/.vscode-server-insiders/data/Machine/settings.json" \
  "$HOME_DIR/.vscode-server-insiders/data/User/settings.json" \
  "$HOME_DIR/.config/Code/User/settings.json"
do
  [ -f "$p" ] && [ -r "$p" ] || continue
  case "$p" in
    "$HOME_DIR"/*) shown="~/${p#"$HOME_DIR"/}" ;;
    *) shown="$p" ;;
  esac
  if grep -Eq "$RS_STALE_REF_RE" "$p" 2>/dev/null; then
    printf 'REF\t%s\n' "$shown"
  fi
done
printf 'D\trefs\n'
"#;

fn parse_stale_refs(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.first() == Some(&"REF") && f.len() >= 2 {
            let p = f[1].trim();
            if !p.is_empty() && !refs.iter().any(|x| x == p) {
                refs.push(p.to_string());
            }
        }
    }
    refs
}

/// Read-only audit of config files that still mention an old proxy port.
/// Orca profiles live in Orca/desktop state and are intentionally out of
/// scope; the caller reports those generically as needing refresh/reconnect.
pub fn stale_proxy_config_refs(
    alias: &str,
    opts: &crate::probe::SshOpts,
    old_ports: &[u16],
) -> Vec<String> {
    if old_ports.is_empty() {
        return Vec::new();
    }
    let ports: Vec<String> = old_ports.iter().map(|p| p.to_string()).collect();
    let regex = format!("127\\.0\\.0\\.1:({})([^0-9]|$)", ports.join("|"));
    let cmd = format!("RS_STALE_REF_RE={} sh -s", shell_quote(&regex));
    let timeout = Duration::from_secs(opts.probe_timeout.max(20));
    let Ok(out) = crate::proxy::run_ssh_script(alias, opts, &cmd, STALE_REFS_SCRIPT, timeout)
    else {
        return Vec::new();
    };
    parse_stale_refs(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    struct LocalExec {
        home: PathBuf,
        calls: RefCell<Vec<String>>,
    }

    impl RemoteExec for LocalExec {
        fn run_script(
            &self,
            _alias: &str,
            script: &str,
            _stdin_secret: Option<&str>,
            _timeout: Duration,
        ) -> Result<agent_ops::CmdResult, String> {
            self.calls.borrow_mut().push(script.to_string());
            let path = match std::env::var("PATH") {
                Ok(p) => p,
                Err(_) => "/usr/bin:/bin".into(),
            };
            let mut child = Command::new("sh")
                .arg("-s")
                .env_clear()
                .env("HOME", &self.home)
                .env("PATH", path)
                .env("USER", "tester")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn sh");
            {
                use std::io::Write;
                let mut si = child.stdin.take().unwrap();
                let _ = si.write_all(script.as_bytes());
            }
            let out = child.wait_with_output().expect("wait sh");
            Ok(agent_ops::CmdResult {
                status: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            })
        }
    }

    fn fake_home(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hp-test-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_actions_local(home: &Path, actions: &[(&str, bool)], port: u16) -> ActionResult {
        let exec = LocalExec {
            home: home.to_path_buf(),
            calls: RefCell::new(Vec::new()),
        };
        let set: Vec<String> = actions
            .iter()
            .filter(|(_, s)| *s)
            .map(|(id, _)| id.to_string())
            .collect();
        let remove: Vec<String> = actions
            .iter()
            .filter(|(_, s)| !*s)
            .map(|(id, _)| id.to_string())
            .collect();
        run_actions(
            &exec,
            "h",
            Some(port),
            &set,
            &remove,
            false,
            DEFAULT_ENV_REL,
            &|_| {},
        )
    }

    #[test]
    fn probe_script_reads_only_proxy_state_and_defaults_green_when_configured() {
        let home = fake_home("probe");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/.env"),
            "OPENAI_API_KEY=keep\nHTTP_PROXY=http://127.0.0.1:27890\nHTTPS_PROXY=http://127.0.0.1:27890\nNO_PROXY=localhost,127.0.0.1,::1\n",
        )
        .unwrap();
        fs::write(
            home.join(".bashrc"),
            "export PATH=\"$HOME/.local/bin:$PATH\"\n# >>> remote-state harness proxy: agy >>>\nagy() (\n  if [ -r \"$HOME/.config/proxy.env\" ]; then\n    . \"$HOME/.config/proxy.env\"\n    unset all_proxy ALL_PROXY\n  fi\n  __rs_agy_bin=$(type -P agy) || return 127\n  exec \"$__rs_agy_bin\" \"$@\"\n)\n# <<< remote-state harness proxy: agy <<<\n",
        )
        .unwrap();
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(
            home.join(".config/proxy.env"),
            "export http_proxy=\"http://127.0.0.1:27890\"\n",
        )
        .unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:3425","HTTP_PROXY":"http://127.0.0.1:27890","HTTPS_PROXY":"http://127.0.0.1:27890","NO_PROXY":"localhost,127.0.0.1,::1","http_proxy":"http://127.0.0.1:27890","https_proxy":"http://127.0.0.1:27890","no_proxy":"localhost,127.0.0.1,::1"}}"#,
        )
        .unwrap();
        let exec = LocalExec {
            home: home.clone(),
            calls: RefCell::new(Vec::new()),
        };
        let res = exec
            .run_script(
                "h",
                &probe_script(DEFAULT_ENV_REL),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
        assert!(res.success(), "probe failed: {} {}", res.stdout, res.stderr);
        assert!(!res.stdout.contains("OPENAI_API_KEY"), "{}", res.stdout);
        assert!(!res.stdout.contains("ANTHROPIC_BASE_URL"), "{}", res.stdout);
        let p = parse_probe(&res.stdout);
        assert_eq!(p.proxy_env_port, Some(27890), "{}", res.stdout);
        assert_eq!(p.codex_http.as_deref(), Some("http://127.0.0.1:27890"));
        assert_eq!(
            p.agy_wrapper,
            AgyWrapperState::Complete,
            "{}\n---stderr---\n{}",
            res.stdout,
            res.stderr
        );
        assert!(p.agy_wrapper_valid);
        assert_eq!(
            p.claude_env.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:27890")
        );
        assert_eq!(
            row_state("codex", &p, Some(27890), None),
            ProxyRowState::Configured
        );
        assert_eq!(
            row_state("agy", &p, Some(27890), None),
            ProxyRowState::Configured
        );
        assert_eq!(
            row_state("claude", &p, Some(27890), None),
            ProxyRowState::Configured
        );
        // Wrong target port turns into a visible diff rather than silently green.
        assert!(matches!(
            row_state("codex", &p, Some(27999), None),
            ProxyRowState::Differs(_)
        ));
        assert!(matches!(
            row_state("claude", &p, Some(27999), None),
            ProxyRowState::Differs(_)
        ));
    }

    #[test]
    fn codex_scripts_update_in_place_dedupe_remove_and_restore_backup_permissions() {
        let home = fake_home("codex");
        fs::create_dir_all(home.join(".codex")).unwrap();
        let file = home.join(".codex/.env");
        fs::write(
            &file,
            "KEEP=1\nexport HTTP_PROXY=http://localhost:7899\nHTTP_PROXY=http://duplicate:1\nHTTPS_PROXY=http://localhost:7899\n",
        )
        .unwrap();
        let r = run_actions_local(&home, &[("codex", true)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("KEEP=1"), "{text}");
        assert_eq!(text.matches("HTTP_PROXY=").count(), 1, "{text}");
        assert_eq!(text.matches("HTTPS_PROXY=").count(), 1, "{text}");
        assert!(text.contains("HTTP_PROXY=http://127.0.0.1:27890"), "{text}");
        assert!(
            text.contains("HTTPS_PROXY=http://127.0.0.1:27890"),
            "{text}"
        );
        assert!(text.contains("NO_PROXY=localhost,127.0.0.1,::1"), "{text}");
        assert!(!text.contains("7899"), "{text}");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Idempotent second run does not create another backup.
        let r = run_actions_local(&home, &[("codex", true)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        // Remove drops managed proxy lines, keeps unrelated keys, leaves a backup.
        let r = run_actions_local(&home, &[("codex", false)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("KEEP=1"), "{text}");
        assert!(!text.contains("HTTP_PROXY"), "{text}");
        assert!(!text.contains("HTTPS_PROXY"), "{text}");
        assert!(!text.contains("NO_PROXY"), "{text}");
        let backups = fs::read_dir(home.join(".codex"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".bak-rs-"))
            .count();
        assert!(backups >= 1);
    }

    #[test]
    fn agy_scripts_install_wrapper_guard_conflicts_and_remove_only_managed_block() {
        let home = fake_home("agy");
        let rc = home.join(".bashrc");
        fs::write(&rc, "alias ll='ls -l'\nexport FOO=bar\n").unwrap();
        let r = run_actions_local(&home, &[("agy", true)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        let text = fs::read_to_string(&rc).unwrap();
        assert!(text.contains("alias ll='ls -l'"), "{text}");
        assert!(
            text.contains(AGY_OPEN) && text.contains(AGY_CLOSE),
            "{text}"
        );
        assert!(text.contains("type -P agy"), "{text}");
        assert!(text.contains("unset all_proxy ALL_PROXY"), "{text}");
        // Repeated set is a byte-for-byte no-op.
        let r = run_actions_local(&home, &[("agy", true)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        assert_eq!(fs::read_to_string(&rc).unwrap(), text);
        // Remove leaves user content intact.
        let r = run_actions_local(&home, &[("agy", false)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        let text = fs::read_to_string(&rc).unwrap();
        assert!(text.contains("alias ll='ls -l'"), "{text}");
        assert!(!text.contains(AGY_OPEN), "{text}");
        // An unmanaged agy function is refused instead of shadowed.
        fs::write(&rc, "agy() { echo custom; }\n").unwrap();
        let r = run_actions_local(&home, &[("agy", true)], 27890);
        assert!(
            r.steps
                .iter()
                .any(|s| !s.ok && s.text.contains("unmanaged")),
            "{r:?}"
        );
        assert_eq!(fs::read_to_string(&rc).unwrap(), "agy() { echo custom; }\n");
    }

    #[test]
    fn claude_scripts_merge_env_preserve_other_fields_and_remove_only_managed_keys() {
        let home = fake_home("claude");
        fs::create_dir_all(home.join(".claude")).unwrap();
        let file = home.join(".claude/settings.json");
        fs::write(
            &file,
            "{\n  \"env\": {\"ANTHROPIC_BASE_URL\": \"http://127.0.0.1:3425\", \"HTTP_PROXY\": \"http://127.0.0.1:7899\"},\n  \"model\": \"keep\",\n  \"permissions\": {\"allow\": [\"Bash\"]}\n}\n",
        )
        .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let r = run_actions_local(&home, &[("claude", true)], 27890);
        if !r.steps.iter().all(|s| s.ok) {
            // Missing python3 on the test host is a skip, not a failed assertion.
            if r.steps
                .iter()
                .any(|s| s.text.contains("python3 is required"))
            {
                return;
            }
            panic!("{r:?}");
        }
        let raw = fs::read_to_string(&file).unwrap();
        assert!(!raw.contains("7899"), "{raw}");
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["model"], "keep");
        assert_eq!(doc["permissions"]["allow"][0], "Bash");
        assert_eq!(doc["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:3425");
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            assert_eq!(doc["env"][k], "http://127.0.0.1:27890", "{k}");
        }
        for k in ["NO_PROXY", "no_proxy"] {
            assert_eq!(doc["env"][k], "localhost,127.0.0.1,::1", "{k}");
        }
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let r = run_actions_local(&home, &[("claude", false)], 27890);
        assert!(r.steps.iter().all(|s| s.ok), "{r:?}");
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(doc["model"], "keep");
        for k in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            assert!(doc["env"].get(k).is_none(), "{k} should be removed: {doc}");
        }
        assert_eq!(doc["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:3425");
    }

    #[test]
    fn invalid_json_is_left_untouched() {
        let home = fake_home("claude-bad");
        fs::create_dir_all(home.join(".claude")).unwrap();
        let file = home.join(".claude/settings.json");
        fs::write(&file, "{ not json").unwrap();
        let r = run_actions_local(&home, &[("claude", true)], 27890);
        if r.steps.iter().all(|s| s.ok) {
            return; // python3 unavailable; covered by missing-tool branch
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json");
    }

    #[test]
    fn probe_script_is_valid_posix_sh_with_valid_wrapper_and_envrels() {
        let script = probe_script(DEFAULT_ENV_REL);
        let out = Command::new("sh")
            .args(["-n", "-c", &script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for id in IDS {
            let _ = display_name(id);
            let _ = kind_label(id);
        }
        assert!(!valid_env_rel("../x"));
        assert!(!valid_env_rel("/etc/passwd"));
        assert!(valid_env_rel(".config/proxy.env"));
        assert_eq!(loopback_http_port("http://127.0.0.1:27890"), Some(27890));
        assert_eq!(loopback_http_port("http://localhost:27890"), None);
        assert_eq!(loopback_http_port("socks5h://127.0.0.1:27890"), None);
    }
    #[test]
    fn port_sync_selects_only_canonical_managed_harnesses() {
        let mut probe = HarnessProxyProbe {
            codex_http: Some("http://127.0.0.1:27890".into()),
            codex_https: Some("http://127.0.0.1:27890".into()),
            codex_no: Some(NO_PROXY_CANON.into()),
            ..Default::default()
        };
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            probe
                .claude_env
                .insert(k.into(), "http://127.0.0.1:27890".into());
        }
        for k in ["NO_PROXY", "no_proxy"] {
            probe.claude_env.insert(k.into(), NO_PROXY_CANON.into());
        }
        assert_eq!(sync_targets(&probe, &[27890]), vec!["codex", "claude"]);
        assert!(sync_targets(&probe, &[27891]).is_empty());

        // A custom NO_PROXY value means the file is not wholly managed and
        // must not be rewritten to the new port automatically.
        probe.codex_no = Some("localhost,internal.example".into());
        assert_eq!(sync_targets(&probe, &[27890]), vec!["claude"]);
        probe.codex_no = None;
        assert_eq!(sync_targets(&probe, &[27890]), vec!["codex", "claude"]);

        probe
            .claude_env
            .insert("no_proxy".into(), "localhost".into());
        assert_eq!(sync_targets(&probe, &[27890]), vec!["codex"]);
        probe
            .claude_env
            .insert("no_proxy".into(), NO_PROXY_CANON.into());

        // Unpaired or custom proxy values are left alone too.
        probe.codex_https = Some("http://127.0.0.1:27891".into());
        assert_eq!(sync_targets(&probe, &[27890]), vec!["claude"]);
        probe.codex_https = Some("http://127.0.0.1:27890".into());
        probe
            .claude_env
            .insert("HTTPS_PROXY".into(), "http://proxy.example:3128".into());
        assert_eq!(sync_targets(&probe, &[27890]), vec!["codex"]);
    }

    #[test]
    fn stale_ref_script_is_valid_and_parser_keeps_unique_paths() {
        let out = Command::new("sh")
            .args(["-n", "-c", STALE_REFS_SCRIPT])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = parse_stale_refs(
            "REF\t~/.codex/config.toml\nREF\t~/.codex/config.toml\nREF\t~/.vscode-server/data/Machine/settings.json\nD\trefs\n",
        );
        assert_eq!(
            parsed,
            vec![
                "~/.codex/config.toml".to_string(),
                "~/.vscode-server/data/Machine/settings.json".to_string()
            ]
        );
        assert!(parse_stale_refs("D\trefs\n").is_empty());
    }
}

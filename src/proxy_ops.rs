// Active operations for the `net` view: install/repair a reverse-SSH proxy
// service, stop it, or uninstall it. Reads/checks stay in `proxy.rs`; this
// module only runs when the user explicitly confirms an action.
//
// The desired state is always "proxy_on works": a local LaunchAgent running a
// reverse tunnel to a remote loopback port, remote proxy.env + shell helpers
// describing that same port, and a passing end-to-end check. Every operation
// finishes by re-reading local state and probing the real path instead of
// trusting launchctl/ssh exit codes alone.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::hosts::home_dir;
use crate::magpie::{
    self, MagpieProbe, MagpieSettings, MagpieState, RemoteState as MagpieRemoteState,
};
use crate::net::NetChannel;
use crate::probe::SshOpts;
use crate::proxy::{
    self, is_loopback, valid_label, valid_remote_env, Health, LocalService, LocalStatus,
    ProxySettings, ProxyState, Reach, RemoteProbe, RemoteState,
};
use crate::tunnel_owner::{self, OwnerCleanup};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetAction {
    /// Install/repair/start so proxy_on works (idempotent convergence).
    Ensure,
    /// Stop the local LaunchAgent, keeping plist and remote config intact.
    Stop,
    /// Stop and remove the local LaunchAgent plus managed remote proxy config.
    Uninstall,
}

impl NetAction {
    pub fn verb(self) -> &'static str {
        match self {
            NetAction::Ensure => "install/repair",
            NetAction::Stop => "stop",
            NetAction::Uninstall => "uninstall",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionPlan {
    pub action: NetAction,
    pub channel: NetChannel,
    pub alias: String,
    pub title: String,
    /// Current state shown in the confirmation dialog.
    pub current: String,
    pub port: Option<u16>,
    pub port_note: Option<String>,
    pub steps: Vec<String>,
    pub warning: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    Ok,
    Warn,
    Fail,
}

#[derive(Clone, Debug)]
pub struct OpOutcome {
    pub idx: usize,
    pub channel: NetChannel,
    pub action: NetAction,
    pub kind: OpKind,
    pub message: String,
    /// Fresh local LaunchAgent state after the action, when available.
    pub local: Option<LocalService>,
    /// Fresh end-to-end proxy probe result, when the action ran one.
    pub probe: Option<RemoteProbe>,
    /// Fresh end-to-end Magpie probe result, when the action ran one.
    pub magpie: Option<MagpieProbe>,
    pub checked_at: Option<String>,
}

impl OpOutcome {
    fn fail(
        idx: usize,
        channel: NetChannel,
        action: NetAction,
        message: impl Into<String>,
    ) -> OpOutcome {
        OpOutcome {
            idx,
            channel,
            action,
            kind: OpKind::Fail,
            message: message.into(),
            local: None,
            probe: None,
            magpie: None,
            checked_at: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct OpContext {
    /// Channel this operation targets; one action never touches another.
    pub channel: NetChannel,
    pub settings: ProxySettings,
    pub magpie: MagpieSettings,
    pub ssh_opts: SshOpts,
    pub ssh_config: PathBuf,
    /// Host order used by the UI; `idx` in operations indexes this list.
    pub names: Vec<String>,
    pub agents_dir: PathBuf,
    /// Directory holding per-host wrapper scripts (`~/.local/bin`).
    pub wrapper_dir: PathBuf,
    /// Private directory for LaunchAgent stdout/stderr logs.
    pub log_dir: PathBuf,
    pub launchctl: String,
}

impl OpContext {
    pub fn new(
        settings: ProxySettings,
        ssh_opts: SshOpts,
        ssh_config: PathBuf,
        names: Vec<String>,
    ) -> OpContext {
        OpContext {
            channel: NetChannel::Proxy,
            settings,
            magpie: MagpieSettings::default(),
            ssh_opts,
            ssh_config,
            names,
            agents_dir: proxy::launch_agents_dir(),
            wrapper_dir: default_wrapper_dir(),
            log_dir: default_log_dir(),
            launchctl: proxy::launchctl_cmd(),
        }
    }

    pub fn magpie(
        settings: MagpieSettings,
        proxy_settings: ProxySettings,
        ssh_opts: SshOpts,
        ssh_config: PathBuf,
        names: Vec<String>,
    ) -> OpContext {
        OpContext {
            channel: NetChannel::Magpie,
            settings: proxy_settings,
            magpie: settings,
            ssh_opts,
            ssh_config,
            names,
            agents_dir: proxy::launch_agents_dir(),
            wrapper_dir: default_wrapper_dir(),
            log_dir: default_log_dir(),
            launchctl: proxy::launchctl_cmd(),
        }
    }
}

pub fn default_wrapper_dir() -> PathBuf {
    home_dir().join(".local/bin")
}

pub fn default_log_dir() -> PathBuf {
    home_dir().join(".local/state/remote-state/logs")
}

fn now_hms() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn expected_label(settings: &ProxySettings, alias: &str) -> String {
    format!("{}.{}", settings.label, alias)
}

fn expected_magpie_label(settings: &MagpieSettings, alias: &str) -> String {
    format!("{}.{}", settings.label, alias)
}

/// LaunchAgent label prefix for the context's channel.
fn ctx_label_prefix(ctx: &OpContext) -> &str {
    match ctx.channel {
        NetChannel::Proxy => &ctx.settings.label,
        NetChannel::Magpie => &ctx.magpie.label,
    }
}

fn ctx_label(ctx: &OpContext, alias: &str) -> String {
    format!("{}.{}", ctx_label_prefix(ctx), alias)
}

fn plist_path(ctx: &OpContext, alias: &str) -> PathBuf {
    ctx.agents_dir
        .join(format!("{}.{}.plist", ctx_label_prefix(ctx), alias))
}

fn wrapper_filename(alias: &str) -> String {
    NetChannel::Proxy.wrapper_filename(alias)
}

fn wrapper_path(ctx: &OpContext, alias: &str) -> PathBuf {
    ctx.wrapper_dir.join(ctx.channel.wrapper_filename(alias))
}

fn has_expected_wrapper_program_for(
    channel: NetChannel,
    local: &LocalService,
    alias: &str,
    wrapper_dir: &Path,
) -> bool {
    let expected = wrapper_dir.join(channel.wrapper_filename(alias));
    local.program.as_deref() == Some(expected.display().to_string().as_str())
}

fn has_expected_wrapper_program(local: &LocalService, alias: &str, wrapper_dir: &Path) -> bool {
    has_expected_wrapper_program_for(NetChannel::Proxy, local, alias, wrapper_dir)
}

fn tilde_path(path: &Path) -> String {
    let home = home_dir();
    if let Ok(rest) = path.strip_prefix(&home) {
        format!("~/{}", rest.display())
    } else {
        path.display().to_string()
    }
}

fn service_word(status: LocalStatus) -> &'static str {
    match status {
        LocalStatus::Running => "running",
        LocalStatus::Stopped => "stopped",
        LocalStatus::Missing => "missing",
    }
}

fn state_summary(local: &LocalService, health: Health) -> String {
    format!(
        "{} · proxy {} ({})",
        service_word(local.status),
        health.glyph(),
        health.as_str()
    )
}

fn validate_alias_and_label(settings: &ProxySettings, alias: &str) -> Result<String, String> {
    validate_label_pair(alias, expected_label(settings, alias), "proxy")
}

fn validate_magpie_alias_and_label(
    settings: &MagpieSettings,
    alias: &str,
) -> Result<String, String> {
    validate_label_pair(alias, expected_magpie_label(settings, alias), "magpie")
}

fn validate_label_pair(alias: &str, label: String, channel: &str) -> Result<String, String> {
    if !valid_label(alias) {
        return Err(format!(
            "host alias {alias:?} cannot be used in a LaunchAgent label"
        ));
    }
    if !valid_label(&label) {
        return Err(format!(
            "LaunchAgent label {label:?} is not valid; check the configured {channel} label prefix"
        ));
    }
    Ok(label)
}

// --------------------------------------------------------------- planning --

#[derive(Clone, Debug, PartialEq, Eq)]
struct PortChoice {
    port: u16,
    rewrite_plist: bool,
    start: bool,
    note: Option<String>,
}

fn fresh_port(
    settings: &ProxySettings,
    remote_ports: &HashSet<u16>,
    used_ports: &HashSet<u16>,
    also_avoid: Option<u16>,
) -> Result<u16, String> {
    let mut p = settings.port_base;
    loop {
        if p >= 1024
            && !remote_ports.contains(&p)
            && !used_ports.contains(&p)
            && Some(p) != also_avoid
        {
            return Ok(p);
        }
        if p == u16::MAX {
            return Err(format!(
                "no free tunnel port found at or above {}",
                settings.port_base
            ));
        }
        p += 1;
    }
}

fn choose_port(
    settings: &ProxySettings,
    local: &LocalService,
    alias: &str,
    remote_ports: &HashSet<u16>,
    used_ports: &HashSet<u16>,
    wrapper_dir: &Path,
) -> Result<PortChoice, String> {
    let label = expected_label(settings, alias);
    let plist_shape_ok =
        local.plist.is_some() && local.parse_error.is_none() && local.label == label;
    let current_plist = plist_shape_ok
        && has_expected_wrapper_program(local, alias, wrapper_dir)
        && local.owner_helper;
    let valid_forward = local
        .forward
        .as_ref()
        .filter(|f| plist_shape_ok && f.upstream == settings.upstream && is_loopback(&f.bind));

    if let Some(f) = valid_forward {
        match local.status {
            LocalStatus::Running => {
                // Plan preview only: execute_ensure stops the local service and
                // cleans this channel's recorded remote owner before choosing.
                // A gracefully closed tunnel normally releases its port, so the
                // same port can be reused; a still-unknown holder falls back to
                // a fresh port during execution.
                let listening = remote_ports.contains(&f.port);
                return Ok(PortChoice {
                    port: f.port,
                    rewrite_plist: !current_plist,
                    start: true,
                    note: Some(if !current_plist {
                        format!(
                            "rewrite LaunchAgent and restart on existing port :{} (or the next free port if it stays occupied)",
                            f.port
                        )
                    } else if listening {
                        format!(
                            "stop, release or clean :{} if possible, then restart on the same port; otherwise choose a free port",
                            f.port
                        )
                    } else {
                        format!("restart service on existing port :{}", f.port)
                    }),
                });
            }
            LocalStatus::Stopped => {
                if !remote_ports.contains(&f.port) {
                    return Ok(PortChoice {
                        port: f.port,
                        rewrite_plist: !current_plist,
                        start: true,
                        note: Some(format!("reuse configured port :{}", f.port)),
                    });
                }
                let port = fresh_port(settings, remote_ports, used_ports, Some(f.port))?;
                return Ok(PortChoice {
                    port,
                    rewrite_plist: true,
                    start: true,
                    note: Some(format!(
                        "port :{} is occupied; choose free port :{port} (a recorded owner for this host/channel is cleaned first)",
                        f.port
                    )),
                });
            }
            LocalStatus::Missing => {}
        }
    }

    // Missing plist, malformed/incompatible plist, or a running service whose
    // plist points at the wrong upstream/bind. A running service may still
    // hold its old remote port, so pick a definitely free port.
    let port = fresh_port(settings, remote_ports, used_ports, local.port())?;
    let note = Some(match local.status {
        LocalStatus::Missing => format!("assign free port :{port}"),
        LocalStatus::Stopped => format!("assign free port :{port} (rewrite LaunchAgent)"),
        LocalStatus::Running => {
            format!("rewrite LaunchAgent and restart on free port :{port}")
        }
    });
    Ok(PortChoice {
        port,
        rewrite_plist: true,
        start: true,
        note,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn plan_action(
    action: NetAction,
    alias: &str,
    local: &LocalService,
    state: Option<&ProxyState>,
    settings: &ProxySettings,
    used_ports: &HashSet<u16>,
    wrapper_dir: &Path,
) -> Result<ActionPlan, String> {
    let label = validate_alias_and_label(settings, alias)?;
    let health = state.map(|s| s.health(settings)).unwrap_or(Health::Missing);
    let current = state_summary(local, health);
    let plist = tilde_path(&plist_path_for_plan(settings, alias));
    let env_rel = &settings.remote_env;

    match action {
        NetAction::Ensure => {
            // Already usable: never interrupt a working path just to rewrite
            // files. Verify only (and leave a stopped LaunchAgent alone when
            // an older tunnel is serving). A running service that still points
            // directly at ssh instead of the per-host wrapper is upgraded.
            let running_without_wrapper = local.status == LocalStatus::Running
                && (!has_expected_wrapper_program(local, alias, wrapper_dir)
                    || !local.owner_helper);
            if health == Health::Ok && !running_without_wrapper {
                let port = local.port().or_else(|| {
                    state
                        .and_then(|s| s.remote.last.as_ref())
                        .and_then(|p| p.env_port)
                });
                let mut steps = vec!["re-run the end-to-end proxy check".to_string()];
                if local.status == LocalStatus::Running {
                    steps.insert(
                        0,
                        "service is running and proxy_on is usable; no files are changed".into(),
                    );
                } else {
                    steps.insert(
                        0,
                        "proxy_on is already usable through an existing tunnel; leave the local LaunchAgent and remote config untouched".into(),
                    );
                }
                return Ok(ActionPlan {
                    action,
                    channel: NetChannel::Proxy,
                    alias: alias.to_string(),
                    title: "Verify proxy_on".into(),
                    current,
                    port,
                    port_note: Some("unchanged".into()),
                    steps,
                    warning: None,
                });
            }

            let snapshot_ports: HashSet<u16> = state
                .and_then(|s| s.remote.last.as_ref())
                .filter(|p| p.ssh_error.is_none())
                .map(|p| p.listeners.iter().map(|l| l.port).collect())
                .unwrap_or_default();
            let choice = choose_port(
                settings,
                local,
                alias,
                &snapshot_ports,
                used_ports,
                wrapper_dir,
            )?;
            let mut steps = Vec::new();
            if local.status == LocalStatus::Running {
                steps.push(format!(
                    "stop {label} so the old local session releases its remote listener"
                ));
            }
            if local.status != LocalStatus::Missing {
                steps.push(
                    "clean this host/channel's recorded remote tunnel owner if present (verified PID, boot id, /proc start time and UID only)"
                        .into(),
                );
            }
            if choice.rewrite_plist {
                let wrapper = tilde_path(&wrapper_dir.join(wrapper_filename(alias)));
                if running_without_wrapper {
                    steps.push(format!("install wrapper {wrapper}"));
                } else {
                    steps.push(format!("write wrapper {wrapper}"));
                }
                steps.push(format!("write local LaunchAgent {plist}"));
            }
            if choice.start {
                match local.status {
                    LocalStatus::Running => steps.push(format!(
                        "restart {label} on port :{} (or the next free port if it stays occupied)",
                        choice.port
                    )),
                    _ => steps.push(format!(
                        "enable and start {label} on port :{} (or the next free port if it stays occupied)",
                        choice.port
                    )),
                }
            }
            if !choice.rewrite_plist && local.status == LocalStatus::Running && !choice.start {
                steps.push(format!("keep running service {label}"));
            }
            steps.push(format!(
                "write remote ~/{env_rel} and ~/.bashrc proxy_on helpers for :{}",
                choice.port
            ));
            steps.push("wait for the tunnel and verify end-to-end 204".into());

            let title = match local.status {
                LocalStatus::Missing => "Install and enable proxy forwarding",
                LocalStatus::Stopped => "Start / repair proxy forwarding",
                LocalStatus::Running => "Repair proxy forwarding and verify",
            };
            let mut warnings = Vec::new();
            if local.status == LocalStatus::Running && (choice.rewrite_plist || choice.start) {
                warnings.push(
                    "restarting the LaunchAgent briefly interrupts this host's tunnel".to_string(),
                );
            }
            if let Some(old) = local.port() {
                if old != choice.port {
                    warnings.push(format!(
                        "port changes from :{old} to :{}; remote proxy.env and managed harness proxy files are updated, while Orca profiles, VS Code settings and already-running sessions may need a refresh/reconnect",
                        choice.port
                    ));
                }
            }
            if choice
                .note
                .as_deref()
                .is_some_and(|n| n.contains("occupied"))
            {
                warnings.push("the old port is occupied on the remote host; a free port is used instead of killing remote sessions".into());
            }
            Ok(ActionPlan {
                action,
                channel: NetChannel::Proxy,
                alias: alias.to_string(),
                title: title.into(),
                current,
                port: Some(choice.port),
                port_note: choice.note,
                steps,
                warning: if warnings.is_empty() {
                    None
                } else {
                    Some(warnings.join(" · "))
                },
            })
        }
        NetAction::Stop => {
            if local.status == LocalStatus::Missing {
                return Err(format!("no installed forwarding service for {alias}"));
            }
            let mut steps = vec![
                format!("disable and stop {label} so launchd does not restart it"),
                format!("keep {plist} and remote ~/{env_rel} for later resume"),
                "keep proxy_on definitions; the tunnel port becomes unusable".into(),
            ];
            if health == Health::Ok {
                steps.insert(
                    0,
                    "note: proxy_on is currently served by an existing tunnel; stopping the local LaunchAgent may not break it immediately".into(),
                );
            }
            Ok(ActionPlan {
                action,
                channel: NetChannel::Proxy,
                alias: alias.to_string(),
                title: "Stop proxy forwarding".into(),
                current,
                port: local.port(),
                port_note: None,
                steps,
                warning: Some(
                    "existing remote sshd listeners can linger briefly after the local process exits"
                        .into(),
                ),
            })
        }
        NetAction::Uninstall => {
            if local.status == LocalStatus::Missing {
                return Err(format!("no installed forwarding service for {alias}"));
            }
            let wrapper = tilde_path(&wrapper_dir.join(wrapper_filename(alias)));
            let steps = vec![
                format!("disable and stop {label}"),
                format!("remove local LaunchAgent {plist}"),
                format!("remove managed wrapper {wrapper} if it belongs to remote-state"),
                format!("remove managed proxy block from remote ~/{env_rel}"),
                "remove managed proxy_on/proxy_off/proxy_status helpers from remote ~/.bashrc"
                    .into(),
                "leave unrelated shell lines, app configs and other files untouched".into(),
            ];
            Ok(ActionPlan {
                action,
                channel: NetChannel::Proxy,
                alias: alias.to_string(),
                title: "Uninstall proxy forwarding".into(),
                current,
                port: local.port(),
                port_note: None,
                steps,
                warning: Some(
                    "this removes the local wrapper, proxy_on helpers and managed proxy.env content on the remote host; unrelated content is preserved"
                        .into(),
                ),
            })
        }
    }
}

/// Planning does not need to read LaunchAgents; the path is predictable from
/// the configured label prefix and the alias.
fn plist_path_for_plan(settings: &ProxySettings, alias: &str) -> PathBuf {
    proxy::launch_agents_dir().join(format!("{}.{}.plist", settings.label, alias))
}

fn used_local_ports(ctx: &OpContext) -> HashSet<u16> {
    proxy::scan_local_with(&ctx.names, &ctx.settings, &ctx.agents_dir, &ctx.launchctl)
        .into_iter()
        .filter_map(|l| l.forward.map(|f| f.port))
        .collect()
}

// --------------------------------------------------------- remote scripts --

const REMOTE_OPS: &str = r#"#!/bin/sh
# remote-state proxy management script. Dispatches on RS_NET_OP.
LC_ALL=C
export LC_ALL
set -f

op="${RS_NET_OP:-}"
envrel="${RS_PROXY_ENV:-.config/proxy.env}"
case $envrel in
  ''|/*|*..*|*[!A-Za-z0-9._/-]*)
    echo "invalid proxy env path" >&2
    exit 2
    ;;
esac
envfile="$HOME/$envrel"
rcfile="$HOME/.bashrc"
tmp=""
base=""
stage=""
clean_tmp() {
  [ -n "$tmp" ] && rm -f "$tmp"
  [ -n "$base" ] && rm -f "$base"
  [ -n "$stage" ] && rm -f "$stage"
}
trap 'clean_tmp' 0
trap 'clean_tmp; exit 1' HUP INT TERM

listeners() {
  listens=""
  if command -v ss >/dev/null 2>&1; then
    listens=$(ss -ltn 2>/dev/null)
  elif command -v netstat >/dev/null 2>&1; then
    listens=$(netstat -ltn 2>/dev/null)
  fi
  [ -n "$listens" ] || return 0
  printf '%s\n' "$listens" | awk '
    {
      for (i = 1; i <= NF; i++) {
        a = $i
        if (a ~ /:[0-9]+$/) {
          sub(/^.*:/, "", a)
          print a
        }
      }
    }' | sort -n -u
}

# Remove only complete managed blocks. An unmatched opener is preserved
# verbatim instead of swallowing every line to EOF (for example after a manual
# or interrupted edit).
drop_blocks() {
  awk '
    function flush_block(   i) {
      for (i = 1; i <= bn; i++) print blk[i]
      bn = 0
    }
    {
      if ($0 ~ /^# >>> remote-state proxy >>>$/) {
        if (skip) flush_block()
        skip = 1; bn = 0; blk[++bn] = $0; endmark = "^# <<< remote-state proxy <<<$"
        next
      }
      if ($0 ~ /^# >>> remote-state proxy helpers >>>$/) {
        if (skip) flush_block()
        skip = 1; bn = 0; blk[++bn] = $0; endmark = "^# <<< remote-state proxy helpers <<<$"
        next
      }
      if ($0 ~ /^# >>> proxy helpers >>>$/) {
        if (skip) flush_block()
        skip = 1; bn = 0; blk[++bn] = $0; endmark = "^# <<< proxy helpers <<<$"
        next
      }
      if (skip) {
        blk[++bn] = $0
        if ($0 ~ endmark) { skip = 0; bn = 0 }
        next
      }
      print
    }
    END { if (skip) flush_block() }
  ' "$1"
}

drop_proxy_assignments() {
  awk '
    /^[[:space:]]*(export[[:space:]]+)?(http_proxy|https_proxy|HTTP_PROXY|HTTPS_PROXY|all_proxy|ALL_PROXY|no_proxy|NO_PROXY)=/ { next }
    { print }
  '
}

# Follow symlinks without replacing them: dotfiles users often symlink
# ~/.bashrc or ~/.config/proxy.env into a repository, and the symlink must
# stay a symlink while edits land atomically on its resolved target.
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

# Trim trailing blank lines so a managed block can be appended with exactly
# one separator blank line. Running configure repeatedly is then byte-for-byte
# idempotent instead of accumulating blank lines before the block.
strip_trailing_blanks() {
  awk '
    { line[NR] = $0 }
    END {
      n = NR
      while (n > 0 && line[n] ~ /^[[:space:]]*$/) n--
      for (i = 1; i <= n; i++) print line[i]
    }
  '
}

rc_base_with_separator() {
  awk '
    { line[NR] = $0 }
    END {
      n = NR
      while (n > 0 && line[n] ~ /^[[:space:]]*$/) n--
      for (i = 1; i <= n; i++) print line[i]
      if (n > 0) print ""
    }
  '
}

# Only touch the rc file when it actually contains one of our managed blocks.
has_managed_rc_block() {
  grep -Eq '^# >>> (remote-state proxy|remote-state proxy helpers|proxy helpers) >>>$' "$1" 2>/dev/null
}

# Atomically replace the resolved target, keeping its permissions, with one
# backup (<target>.rs-backup) of the first pre-change content. A no-op write
# leaves the file (and its mtime) untouched.
install_rc_file() {
  __src=$1
  __target=$(resolve_target "$rcfile")
  if [ -f "$__target" ] && cmp -s "$__src" "$__target" 2>/dev/null; then
    rm -f "$__src"
    return 0
  fi
  __mode=""
  if [ -f "$__target" ]; then
    __mode=$(file_mode "$__target")
    __bak="${__target}.rs-backup"
    if [ ! -e "$__bak" ]; then
      __baktmp="${__bak}.tmp.$$"
      if ! cp -p "$__target" "$__baktmp" 2>/dev/null && ! cp "$__target" "$__baktmp" 2>/dev/null; then
        rm -f "$__src" "$__baktmp"
        echo "cannot back up $rcfile" >&2
        return 1
      fi
      [ -n "$__mode" ] && chmod "$__mode" "$__baktmp" 2>/dev/null
      if ! mv -f "$__baktmp" "$__bak" 2>/dev/null; then
        rm -f "$__src" "$__baktmp"
        echo "cannot back up $rcfile" >&2
        return 1
      fi
    fi
  fi
  [ -n "$__mode" ] && chmod "$__mode" "$__src" 2>/dev/null
  if ! mv -f "$__src" "$__target" 2>/dev/null; then
    rm -f "$__src"
    echo "cannot replace $rcfile" >&2
    return 1
  fi
}

# Atomically replace the resolved proxy env target with mode 600. A no-op
# write keeps the file and its mtime, but still enforces the 600 mode. The
# caller's symlink (if any) is never replaced or removed.
install_env_file() {
  __src=$1
  __target=$2
  if [ -f "$__target" ] && cmp -s "$__src" "$__target" 2>/dev/null; then
    rm -f "$__src"
    if ! chmod 600 "$__target" 2>/dev/null; then
      echo "cannot set mode on $envfile" >&2
      return 1
    fi
    return 0
  fi
  if ! chmod 600 "$__src" 2>/dev/null; then
    rm -f "$__src"
    echo "cannot set mode on $envfile" >&2
    return 1
  fi
  if ! mv -f "$__src" "$__target" 2>/dev/null; then
    rm -f "$__src"
    echo "cannot replace $envfile" >&2
    return 1
  fi
}

case $op in
ports)
  listeners | while read -r p; do
    case $p in ''|*[!0-9]*) continue ;; esac
    [ "$p" -ge 1 ] && [ "$p" -le 65535 ] && printf 'P\t%s\n' "$p"
  done
  printf 'D\tports\n'
  ;;
configure)
  port="${RS_PROXY_PORT:-}"
  case $port in ''|*[!0-9]*) echo "invalid proxy port" >&2; exit 2 ;; esac
  [ "$port" -ge 1024 ] && [ "$port" -le 65535 ] || {
    echo "invalid proxy port" >&2
    exit 2
  }
  env_target=$(resolve_target "$envfile")
  envdir=$(dirname "$env_target")
  mkdir -p "$envdir" 2>/dev/null || {
    echo "cannot create $envdir" >&2
    exit 1
  }
  base="${env_target}.rs-base.$$"
  if [ -f "$env_target" ]; then
    stage="${env_target}.rs-stage.$$"
    if ! drop_blocks "$env_target" > "$stage" 2>/dev/null; then
      echo "cannot read $envfile" >&2
      exit 1
    fi
    if ! drop_proxy_assignments < "$stage" > "$base" 2>/dev/null; then
      echo "cannot prepare $envfile" >&2
      exit 1
    fi
    rm -f "$stage"
    stage=""
  else
    : > "$base" 2>/dev/null || {
      echo "cannot prepare $envfile" >&2
      exit 1
    }
  fi
  tmp="${env_target}.rs-tmp.$$"
  {
    cat "$base" || exit 1
    cat <<EOF
# >>> remote-state proxy >>>
export http_proxy="http://127.0.0.1:$port"
export https_proxy="\$http_proxy"
export HTTP_PROXY="\$http_proxy"
export HTTPS_PROXY="\$http_proxy"
export all_proxy="socks5h://127.0.0.1:$port"
export ALL_PROXY="\$all_proxy"
export no_proxy="localhost,127.0.0.1,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,100.64.0.0/10,.local,.localdomain.com"
export NO_PROXY="\$no_proxy"
# <<< remote-state proxy <<<
EOF
  } > "$tmp" 2>/dev/null || {
    echo "cannot write $envfile" >&2
    exit 1
  }
  rm -f "$base"
  base=""
  if ! install_env_file "$tmp" "$env_target"; then
    exit 1
  fi
  tmp=""

  rc_target=$(resolve_target "$rcfile")
  mkdir -p "$(dirname "$rc_target")" 2>/dev/null || {
    echo "cannot create $(dirname "$rc_target")" >&2
    exit 1
  }
  base="${rc_target}.rs-base.$$"
  if [ -f "$rc_target" ]; then
    if has_managed_rc_block "$rc_target"; then
      stage="${rc_target}.rs-stage.$$"
      if ! drop_blocks "$rc_target" > "$stage" 2>/dev/null; then
        echo "cannot read $rcfile" >&2
        exit 1
      fi
      if ! rc_base_with_separator < "$stage" > "$base" 2>/dev/null; then
        echo "cannot prepare $rcfile" >&2
        exit 1
      fi
      rm -f "$stage"
      stage=""
    else
      if ! rc_base_with_separator < "$rc_target" > "$base" 2>/dev/null; then
        echo "cannot prepare $rcfile" >&2
        exit 1
      fi
    fi
  else
    : > "$base" 2>/dev/null || {
      echo "cannot prepare $rcfile" >&2
      exit 1
    }
  fi
  tmp="${rc_target}.rs-tmp.$$"
  {
    cat "$base" || exit 1
    cat <<EOF
# >>> remote-state proxy helpers >>>
proxy_on() {
  if [ -f "\$HOME/$envrel" ]; then
    . "\$HOME/$envrel"
  else
    echo "proxy env not found: \$HOME/$envrel" >&2
    return 1
  fi
}
proxy_off() {
  unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY all_proxy ALL_PROXY no_proxy NO_PROXY
}
proxy_status() {
  echo "http_proxy=\${http_proxy-}"
  echo "https_proxy=\${https_proxy-}"
  echo "HTTP_PROXY=\${HTTP_PROXY-}"
  echo "HTTPS_PROXY=\${HTTPS_PROXY-}"
  echo "all_proxy=\${all_proxy-}"
  echo "ALL_PROXY=\${ALL_PROXY-}"
  echo "no_proxy=\${no_proxy-}"
  echo "NO_PROXY=\${NO_PROXY-}"
}
# <<< remote-state proxy helpers <<<
EOF
  } > "$tmp" 2>/dev/null || {
    echo "cannot write $rcfile" >&2
    exit 1
  }
  rm -f "$base"
  base=""
  if ! install_rc_file "$tmp"; then
    exit 1
  fi
  tmp=""
  printf 'OK\tconfigured\n'
  ;;
clean)
  env_target=$(resolve_target "$envfile")
  if [ -f "$env_target" ]; then
    tmp="${env_target}.rs-tmp.$$"
    stage="${env_target}.rs-stage.$$"
    if ! drop_blocks "$env_target" > "$stage" 2>/dev/null; then
      echo "cannot read $envfile" >&2
      exit 1
    fi
    if ! drop_proxy_assignments < "$stage" > "$tmp" 2>/dev/null; then
      echo "cannot update $envfile" >&2
      exit 1
    fi
    rm -f "$stage"
    stage=""
    has_content=0
    if awk '/^[[:space:]]*#/ { next } /[^[:space:]]/ { found = 1 } END { exit !found }' "$tmp" 2>/dev/null; then
      has_content=1
    fi
    if [ "$has_content" = 1 ] || [ -L "$envfile" ]; then
      # A symlinked dotfiles env keeps both the link and its target; only a
      # regular generated env file is removed when nothing meaningful remains.
      if ! install_env_file "$tmp" "$env_target"; then
        exit 1
      fi
      tmp=""
    else
      rm -f "$tmp" "$env_target"
      tmp=""
    fi
  fi
  rc_target=$(resolve_target "$rcfile")
  if [ -f "$rc_target" ] && has_managed_rc_block "$rc_target"; then
    base="${rc_target}.rs-base.$$"
    tmp="${rc_target}.rs-tmp.$$"
    if ! drop_blocks "$rc_target" > "$base" 2>/dev/null; then
      echo "cannot read $rcfile" >&2
      exit 1
    fi
    if ! strip_trailing_blanks < "$base" > "$tmp" 2>/dev/null; then
      echo "cannot update $rcfile" >&2
      exit 1
    fi
    rm -f "$base"
    base=""
    if ! install_rc_file "$tmp"; then
      exit 1
    fi
    tmp=""
  fi
  printf 'OK\tcleaned\n'
  ;;
*)
  echo "unknown remote proxy operation" >&2
  exit 2
  ;;
esac
"#;

fn remote_cmd(op: &str, env_rel: &str, port: Option<u16>) -> String {
    format!(
        "RS_NET_OP='{}' RS_PROXY_ENV='{}' RS_PROXY_PORT='{}' sh -s",
        op,
        env_rel,
        port.map(|p| p.to_string()).unwrap_or_default()
    )
}

fn remote_op_timeout(opts: &SshOpts) -> Duration {
    Duration::from_secs(opts.probe_timeout.max(12))
}

fn remote_ports(ctx: &OpContext, alias: &str) -> Result<HashSet<u16>, String> {
    if !valid_remote_env(&ctx.settings.remote_env) {
        return Err("invalid remote proxy env path".into());
    }
    let cmd = remote_cmd("ports", &ctx.settings.remote_env, None);
    let out = proxy::run_ssh_script(
        alias,
        &ctx.ssh_opts,
        &cmd,
        REMOTE_OPS,
        remote_op_timeout(&ctx.ssh_opts),
    )
    .map_err(|e| format!("remote port check failed: {e}"))?;
    let mut ports = HashSet::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.first() == Some(&"P") && f.len() >= 2 {
            if let Ok(p) = f[1].trim().parse::<u16>() {
                ports.insert(p);
            }
        }
    }
    Ok(ports)
}

/// Remove this channel's recorded remote tunnel owner, if any. The remote
/// script verifies UID, boot id, /proc start time and sshd process identity
/// before signalling; an unrecognised or mismatched record is left untouched.
fn cleanup_remote_owner(
    ctx: &OpContext,
    alias: &str,
    port: Option<u16>,
) -> Result<OwnerCleanup, String> {
    let script = tunnel_owner::cleanup_script(ctx.channel, alias, port);
    let timeout = Duration::from_secs(ctx.ssh_opts.probe_timeout.max(16));
    let out = proxy::run_ssh_script(alias, &ctx.ssh_opts, "sh -s", &script, timeout)
        .map_err(|e| format!("remote tunnel owner cleanup failed: {e}"))?;
    let cleanup = tunnel_owner::parse_cleanup(&out);
    if cleanup.status == "error" {
        return Err(cleanup
            .detail
            .unwrap_or_else(|| "remote tunnel owner cleanup gave no result".into()));
    }
    Ok(cleanup)
}

/// Poll the listener set briefly after stopping/cleaning our own tunnel. A
/// healthy sshd session usually releases its forwarded port promptly; a
/// stale one may need the recorded owner to be signalled first.
fn wait_remote_port_free(ctx: &OpContext, alias: &str, port: u16, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        match magpie::remote_listen_ports(alias, &ctx.ssh_opts) {
            Ok(ports) if !ports.contains(&port) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
        if started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn owner_cleanup_note(cleanup: &OwnerCleanup) -> String {
    match cleanup.status.as_str() {
        "killed" => format!(
            "stopped recorded remote tunnel owner pid {}",
            cleanup
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".into())
        ),
        "stale_removed" => "removed stale remote tunnel owner record".into(),
        "noowner" => "no recorded remote tunnel owner".into(),
        "alive" => format!(
            "recorded remote tunnel owner pid {} did not exit after TERM",
            cleanup
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".into())
        ),
        other => format!(
            "remote tunnel owner cleanup {other}{}",
            cleanup
                .detail
                .as_deref()
                .map(|d| format!(" ({d})"))
                .unwrap_or_default()
        ),
    }
}

fn remote_configure(ctx: &OpContext, alias: &str, port: u16) -> Result<(), String> {
    if !valid_remote_env(&ctx.settings.remote_env) {
        return Err("invalid remote proxy env path".into());
    }
    let cmd = remote_cmd("configure", &ctx.settings.remote_env, Some(port));
    let out = proxy::run_ssh_script(
        alias,
        &ctx.ssh_opts,
        &cmd,
        REMOTE_OPS,
        remote_op_timeout(&ctx.ssh_opts),
    )
    .map_err(|e| format!("remote proxy configuration failed: {e}"))?;
    if !out.lines().any(|l| l.starts_with("OK\t")) {
        return Err("remote proxy configuration did not confirm success".into());
    }
    Ok(())
}

fn remote_clean(ctx: &OpContext, alias: &str) -> Result<(), String> {
    if !valid_remote_env(&ctx.settings.remote_env) {
        return Err("invalid remote proxy env path".into());
    }
    let cmd = remote_cmd("clean", &ctx.settings.remote_env, None);
    let out = proxy::run_ssh_script(
        alias,
        &ctx.ssh_opts,
        &cmd,
        REMOTE_OPS,
        remote_op_timeout(&ctx.ssh_opts),
    )
    .map_err(|e| format!("remote proxy cleanup failed: {e}"))?;
    if !out.lines().any(|l| l.starts_with("OK\t")) {
        return Err("remote proxy cleanup did not confirm success".into());
    }
    Ok(())
}

// ----------------------------------------------------------- local files --

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn resolve_ssh_program(ssh: &str) -> String {
    if ssh.contains('/') {
        return absolute_path(Path::new(ssh)).display().to_string();
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(ssh);
            if cand.is_file() {
                return cand.display().to_string();
            }
        }
    }
    "/usr/bin/ssh".into()
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | ':' | '@')
        })
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Per-host wrapper installed under `~/.local/bin/ssh-<alias>` (proxy) or
/// `~/.local/bin/ssh-magpie-<alias>` (Magpie). It keeps the process name
/// recognizable and matches the convention used by existing forwarding
/// services. `ssh_program` is the resolved absolute ssh binary.
pub fn render_wrapper_for(channel: NetChannel, alias: &str, ssh_program: &str) -> String {
    format!(
        "#!/bin/sh\nexec -a {} {} \"$@\"\n",
        channel.wrapper_filename(alias),
        shell_quote(ssh_program)
    )
}

#[cfg(test)]
pub fn render_wrapper(alias: &str, ssh_program: &str) -> String {
    render_wrapper_for(NetChannel::Proxy, alias, ssh_program)
}

fn is_managed_wrapper_named(content: &str, filename: &str) -> bool {
    let prefix = format!("exec -a {filename} ");
    let mut lines = content.lines();
    let first = lines.next();
    let second = lines.next();
    lines.next().is_none()
        && first == Some("#!/bin/sh")
        && second.is_some_and(|l| l.starts_with(&prefix) && l.ends_with(" \"$@\""))
}

fn is_managed_wrapper_for(channel: NetChannel, content: &str, alias: &str) -> bool {
    is_managed_wrapper_named(content, &channel.wrapper_filename(alias))
        || channel
            .legacy_wrapper_filename(alias)
            .is_some_and(|legacy| is_managed_wrapper_named(content, &legacy))
}

/// The current wrapper spelling exists and is a managed wrapper file. Used by
/// the reconciler so a deleted or damaged wrapper is repaired even while the
/// already-loaded process keeps running.
fn wrapper_file_ready(channel: NetChannel, alias: &str, wrapper_dir: &Path) -> bool {
    let name = channel.wrapper_filename(alias);
    fs::read_to_string(wrapper_dir.join(&name))
        .ok()
        .is_some_and(|content| is_managed_wrapper_named(&content, &name))
}

#[cfg(test)]
fn is_managed_wrapper(content: &str, alias: &str) -> bool {
    is_managed_wrapper_for(NetChannel::Proxy, content, alias)
}

fn write_wrapper(path: &Path, content: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wrapper");
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{name}.tmp-{}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot set permissions on {}: {e}", tmp.display()))?;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot install {}: {e}", path.display()));
    }
    Ok(())
}

fn ensure_wrapper(ctx: &OpContext, alias: &str) -> Result<PathBuf, String> {
    let program = resolve_ssh_program(&ctx.ssh_opts.ssh);
    let content = render_wrapper_for(ctx.channel, alias, &program);
    let path = wrapper_path(ctx, alias);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "wrapper path {} exists and is not a regular file; move it aside first",
                    path.display()
                ));
            }
            let existing = fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if !is_managed_wrapper_for(ctx.channel, &existing, alias) {
                return Err(format!(
                    "wrapper path {} exists but is not managed by remote-state; move it aside first",
                    path.display()
                ));
            }
            if existing != content {
                write_wrapper(&path, &content)?;
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(|e| {
                        format!("cannot set permissions on {}: {e}", path.display())
                    })?;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => write_wrapper(&path, &content)?,
        Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
    }
    // Remove the pre-rename proxy wrapper once the new channel-named wrapper
    // is in place. Only a file whose exact managed content matches is removed.
    if let Some(legacy) = ctx.channel.legacy_wrapper_filename(alias) {
        let legacy_path = ctx.wrapper_dir.join(&legacy);
        if let Ok(existing) = fs::read_to_string(&legacy_path) {
            if is_managed_wrapper_named(&existing, &legacy) {
                let _ = fs::remove_file(&legacy_path);
            }
        }
    }
    Ok(path)
}

fn remove_managed_wrapper(ctx: &OpContext, alias: &str) -> Result<bool, String> {
    let mut removed = false;
    let mut names = vec![ctx.channel.wrapper_filename(alias)];
    if let Some(legacy) = ctx.channel.legacy_wrapper_filename(alias) {
        names.push(legacy);
    }
    for name in names {
        let path = ctx.wrapper_dir.join(&name);
        match fs::read_to_string(&path) {
            Ok(content) if is_managed_wrapper_named(&content, &name) => {
                fs::remove_file(&path)
                    .map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
                removed = true;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
    }
    Ok(removed)
}

fn log_file_path(base: &Path, stream: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{stream}.log"));
    PathBuf::from(name)
}

fn log_base_for(ctx: &OpContext, alias: &str) -> PathBuf {
    let name = match ctx.channel {
        NetChannel::Proxy => format!("proxy-{}", ctx_label(ctx, alias)),
        NetChannel::Magpie => format!("magpie-{alias}"),
    };
    absolute_path(&ctx.log_dir).join(name)
}

/// Create the private log directory (0700) and pre-create private log files
/// (0600) so launchd appends to files that are never world-readable under a
/// shared /tmp. Fails before writing the plist/wrapper or starting launchd.
fn prepare_logs(ctx: &OpContext, alias: &str) -> Result<(), String> {
    use std::fs::OpenOptions;
    let base = log_base_for(ctx, alias);
    let dir = ctx.log_dir.as_path();
    fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create log directory {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot set permissions on {}: {e}", dir.display()))?;
    }
    for stream in ["out", "err"] {
        let path = log_file_path(&base, stream);
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("cannot create log file {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("cannot set permissions on {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

pub fn render_plist(
    settings: &ProxySettings,
    alias: &str,
    port: u16,
    ssh_program: &str,
    ssh_config: &Path,
    log_dir: &Path,
) -> Result<String, String> {
    let label = validate_alias_and_label(settings, alias)?;
    let log_base = absolute_path(log_dir).join(format!("proxy-{label}"));
    let log_base = log_base.display().to_string();
    render_plist_for(
        NetChannel::Proxy,
        &label,
        &settings.upstream,
        &log_base,
        alias,
        port,
        ssh_program,
        ssh_config,
    )
}

pub fn render_magpie_plist(
    settings: &MagpieSettings,
    alias: &str,
    port: u16,
    ssh_program: &str,
    ssh_config: &Path,
    log_dir: &Path,
) -> Result<String, String> {
    let label = validate_magpie_alias_and_label(settings, alias)?;
    let log_base = absolute_path(log_dir).join(format!("magpie-{alias}"));
    let log_base = log_base.display().to_string();
    render_plist_for(
        NetChannel::Magpie,
        &label,
        &settings.upstream,
        &log_base,
        alias,
        port,
        ssh_program,
        ssh_config,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_plist_for(
    channel: NetChannel,
    label: &str,
    upstream: &str,
    log_base: &str,
    alias: &str,
    port: u16,
    ssh_program: &str,
    ssh_config: &Path,
) -> Result<String, String> {
    let forward = format!("127.0.0.1:{port}:{upstream}");
    let config = absolute_path(ssh_config);
    let config_s = config.display().to_string();
    if !config.is_file() {
        return Err(format!(
            "ssh_config {} is not a readable file; cannot resolve host alias in a LaunchAgent",
            config.display()
        ));
    }
    let args = vec![
        ssh_program.to_string(),
        "-F".into(),
        config_s,
        "-a".into(),
        "-x".into(),
        "-T".into(),
        "-S".into(),
        "none".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
        "-o".into(),
        "TCPKeepAlive=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-R".into(),
        forward,
        alias.to_string(),
        tunnel_owner::owner_command(channel, alias, port),
    ];
    let out_log = format!("{log_base}.out.log");
    let err_log = format!("{log_base}.err.log");
    let home = home_dir().display().to_string();
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    xml.push_str("<plist version=\"1.0\">\n<dict>\n");
    xml.push_str("\t<key>KeepAlive</key>\n\t<true/>\n");
    xml.push_str(&format!(
        "\t<key>Label</key>\n\t<string>{}</string>\n",
        xml_escape(label)
    ));
    xml.push_str("\t<key>ProcessType</key>\n\t<string>Background</string>\n");
    xml.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for a in &args {
        xml.push_str(&format!("\t\t<string>{}</string>\n", xml_escape(a)));
    }
    xml.push_str("\t</array>\n");
    xml.push_str("\t<key>RunAtLoad</key>\n\t<true/>\n");
    xml.push_str("\t<key>ThrottleInterval</key>\n\t<integer>10</integer>\n");
    xml.push_str("\t<key>StandardOutPath</key>\n");
    xml.push_str(&format!("\t<string>{}</string>\n", xml_escape(&out_log)));
    xml.push_str("\t<key>StandardErrorPath</key>\n");
    xml.push_str(&format!("\t<string>{}</string>\n", xml_escape(&err_log)));
    xml.push_str("\t<key>EnvironmentVariables</key>\n\t<dict>\n");
    xml.push_str(&format!(
        "\t\t<key>HOME</key>\n\t\t<string>{}</string>\n",
        xml_escape(&home)
    ));
    xml.push_str("\t\t<key>PATH</key>\n\t\t<string>/usr/bin:/bin:/usr/sbin:/sbin</string>\n");
    xml.push_str("\t</dict>\n");
    xml.push_str("</dict>\n</plist>\n");
    Ok(xml)
}

fn write_plist(path: &Path, xml: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension(format!("plist.tmp-{}", std::process::id()));
    fs::write(&tmp, xml).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot install {}: {e}", path.display()));
    }
    Ok(())
}

fn remove_plist(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

fn uid_string() -> Result<String, String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("cannot determine local uid: {e}"))?;
    if !out.status.success() {
        return Err("cannot determine local uid (id -u failed)".into());
    }
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        return Err("local uid is not numeric".into());
    }
    Ok(uid)
}

fn launchctl_run(ctx: &OpContext, args: &[&str]) -> Result<(), String> {
    let out = Command::new(&ctx.launchctl)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {}: {e}", ctx.launchctl))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    Err(format!(
        "launchctl {} failed{}",
        args.join(" "),
        if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        }
    ))
}

fn launchctl_stop(ctx: &OpContext, label: &str) -> Result<(), String> {
    let uid = uid_string()?;
    let target = format!("gui/{uid}/{label}");
    launchctl_run(ctx, &["disable", &target])?;
    let _ = launchctl_run(ctx, &["bootout", &target]);
    Ok(())
}

fn launchctl_start(ctx: &OpContext, label: &str, plist: &Path) -> Result<(), String> {
    let uid = uid_string()?;
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{label}");
    launchctl_run(ctx, &["enable", &target])?;
    let _ = launchctl_run(ctx, &["bootout", &target]);
    let plist_s = plist.display().to_string();
    match launchctl_run(ctx, &["bootstrap", &domain, &plist_s]) {
        Ok(()) => Ok(()),
        Err(boot_err) => match launchctl_run(ctx, &["kickstart", "-k", &target]) {
            Ok(()) => Ok(()),
            Err(kick_err) => Err(format!(
                "launchctl bootstrap failed ({boot_err}); kickstart fallback failed ({kick_err})"
            )),
        },
    }
}

fn scan_target(ctx: &OpContext, idx: usize) -> LocalService {
    let locals = proxy::scan_local_prefix(
        &ctx.names,
        ctx_label_prefix(ctx),
        &ctx.agents_dir,
        &ctx.launchctl,
    );
    let alias = ctx.names.get(idx).cloned().unwrap_or_default();
    locals
        .get(idx)
        .cloned()
        .unwrap_or_else(|| LocalService::missing(ctx_label(ctx, &alias)))
}

fn wait_local(ctx: &OpContext, idx: usize, want_running: bool, timeout: Duration) -> LocalService {
    let started = Instant::now();
    loop {
        let local = scan_target(ctx, idx);
        let running = local.status == LocalStatus::Running;
        if running == want_running || started.elapsed() >= timeout {
            return local;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_remote_listening(ctx: &OpContext, alias: &str, port: u16, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        match remote_ports(ctx, alias) {
            Ok(ports) => {
                if ports.contains(&port) {
                    return true;
                }
            }
            Err(_) => return false,
        }
        if started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn probe_ok(probe: &RemoteProbe, port: Option<u16>) -> bool {
    probe.ssh_error.is_none()
        && probe.env_present
        && probe.env_port.is_some()
        && port.is_none_or(|p| probe.env_port == Some(p))
        && matches!(probe.reach, Reach::Ok { .. })
}

fn verify_probe(ctx: &OpContext, alias: &str, port: Option<u16>) -> RemoteProbe {
    let mut probe = proxy::probe_remote(alias, &ctx.ssh_opts, &ctx.settings.remote_env, port);
    if probe_ok(&probe, port) || probe.ssh_error.is_some() {
        return probe;
    }
    // A just-started tunnel can take a moment to accept connections. One
    // retry catches that without polling forever.
    std::thread::sleep(Duration::from_millis(700));
    probe = proxy::probe_remote(alias, &ctx.ssh_opts, &ctx.settings.remote_env, port);
    probe
}

fn describe_probe_failure(probe: &RemoteProbe, settings: &ProxySettings) -> String {
    if let Some(err) = &probe.ssh_error {
        return format!("SSH check failed: {err}");
    }
    if !probe.env_present {
        return format!("remote {} is missing", settings.remote_env);
    }
    if probe.env_port.is_none() {
        return format!("remote {} has no loopback proxy port", settings.remote_env);
    }
    match &probe.reach {
        Reach::Ok { .. } => {
            "proxy path returned HTTP 204 but configuration still needs attention".into()
        }
        Reach::Timeout => "proxy check timed out".into(),
        Reach::Failed(d) => format!("proxy check failed: {d}"),
        Reach::Unchecked => "proxy check did not produce a result".into(),
    }
}

fn health_from(
    local: LocalService,
    probe: &RemoteProbe,
    at: &str,
    settings: &ProxySettings,
) -> (Health, Vec<String>) {
    let state = ProxyState {
        local,
        remote: RemoteState {
            last: Some(probe.clone()),
            checked_at: Some(at.to_string()),
            checking: false,
        },
    };
    (state.health(settings), state.warnings(settings))
}

#[allow(clippy::too_many_arguments)]
fn outcome_with_state(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    kind: OpKind,
    message: String,
    local: LocalService,
    probe: Option<RemoteProbe>,
    at: Option<String>,
) -> OpOutcome {
    OpOutcome {
        idx,
        channel: ctx.channel,
        action,
        kind,
        message,
        local: Some(local),
        probe,
        magpie: None,
        checked_at: at,
    }
}

#[allow(clippy::too_many_arguments)]
fn magpie_outcome_with_state(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    kind: OpKind,
    message: String,
    local: LocalService,
    probe: Option<MagpieProbe>,
    at: Option<String>,
) -> OpOutcome {
    OpOutcome {
        idx,
        channel: ctx.channel,
        action,
        kind,
        message,
        local: Some(local),
        probe: None,
        magpie: probe,
        checked_at: at,
    }
}

fn failure_with_local(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    message: impl Into<String>,
    probe: Option<RemoteProbe>,
    at: Option<String>,
) -> OpOutcome {
    let local = scan_target(ctx, idx);
    outcome_with_state(
        ctx,
        idx,
        action,
        OpKind::Fail,
        message.into(),
        local,
        probe,
        at,
    )
}

fn failure_no_rollback(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    message: impl Into<String>,
    note: &str,
) -> OpOutcome {
    failure_with_local(
        ctx,
        idx,
        action,
        format!("{} · no rollback: {note}", message.into()),
        None,
        None,
    )
}

// -------------------------------------------------------------- execution --

pub fn execute(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    initial: Option<&ProxyState>,
) -> OpOutcome {
    let alias = ctx.names.get(idx).cloned().unwrap_or_default();
    if let Err(e) = validate_alias_and_label(&ctx.settings, &alias) {
        return OpOutcome::fail(idx, ctx.channel, action, e);
    }
    match action {
        NetAction::Ensure => execute_ensure(ctx, idx, &alias, initial, false),
        NetAction::Stop => execute_stop(ctx, idx, &alias),
        NetAction::Uninstall => execute_uninstall(ctx, idx, &alias),
    }
}

fn execute_ensure(
    ctx: &OpContext,
    idx: usize,
    alias: &str,
    initial: Option<&ProxyState>,
    force_repair: bool,
) -> OpOutcome {
    let settings = &ctx.settings;
    let initial_health = initial.map(|s| s.health(settings));
    let initial_local = scan_target(ctx, idx);
    let mut old_ports: Vec<u16> = Vec::new();
    if let Some(p) = initial_local.port() {
        old_ports.push(p);
    }
    if let Some(p) = initial
        .and_then(|s| s.remote.last.as_ref())
        .and_then(|p| p.env_port)
    {
        if !old_ports.contains(&p) {
            old_ports.push(p);
        }
    }

    // Already usable: verify only. This preserves a working old tunnel when
    // the local LaunchAgent is stopped and avoids unnecessary file writes.
    // Running services still using the legacy wrapper spelling or the old
    // `ssh -N` plist are upgraded so the process name and K1 owner helper are
    // both current. `force_repair` is used by the reconciler to replace a
    // usable-but-not-durable old tunnel with a managed one.
    let wrapper_ok = has_expected_wrapper_program(&initial_local, alias, &ctx.wrapper_dir);
    let stale_running = initial_local.status == LocalStatus::Running
        && (!wrapper_ok || !initial_local.owner_helper);
    if initial_health == Some(Health::Ok) && !stale_running && !force_repair {
        let local = initial_local;
        let port = local.port().or_else(|| {
            initial
                .and_then(|s| s.remote.last.as_ref())
                .and_then(|p| p.env_port)
        });
        let probe = verify_probe(ctx, alias, port);
        let at = now_hms();
        let (health, warnings) = health_from(local.clone(), &probe, &at, settings);
        let kind = match health {
            Health::Ok => OpKind::Ok,
            Health::Warn => OpKind::Warn,
            _ => OpKind::Fail,
        };
        let message = match kind {
            OpKind::Ok => {
                if local.status == LocalStatus::Running {
                    "proxy_on already usable; verified without changes".into()
                } else {
                    "proxy_on already usable through an existing tunnel; local LaunchAgent left untouched".into()
                }
            }
            OpKind::Warn => format!("proxy_on usable with warning: {}", warnings.join(" · ")),
            OpKind::Fail => format!(
                "proxy_on became unusable: {}",
                describe_probe_failure(&probe, settings)
            ),
        };
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Ensure,
            kind,
            message,
            local,
            Some(probe),
            Some(at),
        );
    }

    let label = expected_label(settings, alias);

    // Stop a currently running local session first. A graceful stop normally
    // makes its sshd child release the remote listener promptly; the K1 owner
    // cleanup below covers the stale-session case that used to hold the port
    // for hours after sleep or a network change.
    if initial_local.status == LocalStatus::Running {
        if let Err(e) = launchctl_stop(ctx, &label) {
            return failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!("cannot stop running {label} before repair: {e}"),
                None,
                None,
            );
        }
        let stopped = wait_local(ctx, idx, false, Duration::from_millis(2200));
        if stopped.status == LocalStatus::Running {
            return failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!("{label} did not stop before repair; retry Ensure"),
                None,
                None,
            );
        }
    }

    // Remove only this host/channel's recorded remote owner after verifying
    // PID, boot id, /proc start time, UID and sshd identity. Unknown listeners
    // are never touched; if one remains, choose_port picks a fresh port.
    let cleanup = match cleanup_remote_owner(ctx, alias, None) {
        Ok(c) => c,
        Err(e) => {
            return failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!("{e} · local service was stopped; retry Ensure"),
                None,
                None,
            );
        }
    };
    let cleanup_note = owner_cleanup_note(&cleanup);
    if cleanup.released() {
        for old in &old_ports {
            let _ = wait_remote_port_free(ctx, alias, *old, Duration::from_millis(2200));
        }
    }

    // Re-scan remote listeners after stopping and owner cleanup. If the old
    // port was released, choose_port reuses it; otherwise it picks a fresh
    // free port and never kills an unrecorded remote process.
    let remote_ports = match remote_ports(ctx, alias) {
        Ok(p) => p,
        Err(e) => return failure_with_local(ctx, idx, NetAction::Ensure, e, None, None),
    };
    let local = scan_target(ctx, idx);
    let used = used_local_ports(ctx);
    let choice = match choose_port(
        settings,
        &local,
        alias,
        &remote_ports,
        &used,
        &ctx.wrapper_dir,
    ) {
        Ok(c) => c,
        Err(e) => return failure_with_local(ctx, idx, NetAction::Ensure, e, None, None),
    };
    let path = local
        .plist
        .clone()
        .unwrap_or_else(|| plist_path(ctx, alias));

    if choice.rewrite_plist || choice.start {
        if let Err(e) = prepare_logs(ctx, alias) {
            return failure_with_local(ctx, idx, NetAction::Ensure, e, None, None);
        }
        let wrapper = match ensure_wrapper(ctx, alias) {
            Ok(w) => w,
            Err(e) => return failure_with_local(ctx, idx, NetAction::Ensure, e, None, None),
        };
        if choice.rewrite_plist {
            let program = wrapper.display().to_string();
            let xml = match render_plist(
                settings,
                alias,
                choice.port,
                &program,
                &ctx.ssh_config,
                &ctx.log_dir,
            ) {
                Ok(x) => x,
                Err(e) => return failure_with_local(ctx, idx, NetAction::Ensure, e, None, None),
            };
            if let Err(e) = write_plist(&path, &xml) {
                return failure_no_rollback(
                    ctx,
                    idx,
                    NetAction::Ensure,
                    e,
                    "the wrapper may already be written; retry Ensure after fixing the error (idempotent)",
                );
            }
        }
    }

    if choice.start {
        if let Err(e) = launchctl_start(ctx, &label, &path) {
            return failure_no_rollback(
                ctx,
                idx,
                NetAction::Ensure,
                e,
                "the wrapper/plist may already be written and launchd may be partially updated; retry Ensure or Uninstall",
            );
        }
        let mut after = wait_local(ctx, idx, true, Duration::from_millis(2000));
        if after.status != LocalStatus::Running {
            // bootstrap can occasionally register the job without starting it;
            // ask launchd once more before reporting failure.
            let uid = match uid_string() {
                Ok(u) => u,
                Err(e) => {
                    return failure_no_rollback(
                        ctx,
                        idx,
                        NetAction::Ensure,
                        e,
                        "the wrapper/plist may already be written; retry Ensure or Uninstall",
                    )
                }
            };
            let target = format!("gui/{uid}/{label}");
            if let Err(e) = launchctl_run(ctx, &["kickstart", "-k", &target]) {
                return failure_no_rollback(
                    ctx,
                    idx,
                    NetAction::Ensure,
                    e,
                    "the wrapper/plist may already be written and launchd may be partially updated; retry Ensure or Uninstall",
                );
            }
            after = wait_local(ctx, idx, true, Duration::from_millis(1800));
        }
        if after.status != LocalStatus::Running {
            let detail = after
                .last_error
                .as_deref()
                .map(|e| format!(" (last launch error: {e})"))
                .unwrap_or_default();
            return failure_no_rollback(
                ctx,
                idx,
                NetAction::Ensure,
                format!("local LaunchAgent {label} did not stay running{detail}"),
                "the wrapper/plist may already be written; retry Ensure or Uninstall",
            );
        }
    }

    if let Err(e) = remote_configure(ctx, alias, choice.port) {
        return failure_with_local(
            ctx,
            idx,
            NetAction::Ensure,
            format!(
                "{e} · no rollback: local LaunchAgent {label} is already configured/started on :{}; remote proxy.env/.bashrc may be unchanged or partially updated; retry Ensure or Uninstall",
                choice.port
            ),
            None,
            None,
        );
    }

    // Give the tunnel a short moment to bind, then run the end-to-end check.
    let _ = wait_remote_listening(ctx, alias, choice.port, Duration::from_millis(2200));
    let probe = verify_probe(ctx, alias, Some(choice.port));
    let at = now_hms();
    let local_after = scan_target(ctx, idx);
    let (health, warnings) = health_from(local_after.clone(), &probe, &at, settings);
    let mut kind = match health {
        Health::Ok => OpKind::Ok,
        Health::Warn => OpKind::Warn,
        _ => OpKind::Fail,
    };
    let mut message = match kind {
        OpKind::Ok => format!("proxy_on usable on :{}", choice.port),
        OpKind::Warn => format!(
            "proxy_on usable on :{} with warning: {}",
            choice.port,
            warnings.join(" · ")
        ),
        OpKind::Fail => {
            let mut msg = describe_probe_failure(&probe, settings);
            if !warnings.is_empty() {
                msg.push_str(" · ");
                msg.push_str(&warnings.join(" · "));
            }
            format!(
                "configuration applied on :{} but verification failed: {msg}",
                choice.port
            )
        }
    };
    if cleanup.status != "noowner" {
        message.push_str(" · ");
        message.push_str(&cleanup_note);
    }

    // A port change must not leave managed harness proxy files pointing at the
    // old port. Synchronise only canonical loopback values that match a known
    // old port, then report unmanaged files still referencing it.
    let old_ports_other: Vec<u16> = old_ports
        .iter()
        .copied()
        .filter(|p| *p != choice.port)
        .collect();
    if !old_ports_other.is_empty() {
        let sync = crate::harness_proxy::sync_after_port_change(
            alias,
            &ctx.ssh_opts,
            &old_ports_other,
            choice.port,
            &settings.remote_env,
        );
        if !sync.updated.is_empty() {
            message.push_str(&format!(
                " · synced harness proxy: {}",
                sync.updated.join(", ")
            ));
        }
        if !sync.failed.is_empty() {
            message.push_str(&format!(
                " · harness proxy sync failed: {}",
                sync.failed.join(", ")
            ));
            if kind == OpKind::Ok {
                kind = OpKind::Warn;
            }
        }
        let refs =
            crate::harness_proxy::stale_proxy_config_refs(alias, &ctx.ssh_opts, &old_ports_other);
        let old_desc = old_ports_other
            .iter()
            .map(|p| format!(":{p}"))
            .collect::<Vec<_>>()
            .join("/");
        if !refs.is_empty() {
            message.push_str(&format!(
                " · port changed from {old_desc}; configs still reference old port: {} (refresh or reconnect them; Orca profiles and already-running sessions are not rewritten automatically)",
                refs.join(", ")
            ));
            if kind == OpKind::Ok {
                kind = OpKind::Warn;
            }
        } else {
            message.push_str(&format!(
                " · port changed from {old_desc}; already-running sessions and Orca profiles using the old port need refresh/reconnect"
            ));
        }
    }

    outcome_with_state(
        ctx,
        idx,
        NetAction::Ensure,
        kind,
        message,
        local_after,
        Some(probe),
        Some(at),
    )
}

fn execute_stop(ctx: &OpContext, idx: usize, alias: &str) -> OpOutcome {
    let settings = &ctx.settings;
    let local = scan_target(ctx, idx);
    if local.status == LocalStatus::Missing {
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Stop,
            OpKind::Fail,
            format!("no installed forwarding service for {alias}"),
            local,
            None,
            None,
        );
    }
    let label = expected_label(settings, alias);
    if let Err(e) = launchctl_stop(ctx, &label) {
        return failure_with_local(ctx, idx, NetAction::Stop, e, None, None);
    }
    let local_after = wait_local(ctx, idx, false, Duration::from_millis(2000));
    if local_after.status == LocalStatus::Running {
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Stop,
            OpKind::Fail,
            format!("launchctl stop did not stop {label}"),
            local_after,
            None,
            None,
        );
    }
    let cleanup = match cleanup_remote_owner(ctx, alias, None) {
        Ok(c) => c,
        Err(e) => {
            return outcome_with_state(
                ctx,
                idx,
                NetAction::Stop,
                OpKind::Fail,
                format!("stopped {label}, but {e}; retry Stop/Ensure"),
                local_after,
                None,
                None,
            );
        }
    };
    let cleanup_note = owner_cleanup_note(&cleanup);
    let port = local_after.port().or_else(|| local.port());
    let probe = verify_probe(ctx, alias, port);
    let at = now_hms();
    let (health, _warnings) = health_from(local_after.clone(), &probe, &at, settings);
    let (kind, message) = if health == Health::Ok {
        (
            OpKind::Warn,
            format!(
                "stopped local service {label}, but an existing tunnel still makes proxy_on usable on :{}",
                port.unwrap_or_default()
            ),
        )
    } else {
        (
            OpKind::Ok,
            format!("stopped {label}; plist and remote proxy config kept for resume"),
        )
    };
    let message = if cleanup.status == "noowner" {
        message
    } else {
        format!("{message} · {cleanup_note}")
    };
    outcome_with_state(
        ctx,
        idx,
        NetAction::Stop,
        kind,
        message,
        local_after,
        Some(probe),
        Some(at),
    )
}

fn execute_uninstall(ctx: &OpContext, idx: usize, alias: &str) -> OpOutcome {
    let settings = &ctx.settings;
    let local = scan_target(ctx, idx);
    if local.status == LocalStatus::Missing {
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Uninstall,
            OpKind::Fail,
            format!("no installed forwarding service for {alias}"),
            local,
            None,
            None,
        );
    }
    let label = expected_label(settings, alias);
    if let Err(e) = launchctl_stop(ctx, &label) {
        return failure_with_local(
            ctx,
            idx,
            NetAction::Uninstall,
            format!("{e} · no files were removed; retry Uninstall"),
            None,
            None,
        );
    }
    let after_stop = wait_local(ctx, idx, false, Duration::from_millis(2000));
    if after_stop.status == LocalStatus::Running {
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Uninstall,
            OpKind::Fail,
            format!("launchctl stop did not stop {label} · no files were removed; retry Uninstall"),
            after_stop,
            None,
            None,
        );
    }
    // Release our recorded remote listener before cleaning remote config.
    // If this fails, keep the local plist so uninstall can be retried.
    if let Err(e) = cleanup_remote_owner(ctx, alias, None) {
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Uninstall,
            OpKind::Fail,
            format!("local service stopped, but {e}; LaunchAgent kept for retry"),
            after_stop,
            None,
            None,
        );
    }
    // Clean remote config before deleting the plist: if SSH fails, the local
    // plist remains so the user can retry uninstall.
    if let Err(e) = remote_clean(ctx, alias) {
        return outcome_with_state(
            ctx,
            idx,
            NetAction::Uninstall,
            OpKind::Fail,
            format!("local service stopped, but {e}; LaunchAgent kept for retry"),
            after_stop,
            None,
            None,
        );
    }
    let mut paths = Vec::new();
    if let Some(p) = local.plist.clone() {
        paths.push(p);
    }
    let expected = plist_path(ctx, alias);
    if !paths.iter().any(|p| p == &expected) {
        paths.push(expected);
    }
    for p in paths {
        if let Err(e) = remove_plist(&p) {
            return failure_with_local(
                ctx,
                idx,
                NetAction::Uninstall,
                format!("remote config was cleaned, but {e}"),
                None,
                None,
            );
        }
    }
    if let Err(e) = remove_managed_wrapper(ctx, alias) {
        return failure_with_local(
            ctx,
            idx,
            NetAction::Uninstall,
            format!("remote config and plist were cleaned, but {e}"),
            None,
            None,
        );
    }
    let local_after = scan_target(ctx, idx);
    let kind = if local_after.status == LocalStatus::Missing {
        OpKind::Ok
    } else {
        OpKind::Fail
    };
    let message = if kind == OpKind::Ok {
        format!(
            "uninstalled {label} and removed managed remote proxy config (plist, wrapper, proxy.env block, shell helpers)"
        )
    } else {
        format!(
            "LaunchAgent file was removed but scan still reports {}",
            service_word(local_after.status)
        )
    };
    outcome_with_state(
        ctx,
        idx,
        NetAction::Uninstall,
        kind,
        message,
        local_after,
        None,
        None,
    )
}

// ------------------------------------------------------- magpie channel ops --

fn magpie_current_summary(local: &LocalService, health: Health) -> String {
    format!(
        "{} · magpie {} ({})",
        service_word(local.status),
        health.glyph(),
        health.as_str()
    )
}

fn magpie_valid_forward<'a>(
    settings: &MagpieSettings,
    local: &'a LocalService,
    alias: &str,
    wrapper_dir: &Path,
) -> Option<&'a proxy::Forward> {
    let label = expected_magpie_label(settings, alias);
    let plist_ok = local.plist.is_some()
        && local.parse_error.is_none()
        && local.label == label
        && local.owner_helper
        && has_expected_wrapper_program_for(NetChannel::Magpie, local, alias, wrapper_dir);
    local
        .forward
        .as_ref()
        .filter(|f| plist_ok && f.upstream == settings.upstream && is_loopback(&f.bind))
}

pub fn plan_magpie_action(
    action: NetAction,
    alias: &str,
    local: &LocalService,
    state: Option<&MagpieState>,
    settings: &MagpieSettings,
    wrapper_dir: &Path,
) -> Result<ActionPlan, String> {
    let label = validate_magpie_alias_and_label(settings, alias)?;
    let health = state
        .map(|s| s.health(settings, alias))
        .unwrap_or(Health::Missing);
    let current = magpie_current_summary(local, health);
    let plist = tilde_path(&plist_path_for_label(
        &proxy::launch_agents_dir(),
        &settings.label,
        alias,
    ));
    let desired = settings.port_for(alias);
    let tunnel_works = state
        .and_then(|s| s.remote.last.as_ref())
        .is_some_and(|p| p.tunnel_reachable());
    let running_without_wrapper = local.status == LocalStatus::Running
        && (!has_expected_wrapper_program_for(NetChannel::Magpie, local, alias, wrapper_dir)
            || !local.owner_helper);
    let wrapper = tilde_path(&wrapper_dir.join(NetChannel::Magpie.wrapper_filename(alias)));

    match action {
        NetAction::Ensure => {
            if tunnel_works && !running_without_wrapper {
                let port = local.port().or_else(|| {
                    state
                        .and_then(|s| s.remote.last.as_ref())
                        .filter(|p| p.tunnel_reachable())
                        .and_then(|p| p.listeners.first().map(|l| l.port))
                });
                let mut steps = vec!["re-run the end-to-end Magpie tunnel check".to_string()];
                if local.status == LocalStatus::Running {
                    steps.insert(
                        0,
                        "tunnel is running and reachable; no files are changed".into(),
                    );
                } else {
                    steps.insert(
                        0,
                        "tunnel is reachable through an existing process; leave the local LaunchAgent unchanged".into(),
                    );
                }
                steps.push(
                    "report remote Magpie running/provider readiness without changing remote files"
                        .into(),
                );
                return Ok(ActionPlan {
                    action,
                    channel: NetChannel::Magpie,
                    alias: alias.to_string(),
                    title: "Verify Magpie tunnel".into(),
                    current,
                    port,
                    port_note: Some("unchanged".into()),
                    steps,
                    warning: None,
                });
            }

            let valid = magpie_valid_forward(settings, local, alias, wrapper_dir);
            let (rewrite_plist, start, port, note) = match (valid, local.status) {
                (Some(f), LocalStatus::Running) if f.port == desired => (
                    false,
                    true,
                    desired,
                    format!("restart service on configured port :{desired}"),
                ),
                (Some(f), LocalStatus::Stopped) if f.port == desired => (
                    false,
                    true,
                    desired,
                    format!("reuse configured port :{desired}"),
                ),
                (Some(f), _) => (
                    true,
                    true,
                    desired,
                    format!(
                        "change port from :{} to configured :{desired} (fixed; no automatic port)",
                        f.port
                    ),
                ),
                (None, LocalStatus::Missing) => {
                    (true, true, desired, format!("assign fixed port :{desired}"))
                }
                (None, LocalStatus::Stopped) => (
                    true,
                    true,
                    desired,
                    format!("rewrite LaunchAgent on fixed port :{desired}"),
                ),
                (None, LocalStatus::Running) => (
                    true,
                    true,
                    desired,
                    format!("rewrite LaunchAgent and restart on fixed port :{desired}"),
                ),
            };

            let mut steps = Vec::new();
            if local.status == LocalStatus::Running {
                steps.push(format!(
                    "stop {label} so the old local session releases the fixed remote listener"
                ));
            }
            if local.status != LocalStatus::Missing {
                steps.push(
                    "clean this host/channel's recorded remote tunnel owner if present (verified PID, boot id, /proc start time and UID only)"
                        .into(),
                );
            }
            if rewrite_plist {
                if running_without_wrapper {
                    steps.push(format!("install wrapper {wrapper}"));
                } else {
                    steps.push(format!("write wrapper {wrapper}"));
                }
                steps.push(format!("write local LaunchAgent {plist}"));
            }
            if start {
                match local.status {
                    LocalStatus::Running => steps.push(format!("restart {label} on port :{port}")),
                    _ => steps.push(format!(
                        "enable and start {label} on fixed port :{port} (refuse if an unknown holder remains)"
                    )),
                }
            }
            steps.push(format!(
                "wait for tunnel listener :{port} and check GET /api/hello returns Magpie"
            ));
            steps.push(
                "read remote Magpie status and provider 'mac' (no remote files are changed)".into(),
            );

            let title = match local.status {
                LocalStatus::Missing => "Install and enable Magpie tunnel",
                LocalStatus::Stopped => "Start / repair Magpie tunnel",
                LocalStatus::Running => "Repair Magpie tunnel and verify",
            };
            let mut warnings = Vec::new();
            if local.status == LocalStatus::Running && (rewrite_plist || start) {
                warnings.push(
                    "restarting the LaunchAgent briefly interrupts this host's Magpie tunnel"
                        .to_string(),
                );
            }
            if rewrite_plist {
                if let Some(old) = local.port() {
                    if old != port {
                        warnings.push(format!(
                            "port changes from :{old} to :{port}; update the remote Magpie provider 'mac' to http://127.0.0.1:{port} manually"
                        ));
                    }
                }
            }
            warnings.push(
                "remote Magpie and its provider are never modified by this action; if remote Magpie is not ready the tunnel result is a warning".into(),
            );
            Ok(ActionPlan {
                action,
                channel: NetChannel::Magpie,
                alias: alias.to_string(),
                title: title.into(),
                current,
                port: Some(port),
                port_note: Some(note),
                steps,
                warning: Some(warnings.join(" · ")),
            })
        }
        NetAction::Stop => {
            if local.status == LocalStatus::Missing {
                return Err(format!("no installed Magpie tunnel service for {alias}"));
            }
            let mut steps = vec![
                format!("disable and stop {label} so launchd does not restart it"),
                format!("keep {plist} and {wrapper} for later resume"),
                "leave remote Magpie, its provider 'mac' and remote files untouched".into(),
            ];
            if tunnel_works {
                steps.insert(
                    0,
                    "note: an existing tunnel currently works; stopping the local LaunchAgent may not break it immediately".into(),
                );
            }
            Ok(ActionPlan {
                action,
                channel: NetChannel::Magpie,
                alias: alias.to_string(),
                title: "Stop Magpie tunnel".into(),
                current,
                port: local.port(),
                port_note: None,
                steps,
                warning: Some(
                    "existing remote sshd listeners can linger briefly after the local process exits; remote Magpie/provider stay configured".into(),
                ),
            })
        }
        NetAction::Uninstall => {
            if local.status == LocalStatus::Missing {
                return Err(format!("no installed Magpie tunnel service for {alias}"));
            }
            let steps = vec![
                format!("disable and stop {label}"),
                format!("remove local LaunchAgent {plist}"),
                format!("remove managed wrapper {wrapper} if it belongs to remote-state"),
                "leave remote Magpie, provider 'mac', remote Magpie data and the proxy channel untouched"
                    .into(),
            ];
            Ok(ActionPlan {
                action,
                channel: NetChannel::Magpie,
                alias: alias.to_string(),
                title: "Uninstall Magpie tunnel".into(),
                current,
                port: local.port(),
                port_note: None,
                steps,
                warning: Some(
                    "this removes only the local LaunchAgent plist and managed wrapper; the remote provider may keep pointing at the closed tunnel port".into(),
                ),
            })
        }
    }
}

fn plist_path_for_label(dir: &Path, label_prefix: &str, alias: &str) -> PathBuf {
    dir.join(format!("{label_prefix}.{alias}.plist"))
}

fn health_from_magpie(
    local: LocalService,
    probe: &MagpieProbe,
    at: &str,
    settings: &MagpieSettings,
    alias: &str,
) -> (Health, Vec<String>) {
    let state = MagpieState {
        local,
        remote: MagpieRemoteState {
            last: Some(probe.clone()),
            checked_at: Some(at.to_string()),
            checking: false,
        },
    };
    (
        state.health(settings, alias),
        state.warnings(settings, alias),
    )
}

fn describe_magpie_probe_failure(probe: &MagpieProbe) -> String {
    if let Some(err) = &probe.ssh_error {
        return format!("SSH check failed: {err}");
    }
    match &probe.reach {
        Reach::Ok { .. } => "tunnel is reachable but remote Magpie still needs attention".into(),
        Reach::Timeout => "Magpie tunnel check timed out".into(),
        Reach::Failed(d) => format!("Magpie tunnel check failed: {d}"),
        Reach::Unchecked => "Magpie tunnel check did not produce a result".into(),
    }
}

fn magpie_failure_with_local(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    message: impl Into<String>,
    probe: Option<MagpieProbe>,
    at: Option<String>,
) -> OpOutcome {
    let local = scan_target(ctx, idx);
    magpie_outcome_with_state(
        ctx,
        idx,
        action,
        OpKind::Fail,
        message.into(),
        local,
        probe,
        at,
    )
}

fn wait_magpie_listening(ctx: &OpContext, alias: &str, port: u16, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        match magpie::remote_listen_ports(alias, &ctx.ssh_opts) {
            Ok(ports) => {
                if ports.contains(&port) {
                    return true;
                }
            }
            Err(_) => return false,
        }
        if started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn verify_magpie_probe(ctx: &OpContext, alias: &str, port: u16) -> MagpieProbe {
    let upstream_port = ctx.magpie.upstream_port().unwrap_or(3425);
    let mut probe = magpie::probe_remote(alias, &ctx.ssh_opts, port, upstream_port);
    if probe.tunnel_reachable() || probe.ssh_error.is_some() {
        return probe;
    }
    std::thread::sleep(Duration::from_millis(700));
    probe = magpie::probe_remote(alias, &ctx.ssh_opts, port, upstream_port);
    probe
}

pub fn execute_magpie(
    ctx: &OpContext,
    idx: usize,
    action: NetAction,
    initial: Option<&MagpieState>,
) -> OpOutcome {
    let alias = ctx.names.get(idx).cloned().unwrap_or_default();
    if let Err(e) = validate_magpie_alias_and_label(&ctx.magpie, &alias) {
        return OpOutcome::fail(idx, NetChannel::Magpie, action, e);
    }
    match action {
        NetAction::Ensure => execute_magpie_ensure(ctx, idx, &alias, initial, false),
        NetAction::Stop => execute_magpie_stop(ctx, idx, &alias),
        NetAction::Uninstall => execute_magpie_uninstall(ctx, idx, &alias),
    }
}

fn execute_magpie_ensure(
    ctx: &OpContext,
    idx: usize,
    alias: &str,
    initial: Option<&MagpieState>,
    force_repair: bool,
) -> OpOutcome {
    let settings = &ctx.magpie;
    let desired = settings.port_for(alias);
    let upstream_port = settings.upstream_port().unwrap_or(3425);
    let initial_local = scan_target(ctx, idx);
    let tunnel_works = initial
        .and_then(|s| s.remote.last.as_ref())
        .is_some_and(|p| p.tunnel_reachable());
    let stale_running = initial_local.status == LocalStatus::Running
        && (!has_expected_wrapper_program_for(
            NetChannel::Magpie,
            &initial_local,
            alias,
            &ctx.wrapper_dir,
        ) || !initial_local.owner_helper);

    // Tunnel already reachable and current: verify only. Remote Magpie
    // readiness may still produce a warning, but files and the running service
    // are left alone. Old `ssh -N` plists and the reconciler force path are
    // upgraded to the managed K1 owner helper instead.
    if tunnel_works && !stale_running && !force_repair {
        let local = initial_local;
        let port = local.port().unwrap_or(desired);
        let probe = verify_magpie_probe(ctx, alias, port);
        let at = now_hms();
        let (health, warnings) = health_from_magpie(local.clone(), &probe, &at, settings, alias);
        let kind = match health {
            Health::Ok => OpKind::Ok,
            Health::Warn => OpKind::Warn,
            _ => OpKind::Fail,
        };
        let message = match kind {
            OpKind::Ok => {
                if local.status == LocalStatus::Running {
                    format!("Magpie tunnel already usable on :{port}; verified without changes")
                } else {
                    format!("Magpie tunnel already usable on :{port} through an existing process; local LaunchAgent left untouched")
                }
            }
            OpKind::Warn => format!(
                "Magpie tunnel usable on :{port} with warning: {}",
                warnings.join(" · ")
            ),
            OpKind::Fail => format!(
                "Magpie tunnel became unusable: {}",
                describe_magpie_probe_failure(&probe)
            ),
        };
        return magpie_outcome_with_state(
            ctx,
            idx,
            NetAction::Ensure,
            kind,
            message,
            local,
            Some(probe),
            Some(at),
        );
    }

    let label = ctx_label(ctx, alias);

    // Stop the old local process first so a graceful disconnect can release
    // the fixed remote port; then clean only this channel/alias's recorded
    // owner (verified PID, boot id, /proc start time, UID).
    if initial_local.status == LocalStatus::Running {
        if let Err(e) = launchctl_stop(ctx, &label) {
            return magpie_failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!("cannot stop running {label} before repair: {e}"),
                None,
                None,
            );
        }
        let stopped = wait_local(ctx, idx, false, Duration::from_millis(2200));
        if stopped.status == LocalStatus::Running {
            return magpie_failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!("{label} did not stop before repair; retry Ensure"),
                None,
                None,
            );
        }
    }
    let cleanup = match cleanup_remote_owner(ctx, alias, None) {
        Ok(c) => c,
        Err(e) => {
            return magpie_failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!("{e} · local service was stopped; retry Ensure"),
                None,
                None,
            );
        }
    };
    let cleanup_note = owner_cleanup_note(&cleanup);
    if cleanup.released() {
        let _ = wait_remote_port_free(ctx, alias, desired, Duration::from_millis(2200));
    }

    // The remote port is fixed because the remote Magpie provider points at
    // it. After cleaning our own recorded owner, a remaining listener is an
    // unknown holder: refuse rather than silently change the port or kill it.
    let remote_ports = match magpie::remote_listen_ports(alias, &ctx.ssh_opts) {
        Ok(p) => p,
        Err(e) => return magpie_failure_with_local(ctx, idx, NetAction::Ensure, e, None, None),
    };
    if remote_ports.contains(&desired) {
        return magpie_failure_with_local(
            ctx,
            idx,
            NetAction::Ensure,
            format!(
                "remote port :{desired} is already in use by an unrecorded process after owner cleanup ({cleanup_note}); remote-state will not choose another port automatically because the remote Magpie provider points at it. Stop the process using it, or set 'magpie port {alias} <port>' and update the remote provider 'mac' to that port"
            ),
            None,
            None,
        );
    }

    let local = scan_target(ctx, idx);
    let valid = magpie_valid_forward(settings, &local, alias, &ctx.wrapper_dir);
    let local_port = valid.map(|f| f.port);
    let rewrite_plist = local_port != Some(desired);
    let path = local
        .plist
        .clone()
        .unwrap_or_else(|| plist_path(ctx, alias));

    if let Err(e) = prepare_logs(ctx, alias) {
        return magpie_failure_with_local(ctx, idx, NetAction::Ensure, e, None, None);
    }
    let wrapper = match ensure_wrapper(ctx, alias) {
        Ok(w) => w,
        Err(e) => return magpie_failure_with_local(ctx, idx, NetAction::Ensure, e, None, None),
    };
    if rewrite_plist {
        let program = wrapper.display().to_string();
        let xml = match render_magpie_plist(
            settings,
            alias,
            desired,
            &program,
            &ctx.ssh_config,
            &ctx.log_dir,
        ) {
            Ok(x) => x,
            Err(e) => {
                return magpie_failure_with_local(
                    ctx,
                    idx,
                    NetAction::Ensure,
                    format!(
                        "{e} · no rollback: the wrapper may already be written; retry Ensure after fixing the error"
                    ),
                    None,
                    None,
                )
            }
        };
        if let Err(e) = write_plist(&path, &xml) {
            return magpie_failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!(
                    "{e} · no rollback: the wrapper may already be written; retry Ensure after fixing the error"
                ),
                None,
                None,
            );
        }
    }

    if let Err(e) = launchctl_start(ctx, &label, &path) {
        return magpie_failure_with_local(
            ctx,
            idx,
            NetAction::Ensure,
            format!(
                "{e} · no rollback: the wrapper/plist may already be written and launchd may be partially updated; retry Ensure or Uninstall"
            ),
            None,
            None,
        );
    }
    let mut after = wait_local(ctx, idx, true, Duration::from_millis(2000));
    if after.status != LocalStatus::Running {
        let uid = match uid_string() {
            Ok(u) => u,
            Err(e) => {
                return magpie_failure_with_local(
                    ctx,
                    idx,
                    NetAction::Ensure,
                    format!(
                        "{e} · no rollback: the wrapper/plist may already be written; retry Ensure or Uninstall"
                    ),
                    None,
                    None,
                )
            }
        };
        let target = format!("gui/{uid}/{label}");
        if let Err(e) = launchctl_run(ctx, &["kickstart", "-k", &target]) {
            return magpie_failure_with_local(
                ctx,
                idx,
                NetAction::Ensure,
                format!(
                    "{e} · no rollback: the wrapper/plist may already be written and launchd may be partially updated; retry Ensure or Uninstall"
                ),
                None,
                None,
            );
        }
        after = wait_local(ctx, idx, true, Duration::from_millis(1800));
    }
    if after.status != LocalStatus::Running {
        let detail = after
            .last_error
            .as_deref()
            .map(|e| format!(" (last launch error: {e})"))
            .unwrap_or_default();
        return magpie_failure_with_local(
            ctx,
            idx,
            NetAction::Ensure,
            format!(
                "local LaunchAgent {label} did not stay running{detail} · no rollback: the wrapper/plist may already be written; retry Ensure or Uninstall"
            ),
            None,
            None,
        );
    }

    let _ = wait_magpie_listening(ctx, alias, desired, Duration::from_millis(2200));
    let probe = magpie::probe_remote(alias, &ctx.ssh_opts, desired, upstream_port);
    let probe = if probe.tunnel_reachable() || probe.ssh_error.is_some() {
        probe
    } else {
        std::thread::sleep(Duration::from_millis(700));
        magpie::probe_remote(alias, &ctx.ssh_opts, desired, upstream_port)
    };
    let at = now_hms();
    let local_after = scan_target(ctx, idx);
    let (health, warnings) = health_from_magpie(local_after.clone(), &probe, &at, settings, alias);
    let kind = match health {
        Health::Ok => OpKind::Ok,
        Health::Warn => OpKind::Warn,
        _ => OpKind::Fail,
    };
    let mut message = match kind {
        OpKind::Ok => format!(
            "Magpie tunnel usable on :{desired}; remote Magpie running and provider '{}' points to tunnel",
            magpie::REMOTE_PROVIDER
        ),
        OpKind::Warn => format!(
            "Magpie tunnel usable on :{desired} with warning: {}",
            warnings.join(" · ")
        ),
        OpKind::Fail => {
            let mut msg = describe_magpie_probe_failure(&probe);
            if !warnings.is_empty() {
                msg.push_str(" · ");
                msg.push_str(&warnings.join(" · "));
            }
            format!(
                "configuration applied on :{desired} but verification failed: {msg}"
            )
        }
    };
    if cleanup.status != "noowner" {
        message.push_str(" · ");
        message.push_str(&cleanup_note);
    }
    magpie_outcome_with_state(
        ctx,
        idx,
        NetAction::Ensure,
        kind,
        message,
        local_after,
        Some(probe),
        Some(at),
    )
}

fn execute_magpie_stop(ctx: &OpContext, idx: usize, alias: &str) -> OpOutcome {
    let local = scan_target(ctx, idx);
    if local.status == LocalStatus::Missing {
        return magpie_outcome_with_state(
            ctx,
            idx,
            NetAction::Stop,
            OpKind::Fail,
            format!("no installed Magpie tunnel service for {alias}"),
            local,
            None,
            None,
        );
    }
    let label = ctx_label(ctx, alias);
    if let Err(e) = launchctl_stop(ctx, &label) {
        return magpie_failure_with_local(ctx, idx, NetAction::Stop, e, None, None);
    }
    let local_after = wait_local(ctx, idx, false, Duration::from_millis(2000));
    if local_after.status == LocalStatus::Running {
        return magpie_outcome_with_state(
            ctx,
            idx,
            NetAction::Stop,
            OpKind::Fail,
            format!("launchctl stop did not stop {label}"),
            local_after,
            None,
            None,
        );
    }
    let cleanup = match cleanup_remote_owner(ctx, alias, None) {
        Ok(c) => c,
        Err(e) => {
            return magpie_outcome_with_state(
                ctx,
                idx,
                NetAction::Stop,
                OpKind::Fail,
                format!("stopped {label}, but {e}; retry Stop/Ensure"),
                local_after,
                None,
                None,
            );
        }
    };
    let cleanup_note = owner_cleanup_note(&cleanup);
    let port = local_after
        .port()
        .or_else(|| local.port())
        .unwrap_or_else(|| ctx.magpie.port_for(alias));
    let probe = verify_magpie_probe(ctx, alias, port);
    let at = now_hms();
    let (kind, message) = if probe.tunnel_reachable() {
        (
            OpKind::Warn,
            format!(
                "stopped local service {label}, but an existing tunnel still serves :{port}; remote Magpie/provider untouched"
            ),
        )
    } else {
        (
            OpKind::Ok,
            format!("stopped {label}; plist, wrapper and remote Magpie/provider kept for resume"),
        )
    };
    let message = if cleanup.status == "noowner" {
        message
    } else {
        format!("{message} · {cleanup_note}")
    };
    magpie_outcome_with_state(
        ctx,
        idx,
        NetAction::Stop,
        kind,
        message,
        local_after,
        Some(probe),
        Some(at),
    )
}

fn execute_magpie_uninstall(ctx: &OpContext, idx: usize, alias: &str) -> OpOutcome {
    let local = scan_target(ctx, idx);
    if local.status == LocalStatus::Missing {
        return magpie_outcome_with_state(
            ctx,
            idx,
            NetAction::Uninstall,
            OpKind::Fail,
            format!("no installed Magpie tunnel service for {alias}"),
            local,
            None,
            None,
        );
    }
    let label = ctx_label(ctx, alias);
    if let Err(e) = launchctl_stop(ctx, &label) {
        return magpie_failure_with_local(ctx, idx, NetAction::Uninstall, e, None, None);
    }
    let after_stop = wait_local(ctx, idx, false, Duration::from_millis(2000));
    if after_stop.status == LocalStatus::Running {
        return magpie_outcome_with_state(
            ctx,
            idx,
            NetAction::Uninstall,
            OpKind::Fail,
            format!("launchctl stop did not stop {label}"),
            after_stop,
            None,
            None,
        );
    }
    if let Err(e) = cleanup_remote_owner(ctx, alias, None) {
        return magpie_failure_with_local(
            ctx,
            idx,
            NetAction::Uninstall,
            format!("local service stopped, but {e}; LaunchAgent kept for retry"),
            None,
            None,
        );
    }
    let mut paths = Vec::new();
    if let Some(p) = local.plist.clone() {
        paths.push(p);
    }
    let expected = plist_path(ctx, alias);
    if !paths.iter().any(|p| p == &expected) {
        paths.push(expected);
    }
    for p in paths {
        if let Err(e) = remove_plist(&p) {
            return magpie_failure_with_local(
                ctx,
                idx,
                NetAction::Uninstall,
                format!("failed to remove {e}; remote Magpie/provider untouched"),
                None,
                None,
            );
        }
    }
    if let Err(e) = remove_managed_wrapper(ctx, alias) {
        return magpie_failure_with_local(
            ctx,
            idx,
            NetAction::Uninstall,
            format!("plist was removed, but {e}; remote Magpie/provider untouched"),
            None,
            None,
        );
    }
    let local_after = scan_target(ctx, idx);
    let kind = if local_after.status == LocalStatus::Missing {
        OpKind::Ok
    } else {
        OpKind::Fail
    };
    let message = if kind == OpKind::Ok {
        format!(
            "uninstalled {label} (plist and managed wrapper removed); remote Magpie, provider and files untouched"
        )
    } else {
        format!(
            "LaunchAgent file was removed but scan still reports {}",
            service_word(local_after.status)
        )
    };
    magpie_outcome_with_state(
        ctx,
        idx,
        NetAction::Uninstall,
        kind,
        message,
        local_after,
        None,
        None,
    )
}

// ------------------------------------------------------------ reconciler --

/// True when the local proxy LaunchAgent has the current wrapper spelling,
/// the K1 owner helper and a loopback forward to the configured upstream.
pub fn proxy_plist_current(
    local: &LocalService,
    settings: &ProxySettings,
    alias: &str,
    wrapper_dir: &Path,
) -> bool {
    local.plist.is_some()
        && local.parse_error.is_none()
        && local.label == expected_label(settings, alias)
        && local.owner_helper
        && has_expected_wrapper_program(local, alias, wrapper_dir)
        && wrapper_file_ready(NetChannel::Proxy, alias, wrapper_dir)
        && local.forward.as_ref().is_some_and(|f| {
            f.upstream == settings.upstream && is_loopback(&f.bind) && f.port >= 1024
        })
}

pub fn magpie_plist_current(
    local: &LocalService,
    settings: &MagpieSettings,
    alias: &str,
    wrapper_dir: &Path,
) -> bool {
    magpie_valid_forward(settings, local, alias, wrapper_dir).is_some()
        && wrapper_file_ready(NetChannel::Magpie, alias, wrapper_dir)
}

/// Reconciler entry point: same actions as Ensure, but a healthy-looking old
/// tunnel that is not backed by a current running LaunchAgent is repaired
/// instead of accepted as "already usable".
pub fn execute_reconcile(
    ctx: &OpContext,
    idx: usize,
    channel: NetChannel,
    proxy: Option<&ProxyState>,
    magpie: Option<&MagpieState>,
) -> OpOutcome {
    let alias = ctx.names.get(idx).cloned().unwrap_or_default();
    match channel {
        NetChannel::Proxy => {
            if let Err(e) = validate_alias_and_label(&ctx.settings, &alias) {
                return OpOutcome::fail(idx, channel, NetAction::Ensure, e);
            }
            execute_ensure(ctx, idx, &alias, proxy, true)
        }
        NetChannel::Magpie => {
            if let Err(e) = validate_magpie_alias_and_label(&ctx.magpie, &alias) {
                return OpOutcome::fail(idx, channel, NetAction::Ensure, e);
            }
            execute_magpie_ensure(ctx, idx, &alias, magpie, true)
        }
    }
}

// ------------------------------------------------------------------ tests --

#[cfg(test)]
mod tests {
    use super::*;
    use crate::magpie::ProviderCheck;
    use crate::proxy::ForwardState;

    fn ctx_for(dir: &Path, alias: &str) -> OpContext {
        let settings = ProxySettings {
            label: "local.remote-state.proxy".into(),
            upstream: "127.0.0.1:7897".into(),
            port_base: 27890,
            remote_env: ".config/proxy.env".into(),
        };
        let ssh = dir.join("ssh");
        let opts = SshOpts {
            ssh: ssh.display().to_string(),
            connect_timeout: 2,
            probe_timeout: 2,
            debug: false,
            control_path: None,
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        };
        OpContext {
            channel: NetChannel::Proxy,
            settings,
            magpie: MagpieSettings::default(),
            ssh_opts: opts,
            ssh_config: dir.join("ssh_config"),
            names: vec![alias.to_string()],
            agents_dir: dir.join("agents"),
            wrapper_dir: dir.join("bin"),
            log_dir: dir.join("logs"),
            launchctl: dir.join("launchctl").display().to_string(),
        }
    }

    fn make_fake_local(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir.join("agents")).unwrap();
        fs::write(
            dir.join("ssh_config"),
            "Host host-a\n  HostName 192.0.2.1\n",
        )
        .unwrap();
        let log = dir.join("ssh.log");
        let remote_state = dir.join("remote-state");
        let running = dir.join("running");
        // Fake ssh: logs args, reads (and discards) stdin. The management
        // script is identified by RS_NET_OP; probes by RS_PROXY_ENV.
        let ssh = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
input=$(cat)
case "$input" in
  *RS_OWNER_CHANNEL=*) printf 'OWNER\tnoowner\t-\n'; exit 0 ;;
esac
case "$*" in
  *"RS_NET_OP='ports'"*)
    if [ -f "{running}" ]; then
      port=$(cat "{running}")
      printf 'P\t%s\n' "$port"
    fi
    printf 'D\tports\n'
    ;;
  *"RS_NET_OP='configure'"*)
    port=""
    for a in "$@"; do
      case "$a" in
        *"RS_PROXY_PORT='"*) port=${{a#*RS_PROXY_PORT=\'}}; port=${{port%%\'*}} ;;
      esac
    done
    printf '%s\n' "$port" > "{remote_state}"
    printf 'OK\tconfigured\n'
    ;;
  *"RS_NET_OP='clean'"*)
    : > "{remote_state}"
    printf 'OK\tcleaned\n'
    ;;
  *"RS_PROXY_ENV="*)
    port=$(cat "{remote_state}" 2>/dev/null)
    runport=$(cat "{running}" 2>/dev/null)
    if [ -n "$port" ] && [ "$port" = "$runport" ] && [ -f "{running}" ]; then
      printf 'E\t1\t%s\nL\t%s\t127.0.0.1\nC\t%s\t204\t0.010\t0\n' "$port" "$port" "$port"
    elif [ -n "$port" ]; then
      printf 'E\t1\t%s\nC\t%s\t000\t1.0\t7\n' "$port" "$port"
    else
      printf 'E\t0\t-\nC\t-\t000\t0\t-1\n'
    fi
    ;;
  *)
    printf 'H\tfake\tLinux 6.1\t8\t0\t0\t0\t1\n'
    ;;
esac
"#,
            log = log.display(),
            remote_state = remote_state.display(),
            running = running.display()
        );
        let ssh_path = dir.join("ssh");
        fs::write(&ssh_path, ssh).unwrap();
        fs::set_permissions(&ssh_path, fs::Permissions::from_mode(0o755)).unwrap();

        // Fake launchctl: reads/writes a tiny state directory.
        let label = "local.remote-state.proxy.host-a";
        let plist = dir.join("agents").join(format!("{label}.plist"));
        let lc = format!(
            r#"#!/bin/sh
state="{dir}/launchd-state"
mkdir -p "$state"
printf '%s\n' "$*" >> "{dir}/launchctl.log"
cmd="$1"
if [ "$cmd" = "list" ]; then
  printf 'PID\tStatus\tLabel\n'
  for f in "$state"/*.pid; do
    [ -f "$f" ] || continue
    l=$(basename "$f" .pid)
    p=$(cat "$f")
    printf '%s\t0\t%s\n' "$p" "$l"
  done
  exit 0
fi
if [ "$cmd" = "enable" ] || [ "$cmd" = "disable" ]; then
  exit 0
fi
if [ "$cmd" = "bootout" ]; then
  l=$(basename "$2")
  rm -f "$state/$l.pid" "{running}"
  exit 0
fi
if [ "$cmd" = "bootstrap" ]; then
  plist="$3"
  l=$(sed -n 's#.*<key>Label</key><string>\(.*\)</string>.*#\1#p' "$plist" 2>/dev/null | head -n 1)
  fwd=$(sed -n '/<key>ProgramArguments<\/key>/,/<\/array>/p' "$plist" | sed -n 's#.*<string>\(127\.0\.0\.1:[0-9][0-9]*:.*\)</string>.*#\1#p' | head -n 1)
  p=${{fwd#*:}}; p=${{p%%:*}}
  printf '%s\n' "$p" > "{running}"
  printf '4242\n' > "$state/$l.pid"
  exit 0
fi
if [ "$cmd" = "kickstart" ]; then
  t="$3"
  [ -n "$t" ] || t="$4"
  l=$(basename "$t")
  if [ -f "{plist}" ]; then
    fwd=$(sed -n '/<key>ProgramArguments<\/key>/,/<\/array>/p' "{plist}" | sed -n 's#.*<string>\(127\.0\.0\.1:[0-9][0-9]*:.*\)</string>.*#\1#p' | head -n 1)
    p=${{fwd#*:}}; p=${{p%%:*}}
    printf '%s\n' "$p" > "{running}"
  fi
  printf '4242\n' > "$state/$l.pid"
  exit 0
fi
exit 0
"#,
            dir = dir.display(),
            running = running.display(),
            plist = plist.display()
        );
        let lc_path = dir.join("launchctl");
        fs::write(&lc_path, lc).unwrap();
        fs::set_permissions(&lc_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn plan_chooses_existing_or_free_port_and_labels_risk() {
        let dir = std::env::temp_dir().join(format!("rs-ops-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = ctx_for(&dir, "host-a");
        let mut local = LocalService::missing("local.remote-state.proxy.host-a".into());
        let plan = plan_action(
            NetAction::Ensure,
            "host-a",
            &local,
            None,
            &ctx.settings,
            &HashSet::new(),
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert_eq!(plan.port, Some(27890));
        assert!(plan.title.contains("Install"));
        assert!(plan.steps.iter().any(|s| s.contains("remote")));

        // A stopped service whose configured port is occupied gets a fresh port.
        local.status = LocalStatus::Stopped;
        local.label = "local.remote-state.proxy.host-a".into();
        local.plist = Some(dir.join("agents/local.remote-state.proxy.host-a.plist"));
        local.forward =
            Some(crate::proxy::parse_forward("127.0.0.1:27896:127.0.0.1:7897").unwrap());
        local.program = Some(
            ctx.wrapper_dir
                .join("ssh-proxy-host-a")
                .display()
                .to_string(),
        );
        let plan = plan_action(
            NetAction::Ensure,
            "host-a",
            &local,
            None,
            &ctx.settings,
            &HashSet::new(),
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert_eq!(plan.port, Some(27896));
        let mut state = ProxyState::new(local.clone());
        state.remote.last = Some(RemoteProbe {
            ssh_error: None,
            env_present: false,
            env_port: None,
            listeners: vec![crate::proxy::Listener {
                port: 27896,
                addr: "0.0.0.0".into(),
            }],
            reach: Reach::Unchecked,
        });
        let plan = plan_action(
            NetAction::Ensure,
            "host-a",
            &local,
            Some(&state),
            &ctx.settings,
            &HashSet::new(),
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert_eq!(plan.port, Some(27890));
        assert!(plan
            .port_note
            .as_deref()
            .is_some_and(|n| n.contains("occupied")));

        // Stop/uninstall on an uninstalled host are refused.
        local.status = LocalStatus::Missing;
        assert!(plan_action(
            NetAction::Stop,
            "host-a",
            &local,
            None,
            &ctx.settings,
            &HashSet::new(),
            &ctx.wrapper_dir
        )
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_install_configures_and_verifies_then_stop_and_uninstall() {
        let dir = std::env::temp_dir().join(format!("rs-ops-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_local(&dir);
        let ctx = ctx_for(&dir, "host-a");
        let alias = "host-a";
        let outcome = execute(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        let local = outcome.local.as_ref().unwrap();
        assert_eq!(local.status, LocalStatus::Running);
        assert_eq!(local.port(), Some(27890));
        let probe = outcome.probe.as_ref().unwrap();
        assert_eq!(probe.env_port, Some(27890));
        assert!(matches!(probe.reach, Reach::Ok { code: 204, .. }));
        assert!(dir
            .join("agents/local.remote-state.proxy.host-a.plist")
            .is_file());
        let wrapper = dir.join("bin/ssh-proxy-host-a");
        let wrapper_text = fs::read_to_string(&wrapper).unwrap();
        assert_eq!(
            wrapper_text,
            format!(
                "#!/bin/sh\nexec -a ssh-proxy-host-a {} \"$@\"\n",
                dir.join("ssh").display()
            )
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let xml =
            fs::read_to_string(dir.join("agents/local.remote-state.proxy.host-a.plist")).unwrap();
        assert!(
            xml.contains(&format!("<string>{}</string>", wrapper.display())),
            "{xml}"
        );
        assert!(!xml.contains("<string>/usr/bin/ssh</string>"), "{xml}");
        let log_dir = dir.join("logs");
        assert_eq!(
            fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "LaunchAgent log directory must be private"
        );
        for stream in ["out", "err"] {
            let log = log_dir.join(format!(
                "proxy-local.remote-state.proxy.host-a.{stream}.log"
            ));
            assert!(log.is_file(), "missing {}", log.display());
            assert_eq!(
                fs::metadata(&log).unwrap().permissions().mode() & 0o777,
                0o600,
                "log file must be private"
            );
        }
        assert!(
            xml.contains(&format!(
                "<string>{}/proxy-local.remote-state.proxy.host-a.err.log</string>",
                log_dir.display()
            )),
            "{xml}"
        );
        assert!(!xml.contains("/tmp/remote-state-proxy"), "{xml}");
        assert_eq!(
            fs::read_to_string(dir.join("remote-state")).unwrap().trim(),
            "27890"
        );
        let lc_log = fs::read_to_string(dir.join("launchctl.log")).unwrap();
        assert!(lc_log.contains("enable gui/"), "{lc_log}");
        assert!(lc_log.contains("bootstrap gui/"), "{lc_log}");

        // Stored state is usable, so Ensure on the current state is verify-only.
        let mut state = ProxyState::new(local.clone());
        state.remote.last = Some(probe.clone());
        let plan = plan_action(
            NetAction::Ensure,
            alias,
            local,
            Some(&state),
            &ctx.settings,
            &used_local_ports(&ctx),
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert!(plan
            .steps
            .iter()
            .any(|s| s.contains("no files are changed")));
        let outcome = execute(&ctx, 0, NetAction::Ensure, Some(&state));
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);

        // Stop keeps the plist and makes the path unusable.
        let outcome = execute(&ctx, 0, NetAction::Stop, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        let local = outcome.local.as_ref().unwrap();
        assert_eq!(local.status, LocalStatus::Stopped);
        assert!(dir
            .join("agents/local.remote-state.proxy.host-a.plist")
            .is_file());
        assert_eq!(
            fs::read_to_string(dir.join("remote-state")).unwrap().trim(),
            "27890"
        );
        let lc_log = fs::read_to_string(dir.join("launchctl.log")).unwrap();
        assert!(lc_log.contains("disable gui/"), "{lc_log}");

        // Uninstall removes the plist and the managed remote config.
        let outcome = execute(&ctx, 0, NetAction::Uninstall, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        assert_eq!(outcome.local.as_ref().unwrap().status, LocalStatus::Missing);
        assert!(!dir
            .join("agents/local.remote-state.proxy.host-a.plist")
            .exists());
        assert!(!dir.join("bin/ssh-proxy-host-a").exists());
        assert_eq!(
            fs::read_to_string(dir.join("remote-state")).unwrap().trim(),
            ""
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_upgrades_a_running_direct_ssh_service_to_the_wrapper() {
        let dir = std::env::temp_dir().join(format!("rs-ops-upgrade-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_local(&dir);
        let ctx = ctx_for(&dir, "host-a");
        let outcome = execute(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        let plist = dir.join("agents/local.remote-state.proxy.host-a.plist");
        let wrapper = dir.join("bin/ssh-proxy-host-a");

        // Simulate a service created by the earlier direct-ssh installation.
        let direct = fs::read_to_string(&plist).unwrap().replace(
            &format!("<string>{}</string>", wrapper.display()),
            "<string>/usr/bin/ssh</string>",
        );
        assert!(direct.contains("<string>/usr/bin/ssh</string>"));
        fs::write(&plist, direct).unwrap();
        fs::remove_file(&wrapper).unwrap();
        let mut local = outcome.local.clone().unwrap();
        local.program = Some("/usr/bin/ssh".into());
        let mut state = ProxyState::new(local);
        state.remote.last = outcome.probe.clone();

        let plan = plan_action(
            NetAction::Ensure,
            "host-a",
            &state.local,
            Some(&state),
            &ctx.settings,
            &used_local_ports(&ctx),
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert!(
            plan.steps.iter().any(|s| s.contains("install wrapper")),
            "{:?}",
            plan.steps
        );
        assert!(plan
            .port_note
            .as_deref()
            .is_some_and(|n| n.contains("rewrite")));

        let outcome = execute(&ctx, 0, NetAction::Ensure, Some(&state));
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        let local = outcome.local.as_ref().unwrap();
        assert_eq!(local.status, LocalStatus::Running);
        assert_eq!(
            local.program.as_deref(),
            Some(wrapper.display().to_string().as_str())
        );
        assert!(wrapper.is_file());
        let xml = fs::read_to_string(&plist).unwrap();
        assert!(xml.contains(&format!("<string>{}</string>", wrapper.display())));
        assert!(!xml.contains("<string>/usr/bin/ssh</string>"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_refuses_to_overwrite_an_unmanaged_wrapper() {
        let dir = std::env::temp_dir().join(format!("rs-ops-unmanaged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_local(&dir);
        let ctx = ctx_for(&dir, "host-a");
        fs::create_dir_all(dir.join("bin")).unwrap();
        let wrapper = dir.join("bin/ssh-proxy-host-a");
        fs::write(&wrapper, "#!/bin/sh\necho mine\n").unwrap();

        let outcome = execute(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Fail);
        assert!(
            outcome.message.contains("not managed"),
            "{}",
            outcome.message
        );
        assert_eq!(
            fs::read_to_string(&wrapper).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
        assert!(!dir
            .join("agents/local.remote-state.proxy.host-a.plist")
            .exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_reports_no_rollback_when_remote_configuration_fails_after_start() {
        let dir = std::env::temp_dir().join(format!("rs-ops-partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_local(&dir);
        let ssh_path = dir.join("ssh");
        let ssh = fs::read_to_string(&ssh_path).unwrap();
        fs::write(
            &ssh_path,
            ssh.replace("printf 'OK\\tconfigured\\n'", "exit 1"),
        )
        .unwrap();
        let ctx = ctx_for(&dir, "host-a");
        let outcome = execute(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Fail, "{}", outcome.message);
        assert!(
            outcome.message.contains("no rollback"),
            "{}",
            outcome.message
        );
        assert!(
            outcome.message.contains("local LaunchAgent")
                && outcome.message.contains("retry Ensure or Uninstall"),
            "{}",
            outcome.message
        );
        assert_eq!(
            outcome.local.as_ref().unwrap().status,
            LocalStatus::Running,
            "local service remains running after the partial failure"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_uses_a_fresh_port_when_the_stopped_port_is_still_listened() {
        let dir = std::env::temp_dir().join(format!("rs-ops-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_local(&dir);
        let ctx = ctx_for(&dir, "host-a");
        let local = LocalService {
            status: LocalStatus::Stopped,
            label: "local.remote-state.proxy.host-a".into(),
            plist: Some(dir.join("agents/local.remote-state.proxy.host-a.plist")),
            pid: None,
            program: Some("/usr/bin/ssh".into()),
            forward: Some(crate::proxy::parse_forward("127.0.0.1:27896:127.0.0.1:7897").unwrap()),
            stdout: None,
            stderr: None,
            parse_error: None,
            last_error: None,
            last_exit: None,
            owner_helper: false,
        };
        let probe = RemoteProbe {
            ssh_error: None,
            env_present: true,
            env_port: Some(27896),
            listeners: vec![crate::proxy::Listener {
                port: 27896,
                addr: "127.0.0.1".into(),
            }],
            reach: Reach::Failed("curl exit 56".into()),
        };
        let mut state = ProxyState::new(local);
        state.remote.last = Some(probe);
        let outcome = execute(&ctx, 0, NetAction::Ensure, Some(&state));
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        let local = outcome.local.as_ref().unwrap();
        assert_eq!(local.status, LocalStatus::Running);
        assert_eq!(local.port(), Some(27890));
        assert_eq!(
            fs::read_to_string(dir.join("remote-state")).unwrap().trim(),
            "27890"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_leaves_a_working_existing_tunnel_untouched_when_local_is_stopped() {
        let dir = std::env::temp_dir().join(format!("rs-ops-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_local(&dir);
        let ctx = ctx_for(&dir, "host-a");
        let local = LocalService {
            status: LocalStatus::Stopped,
            label: "local.remote-state.proxy.host-a".into(),
            plist: Some(dir.join("agents/local.remote-state.proxy.host-a.plist")),
            pid: None,
            program: Some("/usr/bin/ssh".into()),
            forward: Some(crate::proxy::parse_forward("127.0.0.1:27890:127.0.0.1:7897").unwrap()),
            stdout: None,
            stderr: None,
            parse_error: None,
            last_error: Some("remote port forwarding failed".into()),
            last_exit: None,
            owner_helper: false,
        };
        fs::write(dir.join("remote-state"), "27890\n").unwrap();
        fs::write(dir.join("running"), "27890\n").unwrap();
        let probe = RemoteProbe {
            ssh_error: None,
            env_present: true,
            env_port: Some(27890),
            listeners: vec![crate::proxy::Listener {
                port: 27890,
                addr: "127.0.0.1".into(),
            }],
            reach: Reach::Ok {
                code: 204,
                latency_ms: 5,
            },
        };
        let mut state = ProxyState::new(local);
        state.remote.last = Some(probe);
        assert_eq!(state.health(&ctx.settings), Health::Ok);
        let outcome = execute(&ctx, 0, NetAction::Ensure, Some(&state));
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        assert!(outcome.message.contains("existing tunnel"));
        assert!(!dir
            .join("agents/local.remote-state.proxy.host-a.plist")
            .exists());
        let lc_log = fs::read_to_string(dir.join("launchctl.log")).unwrap_or_default();
        assert!(lc_log.is_empty(), "must not run launchctl: {lc_log}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn run_remote_script(
        home: &Path,
        op: &str,
        port: Option<u16>,
        path: Option<&Path>,
    ) -> (bool, String, String) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("sh");
        cmd.arg("-s")
            .env("HOME", home)
            .env("RS_NET_OP", op)
            .env("RS_PROXY_ENV", ".config/proxy.env")
            .env(
                "RS_PROXY_PORT",
                port.map(|p| p.to_string()).unwrap_or_default(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = path {
            let mut dirs = vec![dir.to_path_buf()];
            if let Some(old) = std::env::var_os("PATH") {
                dirs.extend(std::env::split_paths(&old));
            }
            cmd.env("PATH", std::env::join_paths(dirs).unwrap());
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(REMOTE_OPS.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[test]
    fn remote_script_upgrades_legacy_helpers_and_cleans_only_managed_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rs-ops-script-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(
            home.join(".bashrc"),
            "# user line\nexport PATH=\"$HOME/bin:$PATH\"\n# >>> proxy helpers >>>\nproxy_on() { old; }\n# <<< proxy helpers <<<\nalias ll='ls -l'\n",
        )
        .unwrap();
        fs::write(
            home.join(".config/proxy.env"),
            "# my note\nexport KEEP=1\nexport http_proxy=\"http://127.0.0.1:9999\"\n",
        )
        .unwrap();
        let ss = home.join("bin/ss");
        fs::write(
            &ss,
            "#!/bin/sh\nprintf '%s\\n' 'LISTEN 0 128 127.0.0.1:27890 0.0.0.0:*' 'LISTEN 0 128 [::1]:27891 [::]:*'\n",
        )
        .unwrap();
        fs::set_permissions(&ss, fs::Permissions::from_mode(0o755)).unwrap();

        let (ok, out, err) = run_remote_script(&home, "ports", None, Some(&home.join("bin")));
        assert!(ok, "{err}");
        assert!(out.contains("P\t27890\n"), "{out}");
        assert!(out.contains("P\t27891\n"), "{out}");
        assert!(out.contains("D\tports\n"), "{out}");

        let (ok, out, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "{err}");
        assert!(out.contains("OK\tconfigured"), "{out}");
        let env_text = fs::read_to_string(home.join(".config/proxy.env")).unwrap();
        assert!(env_text.contains("export KEEP=1"), "{env_text}");
        assert!(env_text.contains("# my note"), "{env_text}");
        assert!(
            env_text.contains("export http_proxy=\"http://127.0.0.1:27890\""),
            "{env_text}"
        );
        assert!(!env_text.contains("9999"), "{env_text}");
        assert_eq!(env_text.matches("# >>> remote-state proxy >>>").count(), 1);
        let rc_text = fs::read_to_string(home.join(".bashrc")).unwrap();
        assert!(rc_text.contains("# user line"), "{rc_text}");
        assert!(rc_text.contains("alias ll='ls -l'"), "{rc_text}");
        assert!(!rc_text.contains("# >>> proxy helpers >>>"), "{rc_text}");
        assert!(!rc_text.contains("old;"), "{rc_text}");
        assert_eq!(
            rc_text
                .matches("# >>> remote-state proxy helpers >>>")
                .count(),
            1
        );
        assert!(rc_text.contains("proxy_on() {"), "{rc_text}");

        // Re-running converges on one block and the new port.
        let (ok, _, err) = run_remote_script(&home, "configure", Some(27891), None);
        assert!(ok, "{err}");
        let env_text = fs::read_to_string(home.join(".config/proxy.env")).unwrap();
        assert!(
            env_text.contains("export http_proxy=\"http://127.0.0.1:27891\""),
            "{env_text}"
        );
        assert_eq!(env_text.matches("# >>> remote-state proxy >>>").count(), 1);
        let rc_text = fs::read_to_string(home.join(".bashrc")).unwrap();
        assert_eq!(
            rc_text
                .matches("# >>> remote-state proxy helpers >>>")
                .count(),
            1
        );

        // Clean removes managed blocks but keeps unrelated content.
        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        let env_text = fs::read_to_string(home.join(".config/proxy.env")).unwrap();
        assert!(env_text.contains("export KEEP=1"), "{env_text}");
        assert!(!env_text.contains("remote-state proxy"), "{env_text}");
        assert!(!env_text.contains("http_proxy"), "{env_text}");
        let rc_text = fs::read_to_string(home.join(".bashrc")).unwrap();
        assert!(rc_text.contains("# user line"), "{rc_text}");
        assert!(rc_text.contains("alias ll='ls -l'"), "{rc_text}");
        assert!(!rc_text.contains("proxy_on"), "{rc_text}");
        assert!(!rc_text.contains("remote-state proxy"), "{rc_text}");

        // An env file containing only comments/assignments is removed on clean.
        fs::write(
            home.join(".config/proxy.env"),
            "# only comment\n# >>> remote-state proxy >>>\nexport http_proxy=http://127.0.0.1:1234\n# <<< remote-state proxy <<<\n",
        )
        .unwrap();
        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert!(!home.join(".config/proxy.env").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_bashrc_preserves_symlink_mode_and_keeps_backup() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rs-ops-rc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(home.join("dotfiles")).unwrap();
        let target = home.join("dotfiles/bashrc");
        let original = "# user line\nexport PATH=\"$HOME/bin:$PATH\"\n";
        fs::write(&target, original).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let link = home.join(".bashrc");
        std::os::unix::fs::symlink("dotfiles/bashrc", &link).unwrap();

        let (ok, out, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "out={out} err={err}");
        // The dotfiles symlink stays a symlink pointing at the same target.
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_link(&link).unwrap(),
            std::path::PathBuf::from("dotfiles/bashrc")
        );
        let rc_text = fs::read_to_string(&target).unwrap();
        assert!(rc_text.contains("# user line"), "{rc_text}");
        assert!(rc_text.contains("proxy_on() {"), "{rc_text}");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640,
            "target mode must be preserved"
        );
        let backup = home.join("dotfiles/bashrc.rs-backup");
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // Re-configuring converges without replacing the symlink or
        // overwriting the original backup.
        let (ok, _, err) = run_remote_script(&home, "configure", Some(27891), None);
        assert!(ok, "{err}");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(&target)
                .unwrap()
                .matches("proxy_on() {")
                .count(),
            1
        );
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // Clean edits through the symlink, preserving mode and the backup.
        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let rc_text = fs::read_to_string(&target).unwrap();
        assert!(rc_text.contains("# user line"), "{rc_text}");
        assert!(!rc_text.contains("proxy_on"), "{rc_text}");
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);

        // Clean leaves an unrelated rc file completely untouched (no backup,
        // no rewrite of spacing or permissions).
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        let plain = other.join(".bashrc");
        let plain_text = "# keep\n\n\n\n\nalias ll='ls -l'\n";
        fs::write(&plain, plain_text).unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o600)).unwrap();
        let (ok, _, err) = run_remote_script(&other, "clean", None, None);
        assert!(ok, "{err}");
        assert_eq!(fs::read_to_string(&plain).unwrap(), plain_text);
        assert_eq!(
            fs::metadata(&plain).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!other.join(".bashrc.rs-backup").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_env_preserves_symlink_mode_and_clean_behavior() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rs-ops-env-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(home.join("dotfiles")).unwrap();
        fs::create_dir_all(home.join(".config")).unwrap();
        let target = home.join("dotfiles/proxy.env");
        let original =
            "# dotfiles proxy env\nexport KEEP=1\nexport http_proxy=\"http://127.0.0.1:9999\"\n";
        fs::write(&target, original).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let link = home.join(".config/proxy.env");
        std::os::unix::fs::symlink("../dotfiles/proxy.env", &link).unwrap();

        let (ok, out, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "out={out} err={err}");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_link(&link).unwrap(),
            std::path::PathBuf::from("../dotfiles/proxy.env")
        );
        let env_text = fs::read_to_string(&target).unwrap();
        assert!(env_text.contains("export KEEP=1"), "{env_text}");
        assert!(env_text.contains("127.0.0.1:27890"), "{env_text}");
        assert!(!env_text.contains("9999"), "{env_text}");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600,
            "resolved env target must be mode 600"
        );
        assert!(!home.join(".config/proxy.env.rs-tmp").exists());

        // Reconfigure with the same port is a no-op on content/mtime but still
        // preserves the symlink and mode.
        let first_mtime = fs::metadata(&target).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (ok, _, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), env_text);
        assert_eq!(
            fs::metadata(&target).unwrap().modified().unwrap(),
            first_mtime
        );
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        // Clean preserves the dotfiles symlink and target; user assignments
        // remain and the managed proxy block is removed.
        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let cleaned = fs::read_to_string(&target).unwrap();
        assert!(cleaned.contains("export KEEP=1"), "{cleaned}");
        assert!(!cleaned.contains("remote-state proxy"), "{cleaned}");
        assert!(!cleaned.contains("http_proxy"), "{cleaned}");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // A symlinked env with only comments after cleaning keeps both the
        // symlink and target instead of deleting the dotfiles file.
        fs::write(&target, "# comments only\n").unwrap();
        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "# comments only\n");

        // A regular generated env file is still removed when only comments
        // and managed assignments remain.
        let plain_home = dir.join("plain");
        fs::create_dir_all(plain_home.join(".config")).unwrap();
        let plain = plain_home.join(".config/proxy.env");
        fs::write(
            &plain,
            "# only comment\n# >>> remote-state proxy >>>\nexport http_proxy=http://127.0.0.1:1234\n# <<< remote-state proxy <<<\n",
        )
        .unwrap();
        let (ok, _, err) = run_remote_script(&plain_home, "clean", None, None);
        assert!(ok, "{err}");
        assert!(!plain.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_configure_is_byte_idempotent_and_clean_restores_trailing_spacing() {
        let dir = std::env::temp_dir().join(format!("rs-ops-idem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        let rc = home.join(".bashrc");
        let original = "# user line\n\nalias ll='ls -l'\n\n\n";
        fs::write(&rc, original).unwrap();
        let backup = home.join(".bashrc.rs-backup");

        let (ok, _, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "{err}");
        let first = fs::read_to_string(&rc).unwrap();
        assert!(
            first.starts_with(
                "# user line\n\nalias ll='ls -l'\n\n# >>> remote-state proxy helpers >>>\n"
            ),
            "{first}"
        );
        assert_eq!(
            first
                .matches("# >>> remote-state proxy helpers >>>")
                .count(),
            1
        );
        assert!(
            !first.contains("\n\n\n# >>>"),
            "exactly one separator blank line"
        );
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        let first_meta = fs::metadata(&rc).unwrap();
        let first_mtime = first_meta.modified().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(20));
        let (ok, _, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "{err}");
        assert_eq!(
            fs::read_to_string(&rc).unwrap(),
            first,
            "same config must not change rc"
        );
        assert_eq!(
            fs::metadata(&rc).unwrap().modified().unwrap(),
            first_mtime,
            "identical configure must not rewrite rc"
        );
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);

        // A changed port still replaces the single managed block without
        // accumulating blank lines.
        let (ok, _, err) = run_remote_script(&home, "configure", Some(27891), None);
        assert!(ok, "{err}");
        let second = fs::read_to_string(&rc).unwrap();
        assert_eq!(
            second, first,
            "rc block contains no port; replacing it must stay identical"
        );
        assert_eq!(fs::metadata(&rc).unwrap().modified().unwrap(), first_mtime);

        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert_eq!(
            fs::read_to_string(&rc).unwrap(),
            "# user line\n\nalias ll='ls -l'\n"
        );
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_unmatched_marker_is_preserved_instead_of_truncating_file() {
        let dir = std::env::temp_dir().join(format!("rs-ops-unmatched-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        let rc = home.join(".bashrc");
        let original =
            "# user\nalias keep='yes'\n# >>> remote-state proxy helpers >>>\nstill mine\n";
        fs::write(&rc, original).unwrap();

        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert_eq!(fs::read_to_string(&rc).unwrap(), original);

        // Configure appends its complete block but keeps the malformed user
        // lines; clean removes only the complete block again.
        let (ok, _, err) = run_remote_script(&home, "configure", Some(27890), None);
        assert!(ok, "{err}");
        let configured = fs::read_to_string(&rc).unwrap();
        assert!(configured.contains("still mine"), "{configured}");
        assert!(configured.contains("proxy_on() {"), "{configured}");
        assert_eq!(
            configured
                .matches("# <<< remote-state proxy helpers <<<")
                .count(),
            1
        );
        let (ok, _, err) = run_remote_script(&home, "clean", None, None);
        assert!(ok, "{err}");
        assert_eq!(fs::read_to_string(&rc).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrapper_script_matches_existing_process_name_convention() {
        let text = render_wrapper("host-a", "/usr/bin/ssh");
        assert_eq!(
            text,
            "#!/bin/sh\nexec -a ssh-proxy-host-a /usr/bin/ssh \"$@\"\n"
        );
        assert!(is_managed_wrapper(&text, "host-a"));
        assert!(!is_managed_wrapper(&text, "host-b"));
        assert!(render_wrapper("host-a", "/opt/my ssh/bin/ssh").contains("'/opt/my ssh/bin/ssh'"));
    }

    #[test]
    fn reconcile_current_requires_wrapper_file_owner_helper_and_loopback_forward() {
        let dir = std::env::temp_dir().join(format!("rs-ops-reconcile-cur-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = ProxySettings::default();
        let magpie = MagpieSettings::default();
        let mut local = LocalService::missing(proxy::DEFAULT_LABEL.to_string() + ".host-a");
        local.status = LocalStatus::Running;
        local.plist = Some(dir.join("agent.plist"));
        local.label = format!("{}.host-a", settings.label);
        local.program = Some(dir.join("ssh-proxy-host-a").display().to_string());
        local.forward =
            Some(crate::proxy::parse_forward("127.0.0.1:27890:127.0.0.1:7897").unwrap());
        local.owner_helper = true;
        // No wrapper file yet: a loaded old process is not yet durable.
        assert!(!proxy_plist_current(&local, &settings, "host-a", &dir));
        fs::write(
            dir.join("ssh-proxy-host-a"),
            render_wrapper_for(NetChannel::Proxy, "host-a", "/usr/bin/ssh"),
        )
        .unwrap();
        assert!(proxy_plist_current(&local, &settings, "host-a", &dir));
        local.owner_helper = false;
        assert!(!proxy_plist_current(&local, &settings, "host-a", &dir));

        let mut mlocal = local.clone();
        mlocal.label = format!("{}.host-a", magpie.label);
        mlocal.program = Some(dir.join("ssh-magpie-host-a").display().to_string());
        mlocal.forward =
            Some(crate::proxy::parse_forward("127.0.0.1:34250:127.0.0.1:3425").unwrap());
        mlocal.owner_helper = true;
        assert!(!magpie_plist_current(&mlocal, &magpie, "host-a", &dir));
        fs::write(
            dir.join("ssh-magpie-host-a"),
            "#!/bin/sh\nexec -a ssh-magpie-host-a /usr/bin/ssh \"$@\"\n",
        )
        .unwrap();
        assert!(magpie_plist_current(&mlocal, &magpie, "host-a", &dir));
        mlocal.owner_helper = false;
        assert!(!magpie_plist_current(&mlocal, &magpie, "host-a", &dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_plist_escapes_values_and_uses_absolute_config() {
        let dir = std::env::temp_dir().join(format!("rs-ops-plist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("ssh config");
        fs::write(&cfg, "Host host-a\n").unwrap();
        let settings = ProxySettings::default();
        let wrapper = "/Users/alice/.local/bin/ssh-proxy-host-a";
        let log_dir = dir.join("logs");
        let xml = render_plist(&settings, "host-a", 27890, wrapper, &cfg, &log_dir).unwrap();
        assert!(xml.contains(&format!("<string>{wrapper}</string>")));
        assert!(xml.contains("<key>Label</key>"));
        assert!(xml.contains("local.remote-state.proxy.host-a"));
        assert!(xml.contains("127.0.0.1:27890:127.0.0.1:7897"));
        assert!(xml.contains(&xml_escape(&cfg.display().to_string())));
        assert!(xml.contains(&format!(
            "{}/proxy-local.remote-state.proxy.host-a.err.log",
            log_dir.display()
        )));
        assert!(xml.contains("<string>-R</string>"));
        assert!(xml.contains("<string>host-a</string>"));
        // No PTY (`-T`, not old `-NT`), and the trailing remote command is the
        // K1 owner helper marked for plist-shape detection.
        assert!(xml.contains("<string>-T</string>"));
        assert!(!xml.contains("<string>-NT</string>"));
        assert!(xml.contains("RS_TUNNEL_OWNER=1"));
        assert!(xml.contains("RS_OWNER_CHANNEL=&apos;proxy&apos;"));
        assert!(xml.contains("RS_OWNER_PORT=27890"));
        let _ = fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------- magpie ops --

    fn ctx_for_magpie(dir: &Path, alias: &str) -> OpContext {
        let mut ctx = ctx_for(dir, alias);
        ctx.channel = NetChannel::Magpie;
        ctx.magpie = MagpieSettings {
            label: "local.remote-state.magpie".into(),
            upstream: "127.0.0.1:3425".into(),
            remote_port: 34250,
            ports: std::collections::HashMap::new(),
        };
        ctx
    }

    fn make_fake_magpie_local(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir.join("agents")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(
            dir.join("ssh_config"),
            "Host host-a\n  HostName 192.0.2.1\n",
        )
        .unwrap();
        let log = dir.join("ssh.log");
        let running = dir.join("magpie-running");
        let occupied = dir.join("occupied");
        let ready = dir.join("magpie-ready");
        let provider = dir.join("provider");
        fs::write(&ready, "1").unwrap();
        fs::write(&provider, "ok").unwrap();
        let ssh = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
input=$(cat)
case "$input" in
  *RS_OWNER_CHANNEL=*) printf 'OWNER\tnoowner\t-\n'; exit 0 ;;
esac
case "$*" in
  *"RS_NET_OP="*)
    printf 'UNEXPECTED remote write/management op\n'
    ;;
  *"RS_MAGPIE_PORT="*)
    gport=""
    for a in "$@"; do
      case "$a" in
        *"RS_MAGPIE_PORT='"*) gport=${{a#*RS_MAGPIE_PORT=\'}}; gport=${{gport%%\'*}} ;;
      esac
    done
    rport=$(cat "{running}" 2>/dev/null)
    if [ -n "$rport" ]; then
      printf 'GL\t%s\t127.0.0.1\n' "$rport"
    fi
    if [ -n "$gport" ] && [ "$gport" = "$rport" ]; then
      printf 'GC\t%s\t200\t0.010\t0\t1\n' "$gport"
    else
      printf 'GC\t%s\t000\t0.010\t7\t0\n' "${{gport:--}}"
    fi
    printf 'GB\t1\n'
    if [ -f "{ready}" ]; then
      printf 'GM\t1\t0.1.6776\n'
    else
      printf 'GM\t0\t-\n'
    fi
    prov=$(cat "{provider}" 2>/dev/null)
    case "$prov" in
      ok) printf 'GP\tpoints\t127.0.0.1:%s\n' "$gport" ;;
      none) printf 'GP\tmissing\tmac\n' ;;
      *) printf 'GP\tmismatch\thttp://192.0.2.9:3425/v1\n' ;;
    esac
    ;;
  *"RS_PROXY_ENV="*)
    printf 'E\t0\t-\nC\t-\t000\t0\t-1\n'
    ;;
  *"sh -s"*)
    for p in $(cat "{occupied}" 2>/dev/null) $(cat "{running}" 2>/dev/null); do
      case "$p" in ''|*[!0-9]*) continue ;; esac
      printf 'P\t%s\n' "$p"
    done
    printf 'D\tports\n'
    ;;
  *)
    printf 'H\tfake\tLinux 6.1\t8\t0\t0\t0\t1\n'
    ;;
esac
"#,
            log = log.display(),
            running = running.display(),
            occupied = occupied.display(),
            ready = ready.display(),
            provider = provider.display()
        );
        let ssh_path = dir.join("ssh");
        fs::write(&ssh_path, ssh).unwrap();
        fs::set_permissions(&ssh_path, fs::Permissions::from_mode(0o755)).unwrap();

        let lc = format!(
            r#"#!/bin/sh
state="{dir}/launchd-state"
mkdir -p "$state"
printf '%s\n' "$*" >> "{dir}/launchctl.log"
cmd="$1"
if [ "$cmd" = "list" ]; then
  printf 'PID\tStatus\tLabel\n'
  for f in "$state"/*.pid; do
    [ -f "$f" ] || continue
    l=$(basename "$f" .pid)
    p=$(cat "$f")
    printf '%s\t0\t%s\n' "$p" "$l"
  done
  exit 0
fi
if [ "$cmd" = "enable" ] || [ "$cmd" = "disable" ]; then
  exit 0
fi
if [ "$cmd" = "bootout" ]; then
  l=$(basename "$2")
  rm -f "${{state:?}}/${{l:?}}.pid" "{running}"
  exit 0
fi
if [ "$cmd" = "bootstrap" ]; then
  plist="$3"
  l=$(sed -n 's#.*<key>Label</key><string>\(.*\)</string>.*#\1#p' "$plist" 2>/dev/null | head -n 1)
  fwd=$(sed -n '/<key>ProgramArguments<\/key>/,/<\/array>/p' "$plist" | sed -n 's#.*<string>\(127\.0\.0\.1:[0-9][0-9]*:.*\)</string>.*#\1#p' | head -n 1)
  p=${{fwd#*:}}; p=${{p%%:*}}
  printf '%s\n' "$p" > "{running}"
  printf '4242\n' > "$state/$l.pid"
  exit 0
fi
if [ "$cmd" = "kickstart" ]; then
  t="$3"
  [ -n "$t" ] || t="$4"
  l=$(basename "$t")
  plist="{dir}/agents/$l.plist"
  if [ -f "$plist" ]; then
    fwd=$(sed -n '/<key>ProgramArguments<\/key>/,/<\/array>/p' "$plist" | sed -n 's#.*<string>\(127\.0\.0\.1:[0-9][0-9]*:.*\)</string>.*#\1#p' | head -n 1)
    p=${{fwd#*:}}; p=${{p%%:*}}
    printf '%s\n' "$p" > "{running}"
  fi
  printf '4242\n' > "$state/$l.pid"
  exit 0
fi
exit 0
"#,
            dir = dir.display(),
            running = running.display()
        );
        let lc_path = dir.join("launchctl");
        fs::write(&lc_path, lc).unwrap();
        fs::set_permissions(&lc_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn magpie_state(local: LocalService, probe: Option<MagpieProbe>) -> MagpieState {
        let mut st = MagpieState::new(local);
        st.remote.last = probe;
        st.remote.checked_at = Some("12:00:00".into());
        st
    }

    fn ready_probe(port: u16) -> MagpieProbe {
        MagpieProbe {
            ssh_error: None,
            listeners: vec![proxy::Listener {
                port,
                addr: "127.0.0.1".into(),
            }],
            reach: Reach::Ok {
                code: 200,
                latency_ms: 6,
            },
            installed: true,
            running: true,
            version: Some("0.1.6776".into()),
            provider: ProviderCheck::Points,
        }
    }

    #[test]
    fn magpie_ensure_installs_verifies_then_stop_and_uninstall_without_remote_writes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rs-magpie-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_magpie_local(&dir);
        let ctx = ctx_for_magpie(&dir, "host-a");

        let outcome = execute_magpie(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.channel, NetChannel::Magpie);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        assert!(
            outcome.message.contains("usable on :34250"),
            "{}",
            outcome.message
        );
        let local = outcome.local.as_ref().unwrap();
        assert_eq!(local.status, LocalStatus::Running);
        assert_eq!(local.port(), Some(34250));
        assert!(local
            .program
            .as_deref()
            .unwrap()
            .ends_with("bin/ssh-magpie-host-a"));

        let wrapper = dir.join("bin/ssh-magpie-host-a");
        let wtext = fs::read_to_string(&wrapper).unwrap();
        assert_eq!(
            wtext,
            format!(
                "#!/bin/sh\nexec -a ssh-magpie-host-a {} \"$@\"\n",
                resolve_ssh_program(&ctx.ssh_opts.ssh)
            )
        );
        assert_eq!(
            fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let plist = dir.join("agents/local.remote-state.magpie.host-a.plist");
        let xml = fs::read_to_string(&plist).unwrap();
        assert!(xml.contains("local.remote-state.magpie.host-a"));
        assert!(xml.contains("127.0.0.1:34250:127.0.0.1:3425"));
        assert!(xml.contains(&format!("{}/magpie-host-a.err.log", ctx.log_dir.display())));
        assert_eq!(
            fs::metadata(&ctx.log_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for stream in ["out", "err"] {
            let log = ctx.log_dir.join(format!("magpie-host-a.{stream}.log"));
            assert_eq!(
                fs::metadata(&log).unwrap().permissions().mode() & 0o777,
                0o600,
                "missing or loose log {}",
                log.display()
            );
        }
        assert!(xml.contains(&wrapper.display().to_string()));
        assert!(xml.contains("ssh-magpie-host-a"));

        // No remote write/management operation ran; only reads (port scan and
        // the combined end-to-end probe).
        let ssh_log = fs::read_to_string(dir.join("ssh.log")).unwrap();
        assert!(!ssh_log.contains("RS_NET_OP"), "{ssh_log}");
        assert!(ssh_log.contains("RS_MAGPIE_PORT='34250'"), "{ssh_log}");
        assert!(ssh_log.lines().any(|l| l.ends_with("sh -s")), "{ssh_log}");
        let st = magpie_state(local.clone(), outcome.magpie.clone());
        assert_eq!(st.health(&ctx.magpie, "host-a"), Health::Ok);
        assert_eq!(
            st.forward_state(&ctx.magpie, "host-a"),
            ForwardState::Normal
        );

        // Stop keeps the plist, wrapper and remote configuration.
        let outcome = execute_magpie(&ctx, 0, NetAction::Stop, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        assert_eq!(outcome.local.as_ref().unwrap().status, LocalStatus::Stopped);
        assert!(plist.exists() && wrapper.exists());
        assert!(
            outcome.message.contains("kept for resume"),
            "{}",
            outcome.message
        );

        let outcome = execute_magpie(&ctx, 0, NetAction::Uninstall, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        assert_eq!(outcome.local.as_ref().unwrap().status, LocalStatus::Missing);
        assert!(!plist.exists());
        assert!(!wrapper.exists());
        assert!(
            outcome.message.contains("remote Magpie"),
            "{}",
            outcome.message
        );
        let ssh_log = fs::read_to_string(dir.join("ssh.log")).unwrap();
        assert!(!ssh_log.contains("RS_NET_OP"), "{ssh_log}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn magpie_ensure_warns_when_tunnel_works_but_remote_is_not_ready_and_verify_leaves_it_alone() {
        let dir = std::env::temp_dir().join(format!("rs-magpie-warn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_magpie_local(&dir);
        fs::remove_file(dir.join("magpie-ready")).unwrap();
        fs::write(dir.join("provider"), "none").unwrap();
        let ctx = ctx_for_magpie(&dir, "host-a");

        let outcome = execute_magpie(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Warn, "{}", outcome.message);
        assert!(
            outcome.message.contains("usable on :34250 with warning"),
            "{}",
            outcome.message
        );
        assert!(
            outcome.message.contains("remote magpie is not running"),
            "{}",
            outcome.message
        );
        assert!(
            outcome.message.contains("provider 'mac' is not configured"),
            "{}",
            outcome.message
        );
        let local = outcome.local.clone().unwrap();
        let st = magpie_state(local.clone(), outcome.magpie.clone());
        assert_eq!(st.health(&ctx.magpie, "host-a"), Health::Warn);
        assert_eq!(
            st.forward_state(&ctx.magpie, "host-a"),
            ForwardState::Warning
        );

        // An already reachable tunnel is verified only; no LaunchAgent restart
        // or file rewrite happens even though remote Magpie is not ready.
        let plan = plan_magpie_action(
            NetAction::Ensure,
            "host-a",
            &local,
            Some(&st),
            &ctx.magpie,
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert_eq!(plan.title, "Verify Magpie tunnel");
        assert!(!plan
            .steps
            .iter()
            .any(|s| s.contains("write local LaunchAgent")));
        let mutating = |text: String| -> Vec<String> {
            text.lines()
                .filter(|l| !l.starts_with("list"))
                .map(str::to_string)
                .collect()
        };
        let lc_before = mutating(fs::read_to_string(dir.join("launchctl.log")).unwrap_or_default());
        let outcome = execute_magpie(&ctx, 0, NetAction::Ensure, Some(&st));
        assert_eq!(outcome.kind, OpKind::Warn, "{}", outcome.message);
        let lc_after = mutating(fs::read_to_string(dir.join("launchctl.log")).unwrap_or_default());
        assert_eq!(lc_before, lc_after, "verify-only must not mutate launchd");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn magpie_ensure_refuses_fixed_port_conflict_without_touching_local_files() {
        let dir = std::env::temp_dir().join(format!("rs-magpie-conflict-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_magpie_local(&dir);
        fs::write(dir.join("occupied"), "34250\n").unwrap();
        let ctx = ctx_for_magpie(&dir, "host-a");

        let outcome = execute_magpie(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Fail, "{}", outcome.message);
        assert!(
            outcome.message.contains("already in use"),
            "{}",
            outcome.message
        );
        assert!(
            outcome.message.contains("magpie port host-a"),
            "{}",
            outcome.message
        );
        assert!(
            outcome.message.contains("will not choose another port"),
            "{}",
            outcome.message
        );
        assert!(!dir
            .join("agents/local.remote-state.magpie.host-a.plist")
            .exists());
        assert!(!dir.join("bin/ssh-magpie-host-a").exists());
        assert!(!dir.join("magpie-running").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn magpie_ensure_upgrades_direct_ssh_service_on_its_fixed_port() {
        let dir = std::env::temp_dir().join(format!("rs-magpie-upgrade-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_fake_magpie_local(&dir);
        let ctx = ctx_for_magpie(&dir, "host-a");
        let plist = dir.join("agents/local.remote-state.magpie.host-a.plist");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>local.remote-state.magpie.host-a</string>
<key>ProgramArguments</key><array>
<string>/usr/bin/ssh</string><string>-F</string><string>/dev/null</string>
<string>-R</string><string>127.0.0.1:34250:127.0.0.1:3425</string><string>host-a</string>
</array></dict></plist>
"#;
        fs::write(&plist, xml).unwrap();
        fs::create_dir_all(dir.join("launchd-state")).unwrap();
        fs::write(
            dir.join("launchd-state/local.remote-state.magpie.host-a.pid"),
            "4242\n",
        )
        .unwrap();
        fs::write(dir.join("magpie-running"), "34250\n").unwrap();

        // Plan sees tunnel reachable through the direct ssh service and still
        // chooses to install the wrapper.
        let locals = proxy::scan_local_prefix(
            &ctx.names,
            &ctx.magpie.label,
            &ctx.agents_dir,
            &ctx.launchctl,
        );
        let st = magpie_state(locals[0].clone(), Some(ready_probe(34250)));
        let plan = plan_magpie_action(
            NetAction::Ensure,
            "host-a",
            &locals[0],
            Some(&st),
            &ctx.magpie,
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert!(
            plan.steps.iter().any(|s| s.contains("install wrapper")),
            "{:?}",
            plan.steps
        );
        assert_eq!(plan.port, Some(34250));

        // Execute with no initial state is not a conflict: its own port is
        // recognized as ours, and the plist is rewritten to use the wrapper.
        let outcome = execute_magpie(&ctx, 0, NetAction::Ensure, None);
        assert_eq!(outcome.kind, OpKind::Ok, "{}", outcome.message);
        let wrapper = dir.join("bin/ssh-magpie-host-a");
        assert!(wrapper.exists());
        let rewritten = fs::read_to_string(&plist).unwrap();
        assert!(
            rewritten.contains(&wrapper.display().to_string()),
            "{rewritten}"
        );
        assert!(rewritten.contains("127.0.0.1:34250:127.0.0.1:3425"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn magpie_plan_stop_and_uninstall_keep_remote_untouched() {
        let dir = std::env::temp_dir().join(format!("rs-magpie-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = ctx_for_magpie(&dir, "host-a");
        let mut local = LocalService::missing("local.remote-state.magpie.host-a".into());
        local.status = LocalStatus::Running;
        local.plist = Some(dir.join("agents/local.remote-state.magpie.host-a.plist"));
        local.pid = Some(42);
        local.forward = proxy::parse_forward("127.0.0.1:34250:127.0.0.1:3425");
        let stop = plan_magpie_action(
            NetAction::Stop,
            "host-a",
            &local,
            None,
            &ctx.magpie,
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert_eq!(stop.channel, NetChannel::Magpie);
        assert!(stop.title.contains("Stop Magpie tunnel"));
        assert!(stop.steps.iter().any(|s| s.contains("untouched")));
        let un = plan_magpie_action(
            NetAction::Uninstall,
            "host-a",
            &local,
            None,
            &ctx.magpie,
            &ctx.wrapper_dir,
        )
        .unwrap();
        assert!(
            un.steps
                .iter()
                .any(|s| s.contains("untouched") || s.contains("leave remote Magpie")),
            "{:?}",
            un.steps
        );
        assert!(un.warning.as_deref().unwrap().contains("remote provider"));
        let _ = fs::remove_dir_all(&dir);
    }
}

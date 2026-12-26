use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Wrap,
};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::agent::{AgentProbe, AgentState, GatewayKey};
use crate::agent_ops::{AgentReport, KeyMaterial, SshExec, Step};
use crate::agent_ui::WorkspaceTab;
use crate::cli::{ColorMode, Config};
use crate::local::LocalConfig;
use crate::magpie::{
    LocalGateways, MagpieProbe, MagpieState, ProviderCheck, RemoteState as MagpieRemoteState,
};
use crate::model::{host_visible, DomainState, Host, Roles, View};
use crate::net::NetChannel;
use crate::probe::{Outcome, SshOpts};
use crate::proxy::{Health, LocalService, ProxyCounts, ProxyState, RemoteProbe, RemoteState};
use crate::proxy_ops::{ActionPlan, NetAction, OpContext, OpKind, OpOutcome};
use crate::render::{CardKey, StyledLine, Tone};
use crate::{
    agent, agent_ops, agent_ui, embedded_tui, harness_proxy, hosts, json, keys, magpie, model,
    probe, proxy, proxy_ops, reconcile, render, status,
};

const NEED_STEP_MIB: i64 = 20 * 1024;
const STABLE_CYCLES: u32 = 3;

/// Target contrast between the selected-row fill and the terminal background.
/// A small luminance step is enough to see the row without drowning the
/// green/yellow/red status colours that sit on top of it.
const SELECTION_CONTRAST: f32 = 1.5;

/// Target contrast between the footer hint band and the terminal background.
/// Deliberately quieter than a selected row: it separates persistent chrome
/// from the host content without becoming something the eye keeps returning
/// to.
const FOOTER_CONTRAST: f32 = 1.16;

type Rgb8 = (u8, u8, u8);

fn blend(a: Rgb8, b: Rgb8, t: f32) -> Rgb8 {
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn channel_luminance(c: u8) -> f32 {
    let s = c as f32 / 255.0;
    if s <= 0.039_28 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(c: Rgb8) -> f32 {
    0.2126 * channel_luminance(c.0)
        + 0.7152 * channel_luminance(c.1)
        + 0.0722 * channel_luminance(c.2)
}

fn contrast_ratio(a: Rgb8, b: Rgb8) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Blend the terminal background toward its foreground just enough to reach
/// `target` contrast. A luminance step, not a new hue, so it works on dark and
/// light themes and leaves status colours untouched.
fn contrast_fill_rgb(bg: Rgb8, fg: Rgb8, target: f32, first_step: i32, fallback: f32) -> Rgb8 {
    for step in first_step..=30 {
        let fill = blend(bg, fg, step as f32 / 100.0);
        if contrast_ratio(bg, fill) >= target {
            return fill;
        }
    }
    blend(bg, fg, fallback)
}

/// Selection is the stronger luminance step: enough to mark a row without
/// drowning its status colours.
fn selection_fill_rgb(bg: Rgb8, fg: Rgb8) -> Rgb8 {
    contrast_fill_rgb(bg, fg, SELECTION_CONTRAST, 6, 0.30)
}

/// Footer chrome uses a much quieter step of the same ramp, so the hint/legend
/// band stays distinct from the body without competing with it.
fn footer_fill_rgb(bg: Rgb8, fg: Rgb8) -> Rgb8 {
    contrast_fill_rgb(bg, fg, FOOTER_CONTRAST, 2, 0.08)
}

struct ThemeFills {
    selection: Color,
    footer: Color,
    palette: embedded_tui::TerminalPalette,
}

/// Ask the terminal for its actual foreground/background once at startup and
/// derive both the selected-row fill and the footer band from it. The raw
/// colours are also kept so embedded remote TUIs can answer their own terminal
/// colour queries. If the terminal does not answer (old emulator, restricted
/// TTY), the fills are `None`: selection falls back to underline + marker and
/// the footer keeps the plain terminal background instead of guessing fixed
/// colours.
fn theme_fills() -> Option<ThemeFills> {
    let mut opts = terminal_colorsaurus::QueryOptions::default();
    opts.timeout = Duration::from_millis(400);
    let palette = terminal_colorsaurus::color_palette(opts).ok()?;
    let bg = palette.background.scale_to_8bit();
    let fg = palette.foreground.scale_to_8bit();
    let selection = selection_fill_rgb(bg, fg);
    let footer = footer_fill_rgb(bg, fg);
    let c = |rgb: Rgb8| Color::Rgb(rgb.0, rgb.1, rgb.2);
    Some(ThemeFills {
        selection: c(selection),
        footer: c(footer),
        palette: embedded_tui::TerminalPalette { fg, bg },
    })
}

/// Cap the number of probes in flight so opening the tool does not burst every
/// login node at once, and so one very slow host cannot starve the others.
const MAX_CONCURRENT_PROBES: usize = 6;
/// Spread the first probes of a run over at most this long.
const PROBE_STAGGER_MS: u64 = 120;
const PROBE_STAGGER_CAP_MS: u64 = 1200;
/// After this long without any key or scroll, refresh at 3x the base interval
/// (capped), then snap back to the fast cadence on the next input.
const IDLE_AFTER_SECS: u64 = 90;
const IDLE_INTERVAL_CAP_SECS: u64 = 30;
const OFFLINE_BACKOFF_CAP_SECS: u64 = 300;

/// Create a fresh, private (0700) ControlMaster socket directory under /tmp.
/// The unique name plus exclusive create avoids reusing a stale or
/// attacker-planted path; a failure simply means probes run without a shared
/// master instead of using an unsafe directory.
fn create_control_dir() -> Option<(PathBuf, PathBuf)> {
    // Unix socket paths are capped near 104 bytes; TMPDIR on macOS is far
    // too long for ControlPath=%C, so use /tmp.
    let root = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..32u32 {
        let dir = root.join(format!(
            "rs-{}-{:x}-{:x}",
            std::process::id(),
            nanos,
            attempt
        ));
        let created = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&dir) {
                    Ok(()) => {
                        match std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                        {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                }
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir(&dir)
            }
        };
        match created {
            Ok(()) => return Some((dir.join("%C"), dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                let _ = std::fs::remove_dir_all(&dir);
                return None;
            }
        }
    }
    None
}

pub fn main_entry() -> ! {
    let cfg = match Config::parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", std::env::args().next().unwrap_or_default());
            std::process::exit(2);
        }
    };
    match run(cfg) {
        // 0 = success, 1 = --check found no fit. Runtime and usage errors use
        // 2, so a script can tell "not available" from "the tool failed".
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("remote-state: {e}");
            std::process::exit(2);
        }
    }
}

fn run(mut cfg: Config) -> Result<i32, String> {
    let tty = io::stdout().is_terminal();
    let color_auto = tty
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true);
    let color = match cfg.color {
        ColorMode::Always => true,
        ColorMode::Never => false,
        ColorMode::Auto => color_auto,
    };

    // Watch is the default on a terminal; --once/--json always win. Both
    // stdout (rendering) and stdin (key events) must be a TTY.
    cfg.watch = tty && io::stdin().is_terminal() && !cfg.once && !cfg.json;
    if cfg.watch && !crate::ext::get().watch_allowed(&cfg) {
        cfg.watch = false;
    }

    if cfg.reconcile {
        let names = if cfg.hosts.is_empty() {
            if cfg.reconcile_install || cfg.reconcile_uninstall {
                Vec::new()
            } else {
                model::order_hosts(hosts::discover(&cfg.ssh_config), &cfg.pin)
            }
        } else {
            cfg.hosts.clone()
        };
        let opts = SshOpts {
            ssh: cfg.ssh.clone(),
            connect_timeout: cfg.connect_timeout,
            probe_timeout: cfg.probe_timeout,
            debug: cfg.debug,
            control_path: None,
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        };
        return reconcile::run(&cfg, &opts, &names);
    }

    let names = if cfg.hosts.is_empty() {
        model::order_hosts(hosts::discover(&cfg.ssh_config), &cfg.pin)
    } else {
        cfg.hosts.clone()
    };
    if names.is_empty() {
        return Err(format!(
            "no hosts found in {} and none given on the command line",
            cfg.ssh_config.display()
        ));
    }
    let roles = Roles::load(&cfg.roles_file);
    let width = term_width(&cfg);

    // Watch mode: shared ControlMaster sockets in a private unique directory,
    // cleaned up on exit. If the private directory cannot be created, probes
    // still run without multiplexing.
    let ctrl = if cfg.watch {
        create_control_dir()
    } else {
        None
    };
    // Only collect what the active view renders. JSON always carries all
    // sections, so it asks for everything. The net view only runs its own
    // read-only proxy check instead of the GPU/disk probe.
    let net_view = cfg.view == View::Net && !cfg.check;
    let agent_view = cfg.view == View::Agent && !cfg.check;
    let local_view = net_view || agent_view;
    let want_disk = !local_view
        && !crate::ext::get().view_skips_disk(cfg.view)
        && (cfg.json || !matches!(cfg.view, View::Gpu | View::Net | View::Agent));
    let want_gpu = !local_view && (cfg.json || cfg.view != View::Data);
    let want_procs = !local_view
        && (cfg.json || (matches!(cfg.view, View::All | View::Gpu) && (cfg.top || cfg.procs)));
    let want_mem = !local_view && (cfg.json || cfg.show_ram);
    let mut opts = SshOpts {
        ssh: cfg.ssh.clone(),
        connect_timeout: cfg.connect_timeout,
        probe_timeout: cfg.probe_timeout,
        debug: cfg.debug,
        control_path: ctrl.as_ref().map(|(p, _)| p.clone()),
        gpu: want_gpu,
        procs: want_procs,
        mem: want_mem,
        ext: crate::ext::ExtData::default(),
    };
    crate::ext::get().prepare_probe_opts(&cfg, &mut opts, false);

    if view_shows_proxy(cfg.view) && !cfg.watch {
        cfg.net_gateways = magpie::check_local_gateways(&cfg.local.proxy, &cfg.local.magpie);
    }

    let result = if net_view && !cfg.watch {
        // `net` has no GPU/disk work: local plist/launchd state plus one
        // baseline read-only proxy probe per installed service.
        let hosts = collect_net_once(&names, &cfg, &opts);
        if cfg.json {
            let hosts = filtered_hosts(&hosts, &cfg);
            println!(
                "{}",
                json::render(
                    &hosts,
                    &roles,
                    &cfg.local.proxy,
                    &cfg.local.magpie,
                    &cfg.net_gateways
                )
            );
        } else {
            print_plain(&cfg, &hosts, &roles, width, color);
        }
        Ok(0)
    } else if agent_view && !cfg.watch {
        // `agent` is also local state plus read-only Magpie probes; no GPU or
        // disk work is needed for a one-shot snapshot.
        let hosts = collect_agent_once(&names, &cfg, &opts);
        if cfg.json {
            let hosts = filtered_hosts(&hosts, &cfg);
            println!(
                "{}",
                json::render(
                    &hosts,
                    &roles,
                    &cfg.local.proxy,
                    &cfg.local.magpie,
                    &cfg.net_gateways
                )
            );
        } else {
            print_plain(&cfg, &hosts, &roles, width, color);
        }
        Ok(0)
    } else if cfg.json {
        let mut hosts = collect_once(&names, &opts, want_disk, &cfg.local);
        if view_shows_proxy(cfg.view) || cfg.view == View::Data {
            attach_net_once(&mut hosts, &cfg, &opts);
        }
        let hosts = filtered_hosts(&hosts, &cfg);
        println!(
            "{}",
            json::render(
                &hosts,
                &roles,
                &cfg.local.proxy,
                &cfg.local.magpie,
                &cfg.net_gateways
            )
        );
        if cfg.check {
            Ok(if check_verdict(&cfg, &hosts)?.fits {
                0
            } else {
                1
            })
        } else {
            Ok(0)
        }
    } else if cfg.check {
        let hosts = collect_once(&names, &opts, want_disk, &cfg.local);
        let verdict = check_verdict(&cfg, &hosts)?;
        if !cfg.quiet {
            println!("{}", verdict.text);
        }
        Ok(if verdict.fits { 0 } else { 1 })
    } else if cfg.watch {
        run_watch(&cfg, &names, &roles, &opts).map(|_| 0)
    } else {
        let mut hosts = collect_once(&names, &opts, want_disk, &cfg.local);
        if view_shows_proxy(cfg.view) {
            attach_net_once(&mut hosts, &cfg, &opts);
        }
        print_plain(&cfg, &hosts, &roles, width, color);
        Ok(0)
    };

    if let Some((_, dir)) = &ctrl {
        probe::close_masters(&names, &opts);
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

fn term_width(cfg: &Config) -> usize {
    if let Some(w) = cfg.width {
        return w as usize;
    }
    if io::stdout().is_terminal() {
        if let Ok((w, _)) = crossterm::terminal::size() {
            return (w as usize).clamp(40, 400);
        }
    }
    120
}

fn collect_once(names: &[String], opts: &SshOpts, disk: bool, local: &LocalConfig) -> Vec<Host> {
    let mut out = Vec::with_capacity(names.len());
    let mut handles = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let name = name.clone();
        let opts = opts.clone();
        handles.push((
            i,
            std::thread::spawn(move || probe::run(&name, &opts, disk)),
        ));
    }
    handles.sort_by_key(|(i, _)| *i);
    for (i, h) in handles {
        let mut host = Host::new(names[i].clone());
        match h.join() {
            Ok(o) => apply(&mut host, o),
            Err(_) => host.mark_offline("probe thread panicked".into()),
        }
        host.layout = local.layout_for(&host.alias).cloned();
        out.push(host);
    }
    out
}

fn apply(host: &mut Host, o: Outcome) {
    host.tried = true;
    host.probe_ms = o.probe_ms;
    if !o.online {
        host.mark_offline(o.error.unwrap_or_else(|| "unreachable".into()));
        return;
    }
    host.online = true;
    host.error = None;
    crate::ext::get().apply_probe(host, &o);
    host.probe = o.probe;
    // Replace each domain with this snapshot's data. A domain that answered
    // keeps its values; one that is unknown/incomplete this time is cleared
    // rather than showing a stale earlier sample. A domain not asked for in
    // this view (`Skipped`) keeps whatever the host already has.
    match host.probe.system {
        DomainState::Skipped => {}
        DomainState::Ok | DomainState::Partial => host.info = o.info,
        _ => host.info = None,
    }
    match host.probe.gpu {
        DomainState::Skipped => {}
        DomainState::Ok | DomainState::Partial => host.gpus = o.gpus,
        _ => host.gpus.clear(),
    }
    match host.probe.processes {
        DomainState::Skipped => {}
        DomainState::Ok | DomainState::Partial => host.procs = o.procs,
        _ => host.procs.clear(),
    }
    match host.probe.storage {
        DomainState::Ok | DomainState::Partial => host.fs = o.fs,
        DomainState::Skipped => {}
        _ => host.fs.clear(),
    }
    if host.probe.system.has_data() || host.probe.gpu.has_data() || host.probe.storage.has_data() {
        host.sampled_at = Some(Instant::now());
    }
}

fn view_shows_proxy(view: View) -> bool {
    crate::ext::get().view_shows_proxy(view)
}

struct ProbeReq {
    idx: usize,
    alias: String,
    proxy_token: Option<u32>,
    magpie_token: Option<u32>,
    proxy_port: Option<u16>,
    magpie_port: u16,
}

struct ProbeResult {
    idx: usize,
    proxy_token: Option<u32>,
    magpie_token: Option<u32>,
    proxy: RemoteProbe,
    magpie: MagpieProbe,
    at: String,
}

/// Run the combined read-only proxy + Magpie probe for one-shot snapshots with
/// the same concurrency cap as the regular collector. One SSH session per host
/// covers both channels.
fn probe_net_batch(
    reqs: Vec<ProbeReq>,
    opts: &SshOpts,
    remote_env: &str,
    magpie_upstream_port: u16,
) -> Vec<ProbeResult> {
    if reqs.is_empty() {
        return Vec::new();
    }
    let workers = reqs.len().min(MAX_CONCURRENT_PROBES);
    let queue = Arc::new(Mutex::new(VecDeque::from(reqs)));
    let (tx, rx) = mpsc::channel();
    for _ in 0..workers {
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        let opts = opts.clone();
        let remote_env = remote_env.to_string();
        std::thread::spawn(move || loop {
            let req = queue.lock().ok().and_then(|mut q| q.pop_front());
            let Some(req) = req else { break };
            let (proxy, magpie) = magpie::probe_net_remote(
                &req.alias,
                &opts,
                &remote_env,
                req.proxy_port,
                req.magpie_port,
                magpie_upstream_port,
            );
            let at = chrono::Local::now().format("%H:%M:%S").to_string();
            let _ = tx.send(ProbeResult {
                idx: req.idx,
                proxy_token: req.proxy_token,
                magpie_token: req.magpie_token,
                proxy,
                magpie,
                at,
            });
        });
    }
    drop(tx);
    rx.iter().collect()
}

/// Local LaunchAgent state for both channels on every host, plus one baseline
/// combined read-only check for each installed service (running or stopped).
/// Stopped services are checked too because an older remote tunnel can still
/// make the channel work. Used by one-shot `--once`/piped/JSON runs.
fn attach_net_once(hosts: &mut [Host], cfg: &Config, opts: &SshOpts) {
    let proxy_settings = &cfg.local.proxy;
    let magpie_settings = &cfg.local.magpie;
    let names: Vec<String> = hosts.iter().map(|h| h.alias.clone()).collect();
    let proxy_locals = proxy::scan_local(&names, proxy_settings);
    let magpie_locals = magpie::scan_local(&names, magpie_settings);
    for ((h, proxy_local), magpie_local) in hosts.iter_mut().zip(proxy_locals).zip(magpie_locals) {
        h.proxy = Some(ProxyState::new(proxy_local));
        h.magpie = Some(MagpieState::new(magpie_local));
    }
    let mut reqs = Vec::new();
    for (idx, h) in hosts.iter().enumerate() {
        let proxy_token = h.proxy.as_ref().and_then(|st| st.local.probe_token());
        let magpie_token = h.magpie.as_ref().and_then(|st| st.local.probe_token());
        if proxy_token.is_none() && magpie_token.is_none() {
            continue;
        }
        let proxy_port = h.proxy.as_ref().and_then(|st| st.local.port());
        let magpie_port = h
            .magpie
            .as_ref()
            .map(|st| st.tunnel_port(magpie_settings, &h.alias))
            .unwrap_or_else(|| magpie_settings.port_for(&h.alias));
        reqs.push(ProbeReq {
            idx,
            alias: h.alias.clone(),
            proxy_token,
            magpie_token,
            proxy_port,
            magpie_port,
        });
    }
    let upstream_port = magpie_settings.upstream_port().unwrap_or(3425);
    let results = probe_net_batch(reqs, opts, &proxy_settings.remote_env, upstream_port);
    for result in results {
        if let Some(h) = hosts.get_mut(result.idx) {
            if let Some(token) = result.proxy_token {
                apply_proxy_remote(h, token, result.proxy, result.at.clone());
            }
            if let Some(token) = result.magpie_token {
                apply_magpie_remote(h, token, result.magpie, result.at);
            }
        }
    }
}

/// One-shot `net` snapshot: no GPU/disk SSH probe, only the local service scan
/// and the read-only proxy check.
fn collect_net_once(names: &[String], cfg: &Config, opts: &SshOpts) -> Vec<Host> {
    let mut hosts: Vec<Host> = names
        .iter()
        .map(|n| {
            let mut h = Host::new(n.clone());
            h.layout = cfg.local.layout_for(n).cloned();
            h
        })
        .collect();
    attach_net_once(&mut hosts, cfg, opts);
    hosts
}

/// One-shot `agent` snapshot: local service state (so the proxy route is
/// known) plus one read-only Magpie/agent probe per host.
fn collect_agent_once(names: &[String], cfg: &Config, opts: &SshOpts) -> Vec<Host> {
    let mut hosts: Vec<Host> = names
        .iter()
        .map(|n| {
            let mut h = Host::new(n.clone());
            h.layout = cfg.local.layout_for(n).cloned();
            h.agent = Some(AgentState::new());
            h
        })
        .collect();
    attach_net_once(&mut hosts, cfg, opts);
    let upstream_port = cfg.local.magpie.upstream_port().unwrap_or(3425);
    let mut handles = Vec::new();
    for (i, h) in hosts.iter().enumerate() {
        let alias = h.alias.clone();
        let opts = opts.clone();
        let port = h
            .magpie
            .as_ref()
            .map(|m| m.tunnel_port(&cfg.local.magpie, &alias))
            .unwrap_or_else(|| cfg.local.magpie.port_for(&alias));
        handles.push((
            i,
            std::thread::spawn(move || agent::probe_remote(&alias, &opts, port, upstream_port)),
        ));
    }
    for (i, handle) in handles {
        if let Ok(probe) = handle.join() {
            if let Some(st) = hosts[i].agent.as_mut() {
                st.last = Some(probe);
                st.checked_at = Some(chrono::Local::now().format("%H:%M:%S").to_string());
                st.checking = false;
            }
        }
    }
    hosts
}

/// Apply a local LaunchAgent state update. A changed probe identity (PID for a
/// running service, 0 for a stopped one, none for missing) invalidates the
/// previous reachability result instead of showing it as current. A stopped
/// service keeps its key across rescans so an old tunnel's passing result can
/// be preserved while a manual recheck is in flight.
fn apply_proxy_local(host: &mut Host, local: LocalService) {
    let Some(st) = host.proxy.as_mut() else {
        host.proxy = Some(ProxyState::new(local));
        return;
    };
    let same_state =
        st.local.probe_token().is_some() && st.local.probe_token() == local.probe_token();
    st.local = local;
    if !same_state {
        st.remote = RemoteState::default();
    }
}

fn apply_proxy_checking(host: &mut Host, token: u32) {
    if let Some(st) = host.proxy.as_mut() {
        if st.local.matches_probe_token(token) {
            st.remote.checking = true;
        }
    }
}

fn apply_proxy_remote(host: &mut Host, token: u32, probe: RemoteProbe, at: String) {
    if let Some(st) = host.proxy.as_mut() {
        if st.local.matches_probe_token(token) {
            st.remote.last = Some(probe);
            st.remote.checked_at = Some(at);
            st.remote.checking = false;
        }
    }
}

fn apply_magpie_local(host: &mut Host, local: LocalService) {
    let Some(st) = host.magpie.as_mut() else {
        host.magpie = Some(MagpieState::new(local));
        return;
    };
    let same_state =
        st.local.probe_token().is_some() && st.local.probe_token() == local.probe_token();
    st.local = local;
    if !same_state {
        st.remote = MagpieRemoteState::default();
    }
}

fn apply_magpie_checking(host: &mut Host, token: u32) {
    if let Some(st) = host.magpie.as_mut() {
        if st.local.matches_probe_token(token) {
            st.remote.checking = true;
        }
    }
}

fn apply_magpie_remote(host: &mut Host, token: u32, probe: MagpieProbe, at: String) {
    if let Some(st) = host.magpie.as_mut() {
        if st.local.matches_probe_token(token) {
            st.remote.last = Some(probe);
            st.remote.checked_at = Some(at);
            st.remote.checking = false;
        }
    }
}

fn visible_proxy_counts(cfg: &Config, hosts: &[Host]) -> ProxyCounts {
    let settings = &cfg.local.proxy;
    let mut counts = ProxyCounts::default();
    for h in hosts
        .iter()
        .filter(|h| model::host_visible(h, &cfg.filter, &cfg.exclude))
    {
        let health = h
            .proxy
            .as_ref()
            .map(|p| p.health(settings))
            .unwrap_or(Health::Missing);
        counts.add(health);
    }
    counts
}

fn filtered_hosts(hosts: &[Host], cfg: &Config) -> Vec<Host> {
    hosts
        .iter()
        .filter(|h| model::host_visible(h, &cfg.filter, &cfg.exclude))
        .cloned()
        .collect()
}

struct Verdict {
    fits: bool,
    text: String,
}

/// Evaluate the same fit predicates the panel uses. Every requested constraint
/// must be satisfiable by the *same* GPU-capacity-known host: two flags are an
/// AND, not two independent searches that may resolve on different hosts.
/// Hosts whose GPU domain is unknown are excluded from a positive result and
/// reported separately; they never count as a fit.
fn check_verdict(cfg: &Config, hosts: &[Host]) -> Result<Verdict, String> {
    let online: Vec<&Host> = hosts
        .iter()
        .filter(|h| h.online && model::host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    if cfg.need.is_none() && cfg.total_mib <= 0 && cfg.min_free_mib <= 0 {
        return Err("--check needs --need, --total or --min-free".into());
    }
    let known: Vec<&Host> = online
        .iter()
        .copied()
        .filter(|h| h.gpu_capacity_known())
        .collect();
    let unknown = online.len() - known.len();

    let need_ok = |h: &Host| {
        cfg.need.is_none_or(|need| {
            model::fit_groups(h, &need, cfg.max_util, cfg.same_model)
                .iter()
                .any(|g| model::group_fits(g, &need, cfg.max_util))
        })
    };
    let total_ok = |h: &Host| {
        cfg.total_mib <= 0
            || model::total_plan(h, cfg.total_mib, cfg.max_util).available >= cfg.total_mib
    };
    let min_free_ok = |h: &Host| {
        cfg.min_free_mib <= 0
            || h.gpus.iter().any(|g| {
                !g.shared
                    && g.mem_total > 0
                    && cfg.max_util.is_none_or(|mu| g.util >= 0 && g.util <= mu)
                    && model::gpu_avail_mib(g).unwrap_or(0) >= cfg.min_free_mib
            })
    };

    let fit_hosts = known
        .iter()
        .filter(|h| need_ok(h) && total_ok(h) && min_free_ok(h))
        .count();
    let ok = fit_hosts > 0;

    let mut parts: Vec<String> = Vec::new();
    if let Some(need) = cfg.need {
        let n = known.iter().filter(|h| need_ok(h)).count();
        parts.push(format!(
            "{} on {n} host{}",
            model::need_label(&need),
            if n == 1 { "" } else { "s" }
        ));
    }
    if cfg.total_mib > 0 {
        let n = known.iter().filter(|h| total_ok(h)).count();
        parts.push(format!(
            "total {} on {n} host{}",
            model::size_mib(cfg.total_mib),
            if n == 1 { "" } else { "s" }
        ));
    }
    if cfg.min_free_mib > 0 {
        let n = known.iter().filter(|h| min_free_ok(h)).count();
        parts.push(format!(
            "card ≥{} on {n} host{}",
            model::size_mib(cfg.min_free_mib),
            if n == 1 { "" } else { "s" }
        ));
    }
    if unknown > 0 {
        parts.push(format!("{unknown} unknown"));
    }
    let prefix = if ok {
        "fit"
    } else if known.is_empty() && unknown > 0 {
        "indeterminate"
    } else {
        "no fit"
    };
    Ok(Verdict {
        fits: ok,
        text: format!("{prefix}  {}", parts.join(" · ")),
    })
}

fn push_health_counts(line: &mut StyledLine, label: &str, counts: ProxyCounts, sep: &str) {
    line.push(render::Seg::new(sep, Tone::Faint));
    line.push(render::Seg::new(format!("{label} "), Tone::Dim));
    let items: [(String, Tone); 6] = [
        (format!("ok {}", counts.ok), Tone::Green),
        (format!("warn {}", counts.warn), Tone::Yellow),
        (format!("fail {}", counts.fail), Tone::Red),
        (format!("unchecked {}", counts.unchecked), Tone::Dim),
        (format!("stopped {}", counts.stopped), Tone::Dim),
        (format!("none {}", counts.missing), Tone::Dim),
    ];
    let mut first = true;
    for (i, (text, tone)) in items.into_iter().enumerate() {
        let show = i < 3
            || counts.unchecked + counts.stopped + counts.missing > 0 && {
                match i {
                    3 => counts.unchecked > 0,
                    4 => counts.stopped > 0,
                    5 => counts.missing > 0,
                    _ => false,
                }
            };
        if !show {
            continue;
        }
        if !first {
            line.push(render::Seg::new(" ", Tone::Faint));
        }
        first = false;
        let tone = if i >= 3 { Tone::Dim } else { tone };
        line.push(render::Seg::new(text, tone));
    }
}

/// Ultra-compact count row for 60–79 column terminals: one glyph per core
/// state, with a dim `–` for absent services. The detailed legend is hidden at
/// this width, so keep the glyphs self-explanatory through the help overlay.
fn push_health_counts_ultra(line: &mut StyledLine, label: &str, counts: ProxyCounts, sep: &str) {
    line.push(render::Seg::new(sep, Tone::Faint));
    line.push(render::Seg::new(format!("{label} "), Tone::Dim));
    line.push(render::Seg::new(format!("{}✓", counts.ok), Tone::Green));
    line.push(render::Seg::new(format!(" {}!", counts.warn), Tone::Yellow));
    line.push(render::Seg::new(format!(" {}✗", counts.fail), Tone::Red));
    let missing = counts.unchecked + counts.stopped + counts.missing;
    if missing > 0 {
        line.push(render::Seg::new(format!(" {missing}–"), Tone::Dim));
    }
}

fn net_title_line(cfg: &Config, hosts: &[Host], width: usize) -> StyledLine {
    let visible: Vec<&Host> = hosts
        .iter()
        .filter(|h| model::host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let mut counts = ProxyCounts::default();
    let proxy_settings = &cfg.local.proxy;
    let mut magpie_counts = ProxyCounts::default();
    for h in &visible {
        let health = h
            .proxy
            .as_ref()
            .map(|p| p.health(proxy_settings))
            .unwrap_or(Health::Missing);
        counts.add(health);
        let mhealth = h
            .magpie
            .as_ref()
            .map(|m| m.health(&cfg.local.magpie, &h.alias))
            .unwrap_or(Health::Missing);
        magpie_counts.add(mhealth);
    }
    let mut line = StyledLine::new();
    line.push(render::Seg::new("◆ ", Tone::Accent));
    line.push(render::Seg::new(&cfg.prog, Tone::Bold));
    line.push(render::Seg::new("  net", Tone::Accent));
    let compact = width < 140;
    let ultra = width < 110;
    let sep = if compact { " · " } else { "  ·  " };
    if !compact {
        line.push(render::Seg::new(
            format!("  {}", chrono::Local::now().format("%H:%M:%S")),
            Tone::Dim,
        ));
    }
    if ultra {
        push_health_counts_ultra(&mut line, "p", counts, sep);
        push_health_counts_ultra(&mut line, "m", magpie_counts, sep);
    } else {
        push_health_counts(&mut line, "proxy", counts, sep);
        push_health_counts(&mut line, "magpie", magpie_counts, sep);
    }
    if let Some(p) = cfg.filter.as_deref().filter(|p| !p.trim().is_empty()) {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(format!("filter \"{p}\""), Tone::Dim));
    }
    if !cfg.exclude.is_empty() {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("hide \"{}\"", cfg.exclude.join(",")),
            Tone::Dim,
        ));
    }
    if cfg.watch {
        let optional = line.segs.len();
        line.push(render::Seg::new(
            "  ↑↓ select · i/s/u action · r recheck · q quit",
            Tone::Dim,
        ));
        let mut total: usize = line.segs.iter().map(render::Seg::width).sum();
        while total > width && line.segs.len() > optional {
            if let Some(s) = line.segs.pop() {
                total = total.saturating_sub(s.width());
            }
        }
    }
    line
}

fn title_line(cfg: &Config, hosts: &[Host], width: usize) -> StyledLine {
    if cfg.view == View::Net {
        return net_title_line(cfg, hosts, width);
    }
    if cfg.view == View::Agent {
        return agent_title_line(cfg, hosts, width);
    }
    let visible: Vec<&Host> = hosts
        .iter()
        .filter(|h| model::host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let online: Vec<&Host> = visible.iter().copied().filter(|h| h.online).collect();
    let mut line = StyledLine::new();
    line.push(render::Seg::new("◆ ", Tone::Accent));
    line.push(render::Seg::new(&cfg.prog, Tone::Bold));
    let view_word = match cfg.view {
        View::All => "all",
        View::Gpu if cfg.free_rank => "free",
        View::Gpu => "gpu",
        View::Data => "data",
        View::Net => "net",
        View::Agent => "agent",
        View::Custom(name) => name,
    };
    let ultra = width < 70;
    line.push(render::Seg::new(
        format!("{}{view_word}", if ultra { " " } else { "  " }),
        Tone::Accent,
    ));
    // On medium terminals the timestamp is the first fact to go: the filter,
    // alert count and host totals are what identify the current page.
    let compact = width < 120;
    let sep = if compact { " · " } else { "  ·  " };
    if !compact {
        line.push(render::Seg::new(
            format!("  {}", chrono::Local::now().format("%H:%M:%S")),
            Tone::Dim,
        ));
    }
    line.push(render::Seg::new(sep, Tone::Faint));
    let online_tone = if online.len() == visible.len() {
        Tone::Green
    } else {
        Tone::Yellow
    };
    line.push(render::Seg::new(
        format!(
            "{}/{} {}",
            online.len(),
            visible.len(),
            if ultra { "up" } else { "online" }
        ),
        online_tone,
    ));
    let gpus: usize = online
        .iter()
        .filter(|h| h.gpu_capacity_known())
        .map(|h| h.gpus.len())
        .sum();
    if gpus > 0 {
        let idle: usize = online.iter().map(|h| h.idle_gpus()).sum();
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("{gpus} {}", if ultra { "GPU" } else { "GPUs" }),
            Tone::Dim,
        ));
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("{idle} idle"),
            if idle > 0 { Tone::Green } else { Tone::Dim },
        ));
    }
    let disk_alerts = online
        .iter()
        .filter(|h| h.fs.iter().any(|f| f.pct() >= 90))
        .count();
    if disk_alerts > 0 {
        line.push(render::Seg::new(sep, Tone::Faint));
        let alert = if compact {
            format!("disk! {disk_alerts}")
        } else {
            format!(
                "disk ≥90% on {disk_alerts} host{}",
                if disk_alerts == 1 { "" } else { "s" }
            )
        };
        line.push(render::Seg::new(alert, Tone::Red));
    }
    if let Some(p) = cfg.filter.as_deref().filter(|p| !p.trim().is_empty()) {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(format!("filter \"{p}\""), Tone::Dim));
    }
    if !cfg.exclude.is_empty() {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("hide \"{}\"", cfg.exclude.join(",")),
            Tone::Dim,
        ));
    }
    let optional_start = line.segs.len();
    if cfg.watch {
        let base = cfg.probe_interval_secs();
        let idle = base.saturating_mul(3).min(IDLE_INTERVAL_CAP_SECS).max(base);
        let cadence = if idle > base {
            format!("  every {base}s (idle {idle}s)")
        } else {
            format!("  every {base}s")
        };
        line.push(render::Seg::new(cadence, Tone::Dim));
        line.push(render::Seg::new("  r refresh  q quit", Tone::Dim));
    }
    // Drop the refresh hints before the mandatory summary, so a narrow
    // terminal never shows a half-clipped "r refre".
    let mut total: usize = line.segs.iter().map(render::Seg::width).sum();
    while total > width && line.segs.len() > optional_start {
        if let Some(s) = line.segs.pop() {
            total = total.saturating_sub(s.width());
        }
    }
    line
}

fn filter_title(app: &App, input: &str) -> StyledLine {
    let mut line = StyledLine::new();
    line.push(render::Seg::new("filter: ", Tone::Bold));
    line.push(render::Seg::new(format!("{input}▏"), Tone::Yellow));
    line.push(render::Seg::new(
        "  Enter apply · Esc cancel · hostname/GPU/mount",
        Tone::Dim,
    ));
    if let Some(p) = app.cfg.filter.as_deref() {
        line.push(render::Seg::new(format!("  (current \"{p}\")"), Tone::Dim));
    }
    line
}

fn print_plain(cfg: &Config, hosts: &[Host], roles: &Roles, width: usize, color: bool) {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    let title = render::to_ansi(&title_line(cfg, hosts, width), color);
    if !cfg.quiet {
        let _ = writeln!(w, "{title}\n");
    }
    let stable = HashSet::new();
    for line in render::build(
        cfg.view,
        hosts,
        cfg,
        roles,
        width,
        cfg.sort_free,
        &stable,
        cfg.total_mib,
    ) {
        let _ = writeln!(w, "{}", render::to_ansi(&line, color));
    }
    let legend = match cfg.view {
        View::All | View::Gpu if width >= 80 => Some(render::color_legend_for(width)),
        View::Data if width >= 70 => Some(render::disk_legend()),
        View::Net if width >= 80 => Some(render::proxy_legend_for(width)),
        View::Agent if width >= 80 => Some(agent_ui::agent_legend_for(width)),
        _ => None,
    };
    if !cfg.quiet {
        if let Some(legend) = legend {
            let _ = writeln!(w, "\n{}", render::to_ansi(&legend, color));
        }
    }
}

// ------------------------------------------------------------------- watch --

/// Where a host probe result came from. While a host workspace is open its
/// single-host full probe is authoritative; the background collector keeps
/// refreshing every other host but must not overwrite the inspected one with
/// a partial (view-specific) sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeSource {
    Collector,
    Direct,
}

pub enum Msg {
    Host(usize, Box<Outcome>, ProbeSource),
    LocalGateways(Box<LocalGateways>),
    ProxyLocal(usize, u64, Box<LocalService>),
    ProxyCheck(usize, u64, u32),
    ProxyRemote(usize, u64, u32, Box<RemoteProbe>, String),
    MagpieLocal(usize, u64, Box<LocalService>),
    MagpieCheck(usize, u64, u32),
    MagpieRemote(usize, u64, u32, Box<MagpieProbe>, String),
    NetOpDone(Box<OpOutcome>),
    AgentRemote(usize, u64, Box<AgentProbe>, String),
    AgentChecking(usize, u64, bool),
    AgentKeysLoaded(Result<Vec<GatewayKey>, String>),
    AgentKeyRemoved(Result<(), String>),
    AgentProgress(usize, String),
    AgentDone(
        usize,
        AgentJobKind,
        Box<AgentReport>,
        Option<Box<OpOutcome>>,
        Option<Box<AgentProbe>>,
        Option<PendingKey>,
    ),
    HarnessProxyProbe(usize, u64, Box<harness_proxy::HarnessProxyProbe>),
    /// Opaque payloads produced by extension work (see `ext::Extension::on_msg`).
    Ext(Box<dyn Any + Send + Sync>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentJobKind {
    Apply,
    Update,
    HarnessProxy,
}

impl AgentJobKind {
    fn verb(self) -> &'static str {
        match self {
            AgentJobKind::Apply => "apply",
            AgentJobKind::Update => "update Magpie",
            AgentJobKind::HarnessProxy => "harness proxy",
        }
    }
}

#[derive(Clone)]
enum KeySpec {
    /// Create a gateway key with this name on this Mac, then send its secret
    /// to the remote provider over stdin.
    Create { name: String },
    /// A local key created by an earlier failed Apply. Its secret is retained
    /// in memory so retry reuses it instead of creating an orphan key.
    Created { secret: String },
    /// Reuse an existing local key; Magpie cannot reveal the secret, so the
    /// user pasted it.
    Existing { secret: String },
}

/// In-memory key selection. The secret is never rendered, logged or put in a
/// report; `label` is the only display string.
#[derive(Clone)]
pub struct PendingKey {
    label: String,
    spec: KeySpec,
}

#[derive(Clone, Debug)]
pub struct AgentWorkspace {
    pub idx: usize,
    pub tab: WorkspaceTab,
    pub selected_agent: usize,
    pub selected_channel: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyMenuStage {
    List,
    CustomName,
    PasteSecret,
    ConfirmRemove,
}

pub struct AgentKeyMenu {
    then_apply: bool,
    stage: KeyMenuStage,
    selected: usize,
    custom_input: String,
    secret_input: String,
    existing_label: String,
    keys: Vec<GatewayKey>,
    loading: bool,
    error: Option<String>,
    info: Option<String>,
    remove_target: Option<GatewayKey>,
    removing: bool,
}

pub struct AgentModelPicker {
    agent_id: String,
    agent_name: String,
    selected: usize,
}

pub struct AgentConfirm {
    idx: usize,
    install_proxy: bool,
}

#[derive(Clone, Debug, Default)]
pub struct HarnessProxyPanel {
    idx: usize,
    alias: String,
    loading: bool,
    probe: Option<harness_proxy::HarnessProxyProbe>,
    set: HashSet<String>,
    remove: HashSet<String>,
    selected: usize,
    request_seq: u64,
}

#[derive(Clone, Debug)]
pub struct HarnessProxyConfirm {
    idx: usize,
    alias: String,
    set: Vec<String>,
    remove: Vec<String>,
    port: Option<u16>,
    port_source: String,
    probe: harness_proxy::HarnessProxyProbe,
    restart_codex_daemon: bool,
    proxy_env_rel: String,
    local_hint: Option<u16>,
}

#[derive(Clone, Debug)]
struct HarnessProxyJob {
    set: Vec<String>,
    remove: Vec<String>,
    port: Option<u16>,
    local_hint: Option<u16>,
    restart_codex_daemon: bool,
}

pub struct AgentTuiConfirm {
    alias: String,
    program: Option<String>,
    proxy_port: Option<u16>,
}

pub struct AgentUpdateConfirm {
    idx: usize,
    alias: String,
}

pub struct TuiRequest {
    alias: String,
    program: Option<String>,
    proxy_port: Option<u16>,
}

/// Framed interactive installer handoff request: runs a vendor installer on a
/// remote tty so prompts can be answered in the embedded terminal modal.
pub struct InstallRequest {
    alias: String,
    id: String,
    title: &'static str,
    label: String,
    script: String,
}

pub struct PendingAgentJob {
    idx: usize,
    kind: AgentJobKind,
    install_proxy: bool,
    harness: Option<HarnessProxyJob>,
}

pub struct AgentBusy {
    idx: usize,
    alias: String,
    kind: AgentJobKind,
    started: Instant,
    /// When the current progress step began; reset on every step change so
    /// the busy modal shows how long the shown step has been running.
    step_started: Instant,
    progress: String,
    history: Vec<String>,
    /// Ctrl-X while busy asks the worker to kill its current SSH child (the
    /// remote runner then stops its process group) and skip later steps; the
    /// report lists what ran and what was skipped.
    cancel: Arc<AtomicBool>,
}

pub struct NetConfirm {
    idx: usize,
    channel: NetChannel,
    alias: String,
    action: NetAction,
    plan: ActionPlan,
}

pub struct NetBusy {
    idx: usize,
    channel: NetChannel,
    alias: String,
    action: NetAction,
    started: Instant,
}

pub struct App<'a> {
    pub cfg: Config,
    pub hosts: Vec<Host>,
    pub roles: &'a Roles,
    pub scroll: u16,
    pub sort_free: bool,
    pub width: usize,
    /// Per-card free-VRAM target, changed with + / - in 20G steps.
    pub need_mib: i64,
    /// Per-host total free-VRAM target, changed with ] / [ in 20G steps.
    pub total_mib: i64,
    /// Live `/` edit buffer; `Some` while the prompt is open.
    pub filter_input: Option<String>,
    /// `?` help overlay.
    pub help_open: bool,
    /// Scroll offset for the active modal / help overlay; reset automatically
    /// whenever the modal or its stage changes.
    pub modal_scroll: u16,
    /// Fingerprint of the modal/help shown at the last key event.
    pub modal_fp: Option<String>,
    /// Maximum useful scroll offset of the active modal, updated when drawn.
    pub modal_scroll_max: Cell<u16>,
    /// Plain text of the topmost modal captured by the last draw, so Ctrl-C
    /// copies the smallest visible page instead of the page behind it.
    pub modal_copy: RefCell<Option<(String, usize)>>,
    /// Consecutive samples each card has met `need_mib`.
    pub samples: HashMap<CardKey, u32>,
    /// Cards that have met it for `STABLE_CYCLES` in a row.
    pub stable: HashSet<CardKey>,
    /// Theme-derived selected-row fill; `None` falls back to underline.
    pub highlight_bg: Option<Color>,
    /// Quiet theme-derived footer band; `None` keeps the terminal background.
    pub footer_bg: Option<Color>,
    /// Terminal foreground/background learned at startup, forwarded to remote
    /// TUIs embedded in the framed modal when they query terminal colours.
    pub terminal_palette: Option<embedded_tui::TerminalPalette>,
    pub notice: Option<(String, Tone, Instant, Duration)>,
    /// Selected visible `(host, channel)` row in the `net` view: each visible
    /// host occupies two consecutive rows (proxy, then magpie).
    pub net_selected: usize,
    pub net_confirm: Option<NetConfirm>,
    pub net_busy: Option<NetBusy>,
    /// Confirmed action waiting for the watch loop to spawn:
    /// `(host index, channel, action)`.
    pub pending_op: Option<(usize, NetChannel, NetAction)>,
    pub opts: SshOpts,
    /// Monotonic sequence for net-thread messages, used to discard results
    /// started before an explicit action completed on that channel.
    pub proxy_seq: Arc<AtomicU64>,
    /// Minimum net message sequence accepted per host and channel.
    pub proxy_min_seq: Vec<[u64; 2]>,
    /// Selected visible host index in the agent board.
    pub agent_selected: usize,
    pub workspace: Option<AgentWorkspace>,
    /// On-demand full host-model probes launched from the workspace (GPU,
    /// memory, processes and disk). In the agent view this is the only
    /// resource source; in other views the collector skips the inspected host
    /// while its workspace is open.
    pub workspace_probe_inflight: Vec<bool>,
    pub workspace_probe_due: bool,
    pub workspace_probe_last: Option<Instant>,
    /// Agent probes are fetched on demand when a workspace is opened outside
    /// the agent view (where the agent watch thread runs for every host).
    pub workspace_agent_inflight: Vec<bool>,
    pub workspace_agent_due: bool,
    /// Host index the background collector should skip while its workspace is
    /// open, or `usize::MAX` when no workspace is open.
    pub workspace_skip: Arc<AtomicUsize>,
    pub agent_checked: HashSet<String>,
    pub agent_models: HashMap<String, String>,
    pub agent_key: Option<PendingKey>,
    pub agent_key_menu: Option<AgentKeyMenu>,
    pub agent_model_picker: Option<AgentModelPicker>,
    pub agent_confirm: Option<AgentConfirm>,
    pub agent_tui_confirm: Option<AgentTuiConfirm>,
    pub agent_update_confirm: Option<AgentUpdateConfirm>,
    pub agent_report: Option<AgentReport>,
    pub agent_busy: Option<AgentBusy>,
    pub harness_proxy_panel: Option<HarnessProxyPanel>,
    pub harness_proxy_confirm: Option<HarnessProxyConfirm>,
    pub harness_req_seq: u64,
    pub pending_agent: Option<PendingAgentJob>,
    pub tui_request: Option<TuiRequest>,
    pub install_request: Option<InstallRequest>,
    /// Checked rows / model picks captured when an Apply starts, restored on
    /// an interactive-installer failure so a retry does not need re-checking.
    pub apply_retry_selection: Option<(HashSet<String>, HashMap<String, String>)>,
    /// Monotonic sequence for agent probes, used to discard stale checks after
    /// an operation returns a fresh probe.
    pub agent_seq: Arc<AtomicU64>,
    pub agent_min_seq: Vec<u64>,
    /// Selected visible host in the host-resource views (all/gpu).
    pub host_selected: usize,
    pub host_scroll: bool,
    /// Per-extension UI state, initialised by `Extension::init_app_state`.
    pub ext: Box<dyn Any + Send + Sync>,
}

fn run_watch(cfg: &Config, names: &[String], roles: &Roles, opts: &SshOpts) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let last_input = Arc::new(Mutex::new(Instant::now()));
    let force_refresh = Arc::new(AtomicBool::new(false));
    let proxy_refresh = Arc::new(AtomicBool::new(false));
    let agent_refresh = Arc::new(AtomicBool::new(false));
    // Read local LaunchAgent state and check the two Mac-side gateways once
    // for both the initial frame and the watch thread. Later rescans happen
    // only when `r` is pressed.
    let (initial_proxies, initial_magpies, initial_gateways) = if view_shows_proxy(cfg.view) {
        (
            Some(proxy::scan_local(names, &cfg.local.proxy)),
            Some(magpie::scan_local(names, &cfg.local.magpie)),
            Some(magpie::check_local_gateways(
                &cfg.local.proxy,
                &cfg.local.magpie,
            )),
        )
    } else {
        (None, None, None)
    };
    let workspace_skip = Arc::new(AtomicUsize::new(usize::MAX));
    let collector = if matches!(cfg.view, View::Net | View::Agent) {
        // The net and agent views never run the GPU/disk SSH probe; local
        // service state plus their on-demand read-only checks are enough.
        None
    } else {
        let tx = tx.clone();
        let names: Vec<String> = names.to_vec();
        let opts = opts.clone();
        let cfg = cfg.clone();
        let stop = stop.clone();
        let last_input = last_input.clone();
        let force_refresh = force_refresh.clone();
        let workspace_skip = workspace_skip.clone();
        Some(std::thread::spawn(move || {
            collector(
                &cfg,
                &names,
                &opts,
                tx,
                stop,
                last_input,
                force_refresh,
                workspace_skip,
            )
        }))
    };
    let proxy_seq = Arc::new(AtomicU64::new(0));
    let agent_seq = Arc::new(AtomicU64::new(0));
    let agent_thread = if cfg.view == View::Agent {
        let tx = tx.clone();
        let names: Vec<String> = names.to_vec();
        let opts = opts.clone();
        let cfg = cfg.clone();
        let stop = stop.clone();
        let agent_refresh = agent_refresh.clone();
        let agent_seq = agent_seq.clone();
        let initial_magpies = initial_magpies.clone().unwrap_or_default();
        Some(std::thread::spawn(move || {
            agent_watch_thread(
                &cfg,
                &names,
                initial_magpies,
                &opts,
                tx,
                stop,
                agent_refresh,
                agent_seq,
            )
        }))
    } else {
        None
    };
    let net_thread = if view_shows_proxy(cfg.view) {
        let tx = tx.clone();
        let names: Vec<String> = names.to_vec();
        let opts = opts.clone();
        let cfg = cfg.clone();
        let stop = stop.clone();
        let proxy_refresh = proxy_refresh.clone();
        let proxy_seq = proxy_seq.clone();
        let initial_proxies = initial_proxies.clone().unwrap_or_default();
        let initial_magpies = initial_magpies.clone().unwrap_or_default();
        let initial_gateways = initial_gateways.clone().unwrap_or_default();
        Some(std::thread::spawn(move || {
            net_watch_thread(
                &cfg,
                &names,
                initial_proxies,
                initial_magpies,
                initial_gateways,
                &opts,
                tx,
                stop,
                proxy_refresh,
                proxy_seq,
            )
        }))
    } else {
        None
    };

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        default_hook(info);
    }));

    // Query before entering raw mode; the crate restores the terminal itself.
    let (highlight_bg, footer_bg, terminal_palette) = match theme_fills() {
        Some(theme) => (
            Some(theme.selection),
            Some(theme.footer),
            Some(theme.palette),
        ),
        None => (None, None, None),
    };
    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture).map_err(|e| e.to_string())?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = ratatui::Terminal::new(backend).map_err(|e| e.to_string())?;
    let _ = terminal.hide_cursor();
    let _ = terminal.clear();

    let initial_need = cfg
        .need
        .map(|n| n.free_mib)
        .unwrap_or(if cfg.min_free_mib > 0 {
            cfg.min_free_mib
        } else {
            NEED_STEP_MIB
        });
    let mut app_cfg = cfg.clone();
    if let Some(g) = &initial_gateways {
        app_cfg.net_gateways = g.clone();
    }
    let ext_state = crate::ext::get().init_app_state(&app_cfg);
    let mut app = App {
        cfg: app_cfg,
        hosts: names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let mut h = Host::new(n.clone());
                h.layout = cfg.local.layout_for(n).cloned();
                if let Some(proxies) = &initial_proxies {
                    h.proxy = proxies.get(i).cloned().map(ProxyState::new);
                }
                if let Some(magpies) = &initial_magpies {
                    h.magpie = magpies.get(i).cloned().map(MagpieState::new);
                }
                if cfg.view == View::Agent {
                    h.agent = Some(AgentState::new());
                }
                h
            })
            .collect(),
        roles,
        scroll: 0,
        sort_free: cfg.sort_free,
        width: cfg.width.map(|w| w as usize).unwrap_or(120),
        need_mib: initial_need,
        total_mib: cfg.total_mib,
        filter_input: None,
        help_open: false,
        modal_scroll: 0,
        modal_fp: None,
        modal_scroll_max: Cell::new(0),
        modal_copy: RefCell::new(None),
        samples: HashMap::new(),
        stable: HashSet::new(),
        highlight_bg,
        footer_bg,
        terminal_palette,
        notice: None,
        net_selected: 0,
        net_confirm: None,
        net_busy: None,
        pending_op: None,
        opts: opts.clone(),
        proxy_seq,
        proxy_min_seq: vec![[0, 0]; names.len()],
        agent_selected: 0,
        workspace: None,
        workspace_probe_inflight: vec![false; names.len()],
        workspace_probe_due: false,
        workspace_probe_last: None,
        workspace_agent_inflight: vec![false; names.len()],
        workspace_agent_due: false,
        workspace_skip,
        agent_checked: HashSet::new(),
        agent_models: HashMap::new(),
        agent_key: None,
        agent_key_menu: None,
        agent_model_picker: None,
        agent_confirm: None,
        agent_tui_confirm: None,
        agent_update_confirm: None,
        agent_report: None,
        agent_busy: None,
        harness_proxy_panel: None,
        harness_proxy_confirm: None,
        harness_req_seq: 0,
        pending_agent: None,
        tui_request: None,
        install_request: None,
        agent_seq,
        agent_min_seq: vec![0; names.len()],
        host_selected: 0,
        host_scroll: false,
        apply_retry_selection: None,
        ext: ext_state,
    };

    let res = watch_loop(
        &mut terminal,
        &mut app,
        &rx,
        &tx,
        &stop,
        &last_input,
        &force_refresh,
        &proxy_refresh,
        &agent_refresh,
    );

    stop.store(true, Ordering::Relaxed);
    // Let the scheduler stop spawning new probes before the caller closes the
    // ControlMaster sockets. In-flight probes are then cut by those closes.
    if let Some(collector) = collector {
        let _ = collector.join();
    }
    if let Some(net_thread) = net_thread {
        let _ = net_thread.join();
    }
    if let Some(agent_thread) = agent_thread {
        let _ = agent_thread.join();
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    res.map_err(|e| e.to_string())
}

/// Options for the on-demand host probe started by a host workspace. The
/// workspace asks for the full host picture (GPU, memory, processes and disk)
/// for the inspected host only. The agent view has no background resource
/// collector; in other views the collector skips the inspected host while its
/// workspace is open.
pub fn workspace_probe_opts(app: &App) -> SshOpts {
    let mut opts = app.opts.clone();
    opts.gpu = true;
    opts.mem = true;
    opts.procs = app.cfg.top || app.cfg.procs;
    crate::ext::get().prepare_probe_opts(&app.cfg, &mut opts, true);
    opts
}

fn maybe_start_workspace_probe(app: &mut App, tx: &Sender<Msg>, last_input: &Mutex<Instant>) {
    let Some(ws) = app.workspace.as_ref() else {
        return;
    };
    if !ws.tab.needs_resources() {
        return;
    }
    let idx = ws.idx;
    if app
        .workspace_probe_inflight
        .get(idx)
        .copied()
        .unwrap_or(false)
    {
        return;
    }
    let interval = effective_interval(&app.cfg, last_input);
    let due = app.workspace_probe_due
        || app
            .workspace_probe_last
            .map(|t| t.elapsed() >= interval)
            .unwrap_or(true);
    if !due {
        return;
    }
    let Some(host) = app.hosts.get(idx) else {
        return;
    };
    let alias = host.alias.clone();
    let opts = workspace_probe_opts(app);
    let tx = tx.clone();
    app.workspace_probe_due = false;
    app.workspace_probe_last = Some(Instant::now());
    if let Some(slot) = app.workspace_probe_inflight.get_mut(idx) {
        *slot = true;
    }
    std::thread::spawn(move || {
        let o = probe::run(&alias, &opts, true);
        let _ = tx.send(Msg::Host(idx, Box::new(o), ProbeSource::Direct));
    });
}

/// Outside the agent view the agent watch thread is not running, so a host
/// workspace fetches the agent facts for its one host on demand. This is a
/// read-only combined probe (Magpie + harnesses); it runs once when the
/// overview/agent tab has no data and again on `r`.
fn maybe_start_workspace_agent_probe(app: &mut App, tx: &Sender<Msg>) {
    if app.cfg.view == View::Agent {
        return;
    }
    let Some(ws) = app.workspace.as_ref() else {
        return;
    };
    if !matches!(ws.tab, WorkspaceTab::Overview | WorkspaceTab::Agent) {
        return;
    }
    let idx = ws.idx;
    if app
        .workspace_agent_inflight
        .get(idx)
        .copied()
        .unwrap_or(false)
    {
        return;
    }
    let Some(host) = app.hosts.get(idx) else {
        return;
    };
    let has_data = host.agent.as_ref().and_then(|s| s.last.as_ref()).is_some();
    if has_data && !app.workspace_agent_due {
        return;
    }
    let alias = host.label();
    let tunnel_port = host
        .magpie
        .as_ref()
        .map(|m| m.tunnel_port(&app.cfg.local.magpie, &alias))
        .unwrap_or_else(|| app.cfg.local.magpie.port_for(&alias));
    let upstream_port = app.cfg.local.magpie.upstream_port().unwrap_or(3425);
    let opts = app.opts.clone();
    let tx = tx.clone();
    app.workspace_agent_due = false;
    if let Some(slot) = app.workspace_agent_inflight.get_mut(idx) {
        *slot = true;
    }
    if let Some(h) = app.hosts.get_mut(idx) {
        let st = h.agent.get_or_insert_with(AgentState::new);
        st.checking = true;
    }
    let seq = app.agent_seq.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        let probe = agent::probe_remote(&alias, &opts, tunnel_port, upstream_port);
        let at = chrono::Local::now().format("%H:%M:%S").to_string();
        let _ = tx.send(Msg::AgentRemote(idx, seq, Box::new(probe), at));
    });
}

/// Mouse wheel scrolling follows the visible layer: the topmost modal/help
/// scrolls its own body (clamped to its measured maximum) instead of moving
/// the list hidden behind it.
fn handle_mouse_scroll(app: &mut App, delta: i64) {
    if delta == 0 {
        return;
    }
    let modal = app.help_open || (!modal_fingerprint(app).is_empty() && app.filter_input.is_none());
    if modal {
        let max = app.modal_scroll_max.get();
        app.modal_scroll = if delta > 0 {
            app.modal_scroll.saturating_add(delta as u16).min(max)
        } else {
            app.modal_scroll.saturating_sub(delta.unsigned_abs() as u16)
        };
    } else if delta > 0 {
        app.scroll = app.scroll.saturating_add(delta as u16);
    } else {
        app.scroll = app.scroll.saturating_sub(delta.unsigned_abs() as u16);
    }
}

#[allow(clippy::too_many_arguments)]
fn watch_loop(
    terminal: &mut ratatui::Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    rx: &Receiver<Msg>,
    tx: &Sender<Msg>,
    stop: &Arc<AtomicBool>,
    last_input: &Arc<Mutex<Instant>>,
    force_refresh: &Arc<AtomicBool>,
    proxy_refresh: &Arc<AtomicBool>,
    agent_refresh: &Arc<AtomicBool>,
) -> io::Result<()> {
    loop {
        maybe_start_workspace_probe(app, tx, last_input);
        maybe_start_workspace_agent_probe(app, tx);
        terminal.draw(|f| draw(f, app))?;

        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Host(i, o, source) => {
                    if source == ProbeSource::Direct {
                        if let Some(slot) = app.workspace_probe_inflight.get_mut(i) {
                            *slot = false;
                        }
                    }
                    // While a workspace is open its direct full probe owns the
                    // inspected host; ignore the collector's partial sample so
                    // it cannot wipe fields this view does not normally fetch.
                    if source == ProbeSource::Collector
                        && app.workspace.as_ref().is_some_and(|ws| ws.idx == i)
                    {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply(h, *o);
                        app.update_stability(i);
                    }
                }
                Msg::LocalGateways(g) => {
                    app.cfg.net_gateways = *g;
                }
                Msg::ProxyLocal(i, seq, local) => {
                    if !app.net_seq_ok(i, NetChannel::Proxy, seq) {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply_proxy_local(h, *local);
                    }
                }
                Msg::ProxyCheck(i, seq, token) => {
                    if !app.net_seq_ok(i, NetChannel::Proxy, seq) {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply_proxy_checking(h, token);
                    }
                }
                Msg::ProxyRemote(i, seq, token, probe, at) => {
                    if !app.net_seq_ok(i, NetChannel::Proxy, seq) {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply_proxy_remote(h, token, *probe, at);
                    }
                }
                Msg::MagpieLocal(i, seq, local) => {
                    if !app.net_seq_ok(i, NetChannel::Magpie, seq) {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply_magpie_local(h, *local);
                    }
                }
                Msg::MagpieCheck(i, seq, token) => {
                    if !app.net_seq_ok(i, NetChannel::Magpie, seq) {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply_magpie_checking(h, token);
                    }
                }
                Msg::MagpieRemote(i, seq, token, probe, at) => {
                    if !app.net_seq_ok(i, NetChannel::Magpie, seq) {
                        continue;
                    }
                    if let Some(h) = app.hosts.get_mut(i) {
                        apply_magpie_remote(h, token, *probe, at);
                    }
                }
                Msg::NetOpDone(outcome) => {
                    finish_net_op(app, *outcome);
                    if app.cfg.view == View::Agent {
                        agent_refresh.store(true, Ordering::Relaxed);
                    }
                }
                Msg::AgentRemote(i, seq, probe, at) => {
                    if let Some(slot) = app.workspace_agent_inflight.get_mut(i) {
                        *slot = false;
                    }
                    apply_agent_remote(app, i, seq, *probe, at);
                }
                Msg::AgentChecking(i, seq, on) => apply_agent_checking(app, i, seq, on),
                Msg::AgentKeysLoaded(res) => apply_agent_keys_loaded(app, res),
                Msg::AgentKeyRemoved(res) => apply_agent_key_removed(app, res),
                Msg::AgentProgress(i, msg) => {
                    if let Some(b) = app.agent_busy.as_mut() {
                        if b.idx == i {
                            if b.progress != *msg {
                                b.step_started = Instant::now();
                            }
                            if b.history.last().map(String::as_str) != Some(msg.as_str()) {
                                b.history.push(msg.clone());
                                if b.history.len() > 4 {
                                    b.history.remove(0);
                                }
                            }
                            b.progress = msg;
                        }
                    }
                }
                Msg::HarnessProxyProbe(i, seq, probe) => {
                    apply_harness_proxy_probe(app, i, seq, *probe)
                }
                Msg::Ext(payload) => crate::ext::get().on_msg(app, payload, tx),
                Msg::AgentDone(i, kind, report, outcome, probe, retry_key) => {
                    finish_agent_done(
                        app,
                        i,
                        kind,
                        *report,
                        outcome.map(|o| *o),
                        probe.map(|p| *p),
                        retry_key,
                    );
                    if kind == AgentJobKind::HarnessProxy
                        && app.harness_proxy_panel.as_ref().is_some_and(|p| p.idx == i)
                    {
                        refresh_harness_proxy_probe(app, i, tx);
                    }
                }
            }
        }

        if event::poll(Duration::from_millis(80))? {
            if let Ok(mut at) = last_input.lock() {
                *at = Instant::now();
            }
            match event::read()? {
                Event::Key(k) => {
                    let locked = app.modal_locked();
                    if !locked && k.modifiers.is_empty() && k.code == KeyCode::Char('r') {
                        force_refresh.store(true, Ordering::Relaxed);
                        proxy_refresh.store(true, Ordering::Relaxed);
                        agent_refresh.store(true, Ordering::Relaxed);
                        if app.workspace.is_some() {
                            app.workspace_probe_due = true;
                            app.workspace_agent_due = true;
                        }
                    }
                    let quit = handle_key(app, k, tx);
                    start_pending_op(app, tx);
                    start_pending_agent_job(app, tx);
                    if let Some(req) = app.tui_request.take() {
                        run_tui_handoff(
                            terminal,
                            app,
                            req,
                            force_refresh,
                            proxy_refresh,
                            agent_refresh,
                        )?;
                    }
                    if let Some(req) = app.install_request.take() {
                        run_install_handoff(
                            terminal,
                            app,
                            req,
                            force_refresh,
                            proxy_refresh,
                            agent_refresh,
                        )?;
                    }
                    if let Some(req) = crate::ext::get().take_tui_request(app) {
                        run_ext_tui_handoff(
                            terminal,
                            app,
                            req,
                            force_refresh,
                            proxy_refresh,
                            agent_refresh,
                        )?;
                    }
                    if quit {
                        stop.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollDown => handle_mouse_scroll(app, 3),
                    MouseEventKind::ScrollUp => handle_mouse_scroll(app, -3),
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

fn finish_net_op(app: &mut App, outcome: OpOutcome) {
    let idx = outcome.idx;
    let channel = outcome.channel;
    // Any result for this channel whose check started before this action
    // finished is stale, even if it arrives after completion. Results for the
    // other channel remain valid.
    let threshold = app.proxy_seq.load(Ordering::Relaxed).saturating_add(1);
    if let Some(m) = app.proxy_min_seq.get_mut(idx) {
        m[channel.index()] = threshold;
    }
    if app
        .net_busy
        .as_ref()
        .is_some_and(|b| b.idx == idx && b.channel == channel && b.action == outcome.action)
    {
        app.net_busy = None;
    }
    if let Some(h) = app.hosts.get_mut(idx) {
        apply_net_outcome(h, &outcome);
    }
    let alias = app
        .hosts
        .get(idx)
        .map(|h| h.label())
        .unwrap_or_else(|| format!("#{}", idx + 1));
    let tone = match outcome.kind {
        OpKind::Ok => Tone::Green,
        OpKind::Warn => Tone::Yellow,
        OpKind::Fail => Tone::Red,
    };
    app.notice = Some((
        format!("{alias} {}: {}", channel.label(), outcome.message),
        tone,
        Instant::now(),
        Duration::from_secs(10),
    ));
}

fn apply_net_outcome(host: &mut Host, outcome: &OpOutcome) {
    match outcome.channel {
        NetChannel::Proxy => {
            if let Some(local) = &outcome.local {
                if host.proxy.is_none() {
                    host.proxy = Some(ProxyState::new(local.clone()));
                } else {
                    apply_proxy_local(host, local.clone());
                }
            }
            if let Some(probe) = &outcome.probe {
                if let Some(st) = host.proxy.as_mut() {
                    st.remote.last = Some(probe.clone());
                    st.remote.checked_at = outcome.checked_at.clone();
                    st.remote.checking = false;
                }
            }
        }
        NetChannel::Magpie => {
            if let Some(local) = &outcome.local {
                if host.magpie.is_none() {
                    host.magpie = Some(MagpieState::new(local.clone()));
                } else {
                    apply_magpie_local(host, local.clone());
                }
            }
            if let Some(probe) = &outcome.magpie {
                if let Some(st) = host.magpie.as_mut() {
                    st.remote.last = Some(probe.clone());
                    st.remote.checked_at = outcome.checked_at.clone();
                    st.remote.checking = false;
                }
            }
        }
    }
}

fn start_pending_op(app: &mut App, tx: &Sender<Msg>) {
    let Some((idx, channel, action)) = app.pending_op.take() else {
        return;
    };
    let Some(host) = app.hosts.get(idx) else {
        return;
    };
    let alias = host.label();
    let proxy_initial = host.proxy.clone();
    let magpie_initial = host.magpie.clone();
    let names: Vec<String> = app.hosts.iter().map(|h| h.alias.clone()).collect();
    app.net_busy = Some(NetBusy {
        idx,
        channel,
        alias,
        action,
        started: Instant::now(),
    });
    let tx = tx.clone();
    let opts = app.opts.clone();
    let ssh_config = app.cfg.ssh_config.clone();
    let proxy_settings = app.cfg.local.proxy.clone();
    let magpie_settings = app.cfg.local.magpie.clone();
    std::thread::spawn(move || {
        let outcome = match channel {
            NetChannel::Proxy => {
                let ctx = OpContext::new(proxy_settings, opts, ssh_config, names);
                proxy_ops::execute(&ctx, idx, action, proxy_initial.as_ref())
            }
            NetChannel::Magpie => {
                let ctx =
                    OpContext::magpie(magpie_settings, proxy_settings, opts, ssh_config, names);
                proxy_ops::execute_magpie(&ctx, idx, action, magpie_initial.as_ref())
            }
        };
        let _ = tx.send(Msg::NetOpDone(Box::new(outcome)));
    });
}

/// Identifies the modal/help currently on screen. Whenever this changes (a
/// new dialog opens, a stage advances or the report replaces the busy view),
/// the shared modal scroll offset resets to the top.
fn modal_fingerprint(app: &App) -> String {
    if app.help_open {
        return "help".into();
    }
    if let Some(c) = &app.net_confirm {
        return format!(
            "net-confirm:{}:{}:{}",
            c.idx,
            c.channel.index(),
            c.action.verb()
        );
    }
    if let Some(b) = &app.net_busy {
        return format!(
            "net-busy:{}:{}:{}",
            b.idx,
            b.channel.index(),
            b.action.verb()
        );
    }
    if let Some(c) = &app.agent_confirm {
        return format!("agent-confirm:{}", c.idx);
    }
    if let Some(p) = &app.agent_model_picker {
        // Selection changes redraw the same short list; they must not reset
        // the modal scroll or the highlighted option can disappear below the
        // viewport.
        return format!("model:{}", p.agent_id);
    }
    if let Some(m) = &app.agent_key_menu {
        return format!(
            "key-menu:{:?}:{}:{}:{}",
            m.stage, m.selected, m.removing, m.loading
        );
    }
    if let Some(c) = &app.agent_tui_confirm {
        return format!("tui-confirm:{}", c.alias);
    }
    if let Some(c) = &app.agent_update_confirm {
        return format!("update-confirm:{}", c.idx);
    }
    if let Some(p) = &app.harness_proxy_panel {
        return format!(
            "harness-panel:{}:{}:{}:{}",
            p.idx,
            p.loading,
            p.selected,
            p.probe.is_some()
        );
    }
    if let Some(c) = &app.harness_proxy_confirm {
        return format!(
            "harness-confirm:{}:{}:{}",
            c.alias,
            c.set.len(),
            c.remove.len()
        );
    }
    if let Some(r) = &app.agent_report {
        return format!(
            "report:{}:{}:{}",
            r.title,
            r.steps.len(),
            r.retry_installs.len()
        );
    }
    if let Some(b) = &app.agent_busy {
        return format!("agent-busy:{}:{}", b.idx, b.kind.verb());
    }
    let ext = crate::ext::get().modal_fingerprint(app);
    if !ext.is_empty() {
        return ext;
    }
    String::new()
}

fn handle_key(app: &mut App, k: KeyEvent, tx: &Sender<Msg>) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let fp = modal_fingerprint(app);
    if app.modal_fp.as_deref() != Some(fp.as_str()) {
        app.modal_fp = Some(fp);
        app.modal_scroll = 0;
    }
    // Global clipboard key: copy the smallest page currently on screen (the
    // topmost modal/help captured by the last draw, else the active workspace
    // tab or top-level view). Never quits or cancels an operation.
    if ctrl && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        app.copy_current_page_notice();
        return false;
    }
    // Global quit key, except where `q` is literal text input (filter box,
    // any editable form field, gateway key name/secret).
    if !ctrl && k.code == KeyCode::Char('q') && !app.text_input_active() {
        return true;
    }
    if app.help_open {
        let max = app.modal_scroll_max.get();
        match k.code {
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Enter => {
                app.help_open = false;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.modal_scroll = app.modal_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.modal_scroll = app.modal_scroll.saturating_add(1).min(max);
            }
            KeyCode::PageUp => {
                app.modal_scroll = app.modal_scroll.saturating_sub(8);
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                app.modal_scroll = app.modal_scroll.saturating_add(8).min(max);
            }
            KeyCode::Home | KeyCode::Char('g') => app.modal_scroll = 0,
            KeyCode::End | KeyCode::Char('G') => app.modal_scroll = max,
            _ => {}
        }
        return false;
    }
    if !modal_fingerprint(app).is_empty()
        && app.filter_input.is_none()
        && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown)
    {
        let max = app.modal_scroll_max.get();
        app.modal_scroll = if k.code == KeyCode::PageDown {
            app.modal_scroll.saturating_add(8).min(max)
        } else {
            app.modal_scroll.saturating_sub(8)
        };
        return false;
    }
    if crate::ext::get().modal_active(app) {
        return crate::ext::get().handle_key(app, k, ctrl, tx);
    }
    if app.agent_busy.is_some() {
        if ctrl && matches!(k.code, KeyCode::Char('x') | KeyCode::Char('X')) {
            if let Some(busy) = app.agent_busy.as_mut() {
                if !busy.cancel.swap(true, Ordering::Relaxed) {
                    busy.progress =
                        "cancelling… (stopping the remote command; report follows)".into();
                    busy.step_started = Instant::now();
                }
            }
        }
        return false;
    }
    if app.net_busy.is_some() {
        return false;
    }
    if app.agent_report.is_some() {
        // The report is self-contained (errors + manual continuation):
        // Ctrl-C copies it, Esc/Enter go back to the previous page, q quits,
        // and `i` re-runs the first failed installer in a framed remote tty
        // so vendor prompts can be answered interactively.
        match k.code {
            KeyCode::Enter | KeyCode::Esc => app.agent_report = None,
            KeyCode::Char('i') => app.request_retry_install(),
            _ => {}
        }
        return false;
    }
    if app.harness_proxy_confirm.is_some() {
        match k.code {
            KeyCode::Enter => {
                if let Some(c) = app.harness_proxy_confirm.take() {
                    app.pending_agent = Some(PendingAgentJob {
                        idx: c.idx,
                        kind: AgentJobKind::HarnessProxy,
                        install_proxy: false,
                        harness: Some(HarnessProxyJob {
                            set: c.set,
                            remove: c.remove,
                            port: c.port,
                            local_hint: c.local_hint,
                            restart_codex_daemon: c.restart_codex_daemon,
                        }),
                    });
                }
            }
            KeyCode::Esc => app.harness_proxy_confirm = None,
            _ => {}
        }
        return false;
    }
    if app.harness_proxy_panel.is_some() {
        handle_harness_proxy_panel_key(app, k, tx);
        return false;
    }
    if app.agent_key_menu.is_some() {
        handle_key_menu_key(app, k, ctrl, tx);
        return false;
    }
    if app.agent_model_picker.is_some() {
        handle_model_picker_key(app, k);
        return false;
    }
    if app.net_confirm.is_some() {
        match k.code {
            KeyCode::Enter => {
                if let Some(c) = app.net_confirm.take() {
                    app.pending_op = Some((c.idx, c.channel, c.action));
                }
            }
            KeyCode::Esc => app.net_confirm = None,
            _ => {}
        }
        return false;
    }
    if app.agent_confirm.is_some() {
        match k.code {
            KeyCode::Enter => {
                if let Some(c) = app.agent_confirm.take() {
                    app.pending_agent = Some(PendingAgentJob {
                        idx: c.idx,
                        kind: AgentJobKind::Apply,
                        install_proxy: c.install_proxy,
                        harness: None,
                    });
                }
            }
            KeyCode::Char('p') => {
                if let Some(c) = app.agent_confirm.as_mut() {
                    c.install_proxy = !c.install_proxy;
                }
            }
            KeyCode::Esc => app.agent_confirm = None,
            _ => {}
        }
        return false;
    }
    if app.agent_tui_confirm.is_some() {
        match k.code {
            KeyCode::Enter => {
                if let Some(c) = app.agent_tui_confirm.take() {
                    app.tui_request = Some(TuiRequest {
                        alias: c.alias,
                        program: c.program,
                        proxy_port: c.proxy_port,
                    });
                }
            }
            KeyCode::Esc => app.agent_tui_confirm = None,
            _ => {}
        }
        return false;
    }
    if app.agent_update_confirm.is_some() {
        match k.code {
            KeyCode::Enter => {
                if let Some(c) = app.agent_update_confirm.take() {
                    app.pending_agent = Some(PendingAgentJob {
                        idx: c.idx,
                        kind: AgentJobKind::Update,
                        install_proxy: false,
                        harness: None,
                    });
                }
            }
            KeyCode::Esc => app.agent_update_confirm = None,
            _ => {}
        }
        return false;
    }
    if app.filter_input.is_some() {
        return handle_filter_key(app, k, ctrl);
    }
    if !ctrl && k.code == KeyCode::Char('?') && !app.text_input_active() {
        app.help_open = true;
        app.modal_scroll = 0;
        app.modal_scroll_max.set(0);
        return false;
    }
    // The workspace is a full screen over whatever host list opened it, so its
    // keys take precedence over view-specific selection and shortcuts. Keys
    // not claimed by the active tab are consumed here: only the workspace's
    // own scroll keys run, never the root view's selection/need/action keys.
    if app.workspace.is_some() {
        if handle_workspace_key(app, k, tx) {
            return false;
        }
        if !ctrl && k.code == KeyCode::Char('/') {
            app.filter_input = Some(app.cfg.filter.clone().unwrap_or_default());
            return false;
        }
        handle_workspace_scroll_key(app, k);
        return false;
    }
    if app.workspace.is_none()
        && matches!(app.cfg.view, View::All | View::Gpu)
        && !(app.cfg.view == View::Gpu && app.cfg.free_rank)
    {
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => {
                app.move_host_selection(1);
                return false;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.move_host_selection(-1);
                return false;
            }
            KeyCode::PageDown => {
                app.move_host_selection(10);
                return false;
            }
            KeyCode::PageUp => {
                app.move_host_selection(-10);
                return false;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                app.host_selected = 0;
                app.host_scroll = true;
                return false;
            }
            KeyCode::End | KeyCode::Char('G') => {
                let n = app.visible_host_indices().len();
                app.host_selected = n.saturating_sub(1);
                app.host_scroll = true;
                return false;
            }
            KeyCode::Enter => {
                app.open_selected_list_host();
                return false;
            }
            _ => {}
        }
    }
    if app.workspace.is_none() && app.cfg.view == View::Net {
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => {
                app.move_net_selection(1);
                return false;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.move_net_selection(-1);
                return false;
            }
            KeyCode::PageDown => {
                app.move_net_selection(10);
                return false;
            }
            KeyCode::PageUp => {
                app.move_net_selection(-10);
                return false;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                app.net_selected = 0;
                return false;
            }
            KeyCode::End | KeyCode::Char('G') => {
                let n = app.visible_net_count();
                app.net_selected = n.saturating_sub(1);
                return false;
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                app.request_net_action(NetAction::Ensure);
                return false;
            }
            KeyCode::Char('s') => {
                app.request_net_action(NetAction::Stop);
                return false;
            }
            KeyCode::Char('u') => {
                app.request_net_action(NetAction::Uninstall);
                return false;
            }
            _ => {}
        }
    }
    if app.workspace.is_none() && app.cfg.view == View::Agent {
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => {
                app.move_agent_selection(1);
                return false;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.move_agent_selection(-1);
                return false;
            }
            KeyCode::PageDown => {
                app.move_agent_selection(10);
                return false;
            }
            KeyCode::PageUp => {
                app.move_agent_selection(-10);
                return false;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                app.agent_selected = 0;
                return false;
            }
            KeyCode::End | KeyCode::Char('G') => {
                let n = app.visible_host_indices().len();
                app.agent_selected = n.saturating_sub(1);
                return false;
            }
            KeyCode::Enter => {
                app.open_selected_host(WorkspaceTab::Overview);
                return false;
            }
            KeyCode::Char('a') => {
                app.open_selected_host(WorkspaceTab::Agent);
                return false;
            }
            // Same host workspace, opened directly on one section.
            KeyCode::Char('n') => {
                app.open_selected_host(WorkspaceTab::Net);
                return false;
            }
            _ => {}
        }
    }
    match k.code {
        // q quits globally at the top of handle_key. Esc reaches here only
        // when no modal/help/filter/workspace consumed it above, i.e. on the
        // root page: there is nowhere to go back to, so Esc quits too.
        KeyCode::Char('/') if !ctrl => {
            app.filter_input = Some(app.cfg.filter.clone().unwrap_or_default());
        }
        KeyCode::Char('+') | KeyCode::Char('=')
            if app.workspace.is_none() && !matches!(app.cfg.view, View::Net | View::Agent) =>
        {
            app.change_need(NEED_STEP_MIB)
        }
        KeyCode::Char('-') | KeyCode::Char('_')
            if app.workspace.is_none() && !matches!(app.cfg.view, View::Net | View::Agent) =>
        {
            app.change_need(-NEED_STEP_MIB)
        }
        KeyCode::Char(']')
            if app.workspace.is_none() && !matches!(app.cfg.view, View::Net | View::Agent) =>
        {
            app.change_total(NEED_STEP_MIB)
        }
        KeyCode::Char('[')
            if app.workspace.is_none() && !matches!(app.cfg.view, View::Net | View::Agent) =>
        {
            app.change_total(-NEED_STEP_MIB)
        }
        KeyCode::Down | KeyCode::Char('j') => app.scroll = app.scroll.saturating_add(1),
        KeyCode::Up | KeyCode::Char('k') => app.scroll = app.scroll.saturating_sub(1),
        KeyCode::PageDown | KeyCode::Char(' ') => app.scroll = app.scroll.saturating_add(10),
        KeyCode::PageUp => app.scroll = app.scroll.saturating_sub(10),
        KeyCode::Home | KeyCode::Char('g') => app.scroll = 0,
        KeyCode::End | KeyCode::Char('G') => app.scroll = u16::MAX,
        KeyCode::Char('s')
            if app.workspace.is_none() && !matches!(app.cfg.view, View::Net | View::Agent) =>
        {
            app.sort_free = !app.sort_free
        }
        _ => {}
    }
    k.code == KeyCode::Esc
}

/// The `/` prompt is a small line editor. Enter commits, Esc throws the edit
/// away, and an empty committed pattern clears the filter.
fn handle_filter_key(app: &mut App, k: KeyEvent, ctrl: bool) -> bool {
    let Some(input) = app.filter_input.as_mut() else {
        return false;
    };
    match k.code {
        KeyCode::Enter => {
            let value = input.trim().to_string();
            app.cfg.filter = if value.is_empty() { None } else { Some(value) };
            app.filter_input = None;
            app.scroll = 0;
            app.net_selected = 0;
            app.agent_selected = 0;
            app.host_selected = 0;
            if app.workspace.is_some() {
                app.close_workspace();
            }
        }
        KeyCode::Esc => app.filter_input = None,
        KeyCode::Backspace => {
            input.pop();
        }
        KeyCode::Char('u') if ctrl => input.clear(),
        KeyCode::Char(c) if !ctrl && input.chars().count() < 80 => input.push(c),
        _ => {}
    }
    false
}

fn handle_key_menu_key(app: &mut App, k: KeyEvent, ctrl: bool, tx: &Sender<Msg>) {
    enum Act {
        None,
        Close,
        BackToList,
        Set(PendingKey),
        Remove(GatewayKey),
    }
    if app.agent_key_menu.as_ref().is_some_and(|m| m.removing) {
        return;
    }
    let workspace_alias = app
        .workspace_host()
        .map(|(_, h)| h.label())
        .unwrap_or_default();
    let act = {
        let Some(menu) = app.agent_key_menu.as_mut() else {
            return;
        };
        match menu.stage {
            KeyMenuStage::List => {
                let count = 2 + menu.keys.len();
                match k.code {
                    KeyCode::Esc => Act::Close,
                    KeyCode::Up | KeyCode::Char('k') => {
                        menu.selected = menu.selected.saturating_sub(1);
                        Act::None
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        menu.selected = (menu.selected + 1).min(count.saturating_sub(1));
                        Act::None
                    }
                    KeyCode::Char('d') | KeyCode::Delete => {
                        if menu.selected >= 2 {
                            if let Some(key) = menu.keys.get(menu.selected - 2).cloned() {
                                menu.remove_target = Some(key);
                                menu.stage = KeyMenuStage::ConfirmRemove;
                                menu.error = None;
                                menu.info = None;
                            }
                        }
                        Act::None
                    }
                    KeyCode::Enter => {
                        menu.error = None;
                        match menu.selected {
                            0 => {
                                let alias = workspace_alias.clone();
                                if !agent_ops::valid_key_name(&alias) {
                                    menu.custom_input = alias;
                                    menu.stage = KeyMenuStage::CustomName;
                                    Act::None
                                } else if menu.keys.iter().any(|k| k.name == alias) {
                                    menu.error = Some(format!(
                                        "gateway key '{alias}' already exists on this Mac; pick it below (paste its secret) or use a custom name"
                                    ));
                                    Act::None
                                } else {
                                    Act::Set(PendingKey {
                                        label: format!("new key '{alias}' on this Mac"),
                                        spec: KeySpec::Create { name: alias },
                                    })
                                }
                            }
                            1 => {
                                menu.custom_input = workspace_alias.clone();
                                menu.stage = KeyMenuStage::CustomName;
                                Act::None
                            }
                            n => {
                                if let Some(key) = menu.keys.get(n - 2) {
                                    let label = format!("existing key '{}'", key.name);
                                    menu.existing_label = label.clone();
                                    menu.secret_input.clear();
                                    menu.stage = KeyMenuStage::PasteSecret;
                                    let _ = label;
                                    Act::None
                                } else {
                                    Act::None
                                }
                            }
                        }
                    }
                    _ => Act::None,
                }
            }
            KeyMenuStage::CustomName => match k.code {
                KeyCode::Esc => {
                    menu.stage = KeyMenuStage::List;
                    menu.error = None;
                    Act::BackToList
                }
                KeyCode::Enter => {
                    let name = menu.custom_input.trim().to_string();
                    if agent_ops::valid_key_name(&name) {
                        Act::Set(PendingKey {
                            label: format!("new key '{name}' on this Mac"),
                            spec: KeySpec::Create { name },
                        })
                    } else {
                        menu.error = Some(
                            "key name must be 1–64 printable characters and not start with '-'"
                                .into(),
                        );
                        Act::None
                    }
                }
                KeyCode::Backspace => {
                    menu.custom_input.pop();
                    Act::None
                }
                KeyCode::Char('u') if ctrl => {
                    menu.custom_input.clear();
                    Act::None
                }
                KeyCode::Char(c)
                    if !ctrl && !c.is_control() && menu.custom_input.chars().count() < 64 =>
                {
                    menu.custom_input.push(c);
                    Act::None
                }
                _ => Act::None,
            },
            KeyMenuStage::PasteSecret => match k.code {
                KeyCode::Esc => {
                    menu.secret_input.clear();
                    menu.stage = KeyMenuStage::List;
                    menu.error = None;
                    Act::BackToList
                }
                KeyCode::Enter => {
                    let secret = menu.secret_input.trim().to_string();
                    if secret.is_empty() {
                        menu.error = Some("paste the key secret first".into());
                        Act::None
                    } else {
                        let pk = PendingKey {
                            label: menu.existing_label.clone(),
                            spec: KeySpec::Existing { secret },
                        };
                        menu.secret_input.clear();
                        Act::Set(pk)
                    }
                }
                KeyCode::Backspace => {
                    menu.secret_input.pop();
                    Act::None
                }
                KeyCode::Char('u') if ctrl => {
                    menu.secret_input.clear();
                    Act::None
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() && menu.secret_input.len() < 1024 => {
                    menu.secret_input.push(c);
                    Act::None
                }
                _ => Act::None,
            },
            KeyMenuStage::ConfirmRemove => match k.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    menu.remove_target = None;
                    menu.error = None;
                    menu.stage = KeyMenuStage::List;
                    Act::BackToList
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if let Some(key) = menu.remove_target.clone() {
                        menu.removing = true;
                        menu.error = None;
                        menu.info = None;
                        Act::Remove(key)
                    } else {
                        menu.stage = KeyMenuStage::List;
                        Act::None
                    }
                }
                _ => Act::None,
            },
        }
    };
    match act {
        Act::None => {}
        Act::Close => {
            if let Some(m) = app.agent_key_menu.take() {
                // Drop secret input immediately.
                let _ = (m.secret_input, m.custom_input);
            }
        }
        Act::BackToList => {}
        Act::Remove(key) => {
            let program = agent::local_magpie_program();
            let id = key.id;
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = agent::remove_local_gateway_key(&program, &id, Duration::from_secs(10));
                let _ = tx.send(Msg::AgentKeyRemoved(res));
            });
        }
        Act::Set(pk) => {
            let then_apply = app.agent_key_menu.take().is_some_and(|m| m.then_apply);
            let label = pk.label.clone();
            app.agent_key = Some(pk);
            if then_apply {
                if let Some((idx, _)) = app.workspace_host() {
                    app.agent_confirm = Some(AgentConfirm {
                        idx,
                        install_proxy: true,
                    });
                }
            } else {
                app.notice = Some((
                    format!("gateway key for next Apply: {label}"),
                    Tone::Accent,
                    Instant::now(),
                    Duration::from_secs(5),
                ));
            }
        }
    }
}

/// Keep the selected model option inside the modal viewport. The two fact
/// lines and blank before the option list occupy three rows; the small margin
/// keeps one neighbour visible above the selection.
fn model_picker_scroll(selected: usize) -> u16 {
    selected.saturating_sub(4).min(u16::MAX as usize) as u16
}

fn handle_model_picker_key(app: &mut App, k: KeyEvent) {
    let Some(picker) = app.agent_model_picker.as_ref() else {
        return;
    };
    let agent_id = picker.agent_id.clone();
    let agent_name = picker.agent_name.clone();
    let selected = picker.selected;
    let options = app.model_options(&agent_id);
    match k.code {
        KeyCode::Esc => app.agent_model_picker = None,
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(p) = app.agent_model_picker.as_mut() {
                p.selected = p.selected.saturating_sub(1);
                app.modal_scroll = model_picker_scroll(p.selected);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(p) = app.agent_model_picker.as_mut() {
                p.selected = (p.selected + 1).min(options.len().saturating_sub(1));
                app.modal_scroll = model_picker_scroll(p.selected);
            }
        }
        KeyCode::Home | KeyCode::Char('g') => {
            if let Some(p) = app.agent_model_picker.as_mut() {
                p.selected = 0;
                app.modal_scroll = 0;
            }
        }
        KeyCode::End | KeyCode::Char('G') => {
            if let Some(p) = app.agent_model_picker.as_mut() {
                p.selected = options.len().saturating_sub(1);
                app.modal_scroll = model_picker_scroll(p.selected);
            }
        }
        KeyCode::Enter => {
            match options.get(selected).cloned().flatten() {
                Some(model) => {
                    app.agent_models.insert(agent_id.clone(), model.clone());
                    app.notice = Some((
                        format!("{agent_name}: Apply will wire {model}"),
                        Tone::Accent,
                        Instant::now(),
                        Duration::from_secs(4),
                    ));
                }
                None => {
                    app.agent_models.remove(&agent_id);
                    app.notice = Some((
                        format!("{agent_name}: Apply will use the default mac/... model"),
                        Tone::Accent,
                        Instant::now(),
                        Duration::from_secs(4),
                    ));
                }
            }
            app.agent_model_picker = None;
        }
        _ => {}
    }
}

fn switch_workspace_tab(app: &mut App, tab: WorkspaceTab) {
    if let Some(ws) = app.workspace.as_mut() {
        if ws.tab != tab {
            ws.tab = tab;
            app.scroll = 0;
            if tab != WorkspaceTab::Agent {
                app.harness_proxy_panel = None;
                app.harness_proxy_confirm = None;
            }
        }
    }
}

/// Scroll keys for workspace tabs whose content exceeds the viewport. Only
/// keys the active tab did not claim reach this helper.
fn handle_workspace_scroll_key(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Down | KeyCode::Char('j') => app.scroll = app.scroll.saturating_add(1),
        KeyCode::Up | KeyCode::Char('k') => app.scroll = app.scroll.saturating_sub(1),
        KeyCode::PageDown | KeyCode::Char(' ') => app.scroll = app.scroll.saturating_add(10),
        KeyCode::PageUp => app.scroll = app.scroll.saturating_sub(10),
        KeyCode::Home | KeyCode::Char('g') => app.scroll = 0,
        KeyCode::End | KeyCode::Char('G') => app.scroll = u16::MAX,
        _ => {}
    }
}

fn handle_workspace_key(app: &mut App, k: KeyEvent, tx: &Sender<Msg>) -> bool {
    let Some(ws) = app.workspace.as_ref() else {
        return false;
    };
    let idx = ws.idx;
    let tab = ws.tab;
    let sel_agent = ws.selected_agent;
    let sel_chan = ws.selected_channel;
    match k.code {
        KeyCode::Esc => {
            app.close_workspace();
            return true;
        }
        KeyCode::Tab | KeyCode::Right => {
            switch_workspace_tab(app, tab.next());
            return true;
        }
        KeyCode::BackTab | KeyCode::Left => {
            switch_workspace_tab(app, tab.prev());
            return true;
        }
        KeyCode::Char(c @ '1'..='5') => {
            if let Some(next) = WorkspaceTab::from_number(c as usize - '0' as usize) {
                switch_workspace_tab(app, next);
            }
            return true;
        }
        KeyCode::Char('r') => {
            app.workspace_probe_due = true;
            app.workspace_agent_due = true;
            return true;
        }
        _ => {}
    }
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if crate::ext::get().workspace_key(app, k, ctrl, tx, idx, tab) {
        return true;
    }
    match tab {
        WorkspaceTab::Overview => match k.code {
            KeyCode::Char('g') => {
                switch_workspace_tab(app, WorkspaceTab::Gpu);
                true
            }
            KeyCode::Char('d') => {
                switch_workspace_tab(app, WorkspaceTab::Data);
                true
            }
            KeyCode::Char('n') => {
                switch_workspace_tab(app, WorkspaceTab::Net);
                true
            }
            KeyCode::Char('a') => {
                switch_workspace_tab(app, WorkspaceTab::Agent);
                true
            }
            _ => false,
        },
        WorkspaceTab::Gpu => match k.code {
            KeyCode::Char('s') => {
                app.sort_free = !app.sort_free;
                true
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                app.change_need(NEED_STEP_MIB);
                true
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                app.change_need(-NEED_STEP_MIB);
                true
            }
            KeyCode::Char(']') => {
                app.change_total(NEED_STEP_MIB);
                true
            }
            KeyCode::Char('[') => {
                app.change_total(-NEED_STEP_MIB);
                true
            }
            _ => false,
        },
        WorkspaceTab::Data => false,
        WorkspaceTab::Net => match k.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(ws) = app.workspace.as_mut() {
                    ws.selected_channel = sel_chan.saturating_sub(1);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let max_ch = NetChannel::ALL.len().saturating_sub(1);
                if let Some(ws) = app.workspace.as_mut() {
                    ws.selected_channel = (sel_chan + 1).min(max_ch);
                }
                true
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                let ch = NetChannel::ALL[sel_chan.min(NetChannel::ALL.len() - 1)];
                app.request_net_action_for(idx, ch, NetAction::Ensure);
                true
            }
            KeyCode::Char('s') => {
                let ch = NetChannel::ALL[sel_chan.min(NetChannel::ALL.len() - 1)];
                app.request_net_action_for(idx, ch, NetAction::Stop);
                true
            }
            KeyCode::Char('u') => {
                let ch = NetChannel::ALL[sel_chan.min(NetChannel::ALL.len() - 1)];
                app.request_net_action_for(idx, ch, NetAction::Uninstall);
                true
            }
            _ => false,
        },
        WorkspaceTab::Agent => match k.code {
            KeyCode::Up => {
                let count = app.workspace_agent_rows().len();
                let cur = sel_agent.min(count.saturating_sub(1));
                if let Some(ws) = app.workspace.as_mut() {
                    ws.selected_agent = cur.saturating_sub(1);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let count = app.workspace_agent_rows().len();
                let cur = sel_agent.min(count.saturating_sub(1));
                if let Some(ws) = app.workspace.as_mut() {
                    ws.selected_agent = if count == 0 {
                        0
                    } else {
                        (cur + 1).min(count - 1)
                    };
                }
                true
            }
            KeyCode::Char(' ') => {
                let rows = app.workspace_agent_rows();
                let sel = sel_agent.min(rows.len().saturating_sub(1));
                if let Some(ws) = app.workspace.as_mut() {
                    ws.selected_agent = sel;
                }
                if let Some(row) = rows.get(sel) {
                    let id = row.id.clone();
                    if app.agent_checked.contains(&id) {
                        app.agent_checked.remove(&id);
                    } else {
                        app.agent_checked.insert(id);
                    }
                }
                true
            }
            KeyCode::Char('m') => {
                app.open_model_picker();
                true
            }
            KeyCode::Char('a') | KeyCode::Enter => {
                app.request_apply(tx);
                true
            }
            KeyCode::Char('k') => {
                app.open_key_menu(false, tx);
                true
            }
            KeyCode::Char('t') => {
                app.request_tui();
                true
            }
            KeyCode::Char('u') => {
                app.request_update();
                true
            }
            KeyCode::Char('p') => {
                app.open_harness_proxy_panel(tx);
                true
            }
            KeyCode::Char('i') => {
                app.request_interactive_install();
                true
            }
            _ => false,
        },
    }
}

fn apply_agent_remote(app: &mut App, idx: usize, seq: u64, probe: AgentProbe, at: String) {
    if app.agent_busy.as_ref().is_some_and(|b| b.idx == idx) {
        return;
    }
    if seq < app.agent_min_seq.get(idx).copied().unwrap_or(0) {
        return;
    }
    if let Some(h) = app.hosts.get_mut(idx) {
        let st = h.agent.get_or_insert_with(AgentState::new);
        st.last = Some(probe);
        st.checked_at = Some(at);
        st.checking = false;
    }
}

fn harness_local_port(host: &Host) -> Option<u16> {
    host.proxy.as_ref().and_then(|p| p.local.port())
}

fn refresh_harness_proxy_probe(app: &mut App, idx: usize, tx: &Sender<Msg>) {
    let Some(alias) = app.hosts.get(idx).map(|h| h.label()) else {
        return;
    };
    let opts = app.opts.clone();
    let env_rel = harness_proxy::safe_env_rel(&app.cfg.local.proxy.remote_env).to_string();
    app.harness_req_seq = app.harness_req_seq.wrapping_add(1);
    let seq = app.harness_req_seq;
    if let Some(panel) = app.harness_proxy_panel.as_mut() {
        if panel.idx == idx {
            panel.loading = true;
            panel.probe = None;
            panel.request_seq = seq;
        }
    }
    let tx = tx.clone();
    std::thread::spawn(move || {
        let probe = harness_proxy::probe_remote(&alias, &opts, &env_rel);
        let _ = tx.send(Msg::HarnessProxyProbe(idx, seq, Box::new(probe)));
    });
}

fn apply_harness_proxy_probe(
    app: &mut App,
    idx: usize,
    seq: u64,
    probe: harness_proxy::HarnessProxyProbe,
) {
    if let Some(panel) = app.harness_proxy_panel.as_mut() {
        if panel.idx == idx && panel.request_seq == seq {
            panel.loading = false;
            panel.probe = Some(probe);
        }
    }
}

fn open_harness_proxy_confirm(app: &mut App) {
    let Some(panel) = app.harness_proxy_panel.as_ref() else {
        return;
    };
    if panel.loading {
        app.notice = Some((
            "still checking remote proxy config…".into(),
            Tone::Yellow,
            Instant::now(),
            Duration::from_secs(4),
        ));
        return;
    }
    let Some(probe) = panel.probe.clone() else {
        app.notice = Some((
            "no proxy probe result: press r to recheck".into(),
            Tone::Yellow,
            Instant::now(),
            Duration::from_secs(4),
        ));
        return;
    };
    if let Some(err) = &probe.ssh_error {
        app.notice = Some((
            format!("proxy probe failed: {err}"),
            Tone::Red,
            Instant::now(),
            Duration::from_secs(6),
        ));
        return;
    }
    let idx = panel.idx;
    let alias = panel.alias.clone();
    let local_hint = app.hosts.get(idx).and_then(harness_local_port);
    let port = probe.target_port(local_hint);
    let env_rel = harness_proxy::safe_env_rel(&app.cfg.local.proxy.remote_env).to_string();
    let set: Vec<String> = harness_proxy::IDS
        .iter()
        .filter(|id| panel.set.contains(**id))
        .map(|s| s.to_string())
        .collect();
    let remove: Vec<String> = harness_proxy::IDS
        .iter()
        .filter(|id| panel.remove.contains(**id))
        .map(|s| s.to_string())
        .collect();
    if set.is_empty() && remove.is_empty() {
        app.notice = Some((
            "nothing selected: Space toggles set/update, x toggles remove".into(),
            Tone::Yellow,
            Instant::now(),
            Duration::from_secs(5),
        ));
        return;
    }
    if !set.is_empty() && port.is_none() {
        app.notice = Some((
            "no configured remote proxy port (proxy.env or local tunnel); configure the proxy channel first — removal still works"
                .into(),
            Tone::Yellow,
            Instant::now(),
            Duration::from_secs(6),
        ));
        return;
    }
    let port_source = if probe.proxy_env_port.is_some() {
        format!("remote ~/{env_rel}")
    } else if local_hint.is_some() {
        "local tunnel LaunchAgent fallback".to_string()
    } else {
        "none".to_string()
    };
    let touches_codex = set.iter().chain(remove.iter()).any(|id| id == "codex");
    let restart_codex_daemon = probe.codex_daemon_active && touches_codex;
    app.harness_proxy_confirm = Some(HarnessProxyConfirm {
        idx,
        alias,
        set,
        remove,
        port,
        port_source,
        probe,
        restart_codex_daemon,
        proxy_env_rel: env_rel,
        local_hint,
    });
}

fn handle_harness_proxy_panel_key(app: &mut App, k: KeyEvent, tx: &Sender<Msg>) {
    let Some(panel) = app.harness_proxy_panel.as_ref() else {
        return;
    };
    let idx = panel.idx;
    let count = harness_proxy::IDS.len();
    match k.code {
        KeyCode::Esc => {
            app.harness_proxy_panel = None;
            app.harness_proxy_confirm = None;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(panel) = app.harness_proxy_panel.as_mut() {
                panel.selected = panel.selected.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(panel) = app.harness_proxy_panel.as_mut() {
                panel.selected = (panel.selected + 1).min(count.saturating_sub(1));
            }
        }
        KeyCode::Char(' ') => {
            if let Some(panel) = app.harness_proxy_panel.as_mut() {
                let id = harness_proxy::IDS[panel.selected.min(count - 1)];
                if !panel.set.remove(id) {
                    panel.set.insert(id.to_string());
                    panel.remove.remove(id);
                }
            }
        }
        KeyCode::Char('x') | KeyCode::Char('X') => {
            if let Some(panel) = app.harness_proxy_panel.as_mut() {
                let id = harness_proxy::IDS[panel.selected.min(count - 1)];
                if !panel.remove.remove(id) {
                    panel.remove.insert(id.to_string());
                    panel.set.remove(id);
                }
            }
        }
        KeyCode::Char('r') | KeyCode::Char('R') => refresh_harness_proxy_probe(app, idx, tx),
        KeyCode::Enter => open_harness_proxy_confirm(app),
        _ => {}
    }
}

fn apply_agent_checking(app: &mut App, idx: usize, seq: u64, on: bool) {
    if app.agent_busy.as_ref().is_some_and(|b| b.idx == idx) {
        return;
    }
    if seq < app.agent_min_seq.get(idx).copied().unwrap_or(0) {
        return;
    }
    if let Some(h) = app.hosts.get_mut(idx) {
        if let Some(st) = h.agent.as_mut() {
            st.checking = on;
        }
    }
}

fn apply_agent_keys_loaded(app: &mut App, res: Result<Vec<GatewayKey>, String>) {
    let Some(menu) = app.agent_key_menu.as_mut() else {
        return;
    };
    menu.loading = false;
    match res {
        Ok(keys) => {
            menu.keys = keys;
            menu.error = None;
            let count = 2 + menu.keys.len();
            if menu.selected >= count {
                menu.selected = count.saturating_sub(1);
            }
        }
        Err(e) => {
            menu.keys.clear();
            menu.error = Some(e);
        }
    }
}

fn apply_agent_key_removed(app: &mut App, res: Result<(), String>) {
    let mut removed_name: Option<String> = None;
    if let Some(menu) = app.agent_key_menu.as_mut() {
        menu.removing = false;
        match res {
            Ok(()) => {
                if let Some(k) = menu.remove_target.take() {
                    menu.keys.retain(|x| x.id != k.id);
                    let count = 2 + menu.keys.len();
                    if menu.selected >= count {
                        menu.selected = count.saturating_sub(1);
                    }
                    menu.info = Some(format!("removed local gateway key '{}' ({})", k.name, k.id));
                    removed_name = Some(k.name);
                }
                menu.stage = KeyMenuStage::List;
                menu.error = None;
            }
            Err(e) => {
                menu.remove_target = None;
                menu.stage = KeyMenuStage::List;
                menu.info = None;
                menu.error = Some(e);
            }
        }
    }
    if let Some(name) = removed_name {
        let pending_matches = app.agent_key.as_ref().is_some_and(|pk| {
            pk.label == format!("existing key '{name}'")
                || pk.label == format!("new key '{name}' on this Mac")
        });
        if pending_matches {
            app.agent_key = None;
            if let Some(menu) = app.agent_key_menu.as_mut() {
                if let Some(note) = menu.info.as_mut() {
                    note.push_str(" · pending key selection cleared");
                }
            }
        }
    }
}

fn finish_agent_done(
    app: &mut App,
    idx: usize,
    kind: AgentJobKind,
    report: AgentReport,
    outcome: Option<OpOutcome>,
    probe: Option<AgentProbe>,
    retry_key: Option<PendingKey>,
) {
    if app
        .agent_busy
        .as_ref()
        .is_some_and(|b| b.idx == idx && b.kind == kind)
    {
        app.agent_busy = None;
    }
    let threshold = app.agent_seq.load(Ordering::Relaxed).saturating_add(1);
    if let Some(m) = app.agent_min_seq.get_mut(idx) {
        *m = threshold;
    }
    if let Some(h) = app.hosts.get_mut(idx) {
        if let Some(o) = &outcome {
            apply_net_outcome(h, o);
        }
        if let Some(p) = probe {
            let st = h.agent.get_or_insert_with(AgentState::new);
            st.last = Some(p);
            st.checked_at = Some(chrono::Local::now().format("%H:%M:%S").to_string());
            st.checking = false;
        }
    }
    let ok = report.ok();
    // Transient selections do not outlive the job. On a failed Apply keep the
    // gateway key (including a newly created secret) in memory so the next
    // Apply retry reuses it instead of leaving an unusable orphan local key;
    // success, Update, workspace close and process exit all clear it.
    match kind {
        AgentJobKind::Apply => {
            app.agent_key = if !ok { retry_key } else { None };
        }
        AgentJobKind::Update => app.agent_key = None,
        // A proxy change must not consume a gateway key picked for the next
        // Apply or clear the user's transient Apply checks.
        AgentJobKind::HarnessProxy => {}
    }
    let key_retained = app.agent_key.is_some();
    let restore_selection = kind == AgentJobKind::Apply && !ok && !report.retry_installs.is_empty();
    let saved_selection = app.apply_retry_selection.take();
    if kind != AgentJobKind::HarnessProxy {
        if restore_selection {
            if let Some((checked, models)) = saved_selection {
                app.agent_checked = checked;
                app.agent_models = models;
            } else {
                app.agent_checked.clear();
                app.agent_models.clear();
            }
        } else {
            app.agent_checked.clear();
            app.agent_models.clear();
        }
    }
    let alias = app
        .hosts
        .get(idx)
        .map(|h| h.label())
        .unwrap_or_else(|| format!("#{}", idx + 1));
    let msg = if ok {
        format!("{alias} {}: done", kind.verb())
    } else {
        format!(
            "{alias} {}: {} step(s) failed{}",
            kind.verb(),
            report.failures(),
            if kind == AgentJobKind::Apply && key_retained {
                " · gateway key retained in memory for retry"
            } else {
                ""
            }
        )
    };
    app.notice = Some((
        msg,
        if ok { Tone::Green } else { Tone::Red },
        Instant::now(),
        Duration::from_secs(10),
    ));
    app.agent_report = Some(report);
}

fn start_pending_agent_job(app: &mut App, tx: &Sender<Msg>) {
    let Some(job) = app.pending_agent.take() else {
        return;
    };
    let Some(host) = app.hosts.get(job.idx) else {
        return;
    };
    let idx = job.idx;
    let kind = job.kind;
    let install_proxy = job.install_proxy;
    let harness_job = job.harness;
    let alias = host.label();
    let before_version = host
        .agent
        .as_ref()
        .and_then(|s| s.last.as_ref())
        .and_then(|p| p.version().map(str::to_string));
    let pending_key: Option<PendingKey> = app.agent_key.take();
    let key_spec: Option<(String, KeySpec)> = pending_key
        .as_ref()
        .map(|k| (k.label.clone(), k.spec.clone()));
    let rows = host
        .agent
        .as_ref()
        .and_then(|s| s.last.as_ref())
        .map(|p| p.rows_or_core())
        .unwrap_or_else(agent::core_agent_rows);
    let mut checked: Vec<String> = rows
        .iter()
        .filter(|r| app.agent_checked.contains(&r.id))
        .map(|r| r.id.clone())
        .collect();
    let mut extras: Vec<String> = app
        .agent_checked
        .iter()
        .filter(|id| !rows.iter().any(|r| &r.id == *id))
        .cloned()
        .collect();
    extras.sort();
    checked.extend(extras);
    let models = app.agent_models.clone();
    let install_proxy_ids: Vec<String> = if kind == AgentJobKind::Apply && install_proxy {
        rows.iter()
            .filter(|r| {
                checked.contains(&r.id)
                    && !r.installed
                    && harness_proxy::supports_install_proxy(&r.id)
            })
            .map(|r| r.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    let harness_env_rel = harness_proxy::safe_env_rel(&app.cfg.local.proxy.remote_env).to_string();
    let harness_local_hint = harness_local_port(host);
    let proxy_port = agent_ui::usable_proxy_port(host, &app.cfg);
    let tunnel_ok = host
        .magpie
        .as_ref()
        .and_then(|m| m.remote.last.as_ref())
        .is_some_and(|p| p.tunnel_reachable());
    let magpie_initial = host.magpie.clone();
    let upstream_port = app.cfg.local.magpie.upstream_port().unwrap_or(3425);
    let tunnel_port = host
        .magpie
        .as_ref()
        .map(|m| m.tunnel_port(&app.cfg.local.magpie, &alias))
        .unwrap_or_else(|| app.cfg.local.magpie.port_for(&alias));
    let names: Vec<String> = app.hosts.iter().map(|h| h.alias.clone()).collect();
    let opts = app.opts.clone();
    let ssh_config = app.cfg.ssh_config.clone();
    let magpie_settings = app.cfg.local.magpie.clone();
    let proxy_settings = app.cfg.local.proxy.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    app.agent_busy = Some(AgentBusy {
        idx,
        alias: alias.clone(),
        kind,
        started: Instant::now(),
        step_started: Instant::now(),
        progress: "starting…".into(),
        history: Vec::new(),
        cancel: cancel.clone(),
    });
    // Checkboxes and model picks are transient and the key secret moves into
    // the worker only. Keep an Apply snapshot so a failed installer that
    // offers an interactive retry can restore the selection for the next try.
    app.apply_retry_selection = if kind == AgentJobKind::Apply {
        Some((app.agent_checked.clone(), app.agent_models.clone()))
    } else {
        None
    };
    app.agent_checked.clear();
    app.agent_models.clear();
    let tx_thread = tx.clone();
    let tx_prog = tx.clone();
    std::thread::spawn(move || {
        let mut retry_key = pending_key;
        let progress = move |msg: &str| {
            let _ = tx_prog.send(Msg::AgentProgress(idx, msg.to_string()));
        };
        // Proxy-first: if the net view has not confirmed a usable remote
        // proxy yet, run one isolated read-only probe instead of assuming
        // direct. Only when no proxy checks out do the scripts go direct.
        let proxy_port = if proxy_port.is_some() {
            proxy_port
        } else {
            progress("Checking proxy availability");
            let p = proxy::probe_remote(&alias, &opts, &proxy_settings.remote_env, None);
            agent::proxy_port_for_probe(Some(&p))
        };
        let mut outcome: Option<OpOutcome> = None;
        let mut final_probe: Option<AgentProbe> = None;
        let report = match kind {
            AgentJobKind::HarnessProxy => {
                if let Some(hjob) = harness_job {
                    progress("Checking configured remote proxy port");
                    let hp = harness_proxy::probe_remote(&alias, &opts, &harness_env_rel);
                    let port = hp.proxy_env_port.or(hjob.local_hint).or(hjob.port);
                    let exec = SshExec {
                        opts: &opts,
                        cancel: Some(cancel.clone()),
                    };
                    harness_proxy::apply_remote(
                        &exec,
                        &alias,
                        port,
                        &hjob.set,
                        &hjob.remove,
                        hjob.restart_codex_daemon,
                        &harness_env_rel,
                        &progress,
                    )
                } else {
                    AgentReport {
                        retry_installs: Vec::new(),
                        title: format!("Harness proxy · {alias}"),
                        steps: vec![Step {
                            ok: false,
                            text: "internal error: missing harness proxy job".into(),
                        }],
                        manual: Vec::new(),
                        notes: Vec::new(),
                    }
                }
            }
            AgentJobKind::Update => {
                progress("Updating Magpie");
                let exec = SshExec {
                    opts: &opts,
                    cancel: Some(cancel.clone()),
                };
                let mut rep = agent_ops::update_remote(&exec, &alias, proxy_port, &progress);
                if !cancel.load(Ordering::Relaxed) {
                    progress("Verifying agent state");
                    let after = agent::probe_remote(&alias, &opts, tunnel_port, upstream_port);
                    let update_ok = rep.steps.iter().all(|s| s.ok);
                    let (vsteps, notes) = agent_ops::update_verification(
                        before_version.as_deref(),
                        update_ok,
                        &after,
                        proxy_port,
                    );
                    rep.steps.extend(vsteps);
                    rep.notes.extend(notes);
                    final_probe = Some(after);
                }
                rep
            }
            AgentJobKind::Apply => {
                let mut early: Option<AgentReport> = None;
                if !tunnel_ok {
                    progress("Ensuring Magpie tunnel");
                    let ctx = OpContext::magpie(
                        magpie_settings.clone(),
                        proxy_settings.clone(),
                        opts.clone(),
                        ssh_config.clone(),
                        names.clone(),
                    );
                    match agent_ops::ensure_tunnel(&ctx, idx, magpie_initial.as_ref()) {
                        Ok(o) => {
                            let failure = if o.kind == OpKind::Fail {
                                Some(o.message.clone())
                            } else {
                                None
                            };
                            outcome = Some(o);
                            if let Some(msg) = failure {
                                early = Some(AgentReport {
                                    retry_installs: Vec::new(),
                                    title: format!("Apply · {alias}"),
                                    steps: vec![Step {
                                        ok: false,
                                        text: format!("Magpie tunnel: {msg}"),
                                    }],
                                    manual: agent_ops::manual_apply_guide(
                                        tunnel_port,
                                        proxy_port,
                                        &checked,
                                        &models,
                                        None,
                                    ),
                                    notes: Vec::new(),
                                });
                            }
                        }
                        Err(e) => {
                            early = Some(AgentReport {
                                retry_installs: Vec::new(),
                                title: format!("Apply · {alias}"),
                                steps: vec![Step {
                                    ok: false,
                                    text: format!("Magpie tunnel: {e}"),
                                }],
                                manual: agent_ops::manual_apply_guide(
                                    tunnel_port,
                                    proxy_port,
                                    &checked,
                                    &models,
                                    None,
                                ),
                                notes: Vec::new(),
                            });
                        }
                    }
                }
                if cancel.load(Ordering::Relaxed) && early.is_none() {
                    early = Some(AgentReport {
                        retry_installs: Vec::new(),
                        title: format!("Apply · {alias}"),
                        steps: vec![Step {
                            ok: false,
                            text: "Cancelled by Ctrl-X before Magpie/provider changes".into(),
                        }],
                        manual: agent_ops::manual_apply_guide(
                            tunnel_port,
                            proxy_port,
                            &checked,
                            &models,
                            None,
                        ),
                        notes: Vec::new(),
                    });
                }
                if let Some(rep) = early {
                    rep
                } else {
                    progress("Reading remote agent state");
                    let before = agent::probe_remote(&alias, &opts, tunnel_port, upstream_port);
                    if cancel.load(Ordering::Relaxed) {
                        final_probe = Some(before.clone());
                        AgentReport {
                            retry_installs: Vec::new(),
                            title: format!("Apply · {alias}"),
                            steps: vec![Step {
                                ok: false,
                                text: "Cancelled by Ctrl-X before making remote changes".into(),
                            }],
                            manual: agent_ops::manual_apply_guide(
                                tunnel_port,
                                proxy_port,
                                &checked,
                                &models,
                                Some(&before),
                            ),
                            notes: Vec::new(),
                        }
                    } else if let Some(err) = before.ssh_error.clone() {
                        let manual = agent_ops::manual_apply_guide(
                            tunnel_port,
                            proxy_port,
                            &checked,
                            &models,
                            Some(&before),
                        );
                        final_probe = Some(before);
                        AgentReport {
                            retry_installs: Vec::new(),
                            title: format!("Apply · {alias}"),
                            steps: vec![Step {
                                ok: false,
                                text: format!("Remote probe: {err}"),
                            }],
                            manual,
                            notes: Vec::new(),
                        }
                    } else {
                        let key_res: Result<Option<KeyMaterial>, String> = match key_spec {
                            None => Ok(None),
                            Some((label, KeySpec::Existing { secret }))
                            | Some((label, KeySpec::Created { secret, .. })) => {
                                Ok(Some(KeyMaterial { label, secret }))
                            }
                            Some((label, KeySpec::Create { name })) => {
                                progress("Creating gateway key on this Mac");
                                match agent_ops::create_local_key(&name) {
                                    Ok(secret) => {
                                        retry_key = Some(PendingKey {
                                            label: label.clone(),
                                            spec: KeySpec::Created {
                                                secret: secret.clone(),
                                            },
                                        });
                                        Ok(Some(KeyMaterial { label, secret }))
                                    }
                                    Err(e) => Err(e),
                                }
                            }
                        };
                        match key_res {
                            Err(e) => AgentReport {
                                retry_installs: Vec::new(),
                                title: format!("Apply · {alias}"),
                                steps: vec![Step {
                                    ok: false,
                                    text: format!("Gateway key on this Mac: {e}"),
                                }],
                                manual: agent_ops::manual_apply_guide(
                                    tunnel_port,
                                    proxy_port,
                                    &checked,
                                    &models,
                                    Some(&before),
                                ),
                                notes: Vec::new(),
                            },
                            Ok(key) => {
                                let exec = SshExec {
                                    opts: &opts,
                                    cancel: Some(cancel.clone()),
                                };
                                let cancel_fresh = cancel.clone();
                                let fresh = || {
                                    if cancel_fresh.load(Ordering::Relaxed) {
                                        return None;
                                    }
                                    let p = agent::probe_remote(
                                        &alias,
                                        &opts,
                                        tunnel_port,
                                        upstream_port,
                                    );
                                    if p.ssh_error.is_none() {
                                        Some(p)
                                    } else {
                                        None
                                    }
                                };
                                progress("Applying agent configuration");
                                let mut rep = agent_ops::apply_remote(
                                    &exec,
                                    &alias,
                                    tunnel_port,
                                    proxy_port,
                                    &before,
                                    &checked,
                                    &models,
                                    key.as_ref(),
                                    Some(&fresh),
                                    &progress,
                                );
                                if !cancel.load(Ordering::Relaxed) {
                                    progress("Verifying agent state");
                                    final_probe = Some(agent::probe_remote(
                                        &alias,
                                        &opts,
                                        tunnel_port,
                                        upstream_port,
                                    ));
                                }
                                if !cancel.load(Ordering::Relaxed)
                                    && rep.ok()
                                    && !install_proxy_ids.is_empty()
                                {
                                    let installed_now: Vec<String> = install_proxy_ids
                                        .iter()
                                        .filter(|id| {
                                            final_probe.as_ref().is_some_and(|p| {
                                                p.rows_or_core()
                                                    .iter()
                                                    .any(|r| &r.id == *id && r.installed)
                                            })
                                        })
                                        .cloned()
                                        .collect();
                                    if !installed_now.is_empty() {
                                        progress("Checking harness proxy settings");
                                        let hp = harness_proxy::probe_remote(
                                            &alias,
                                            &opts,
                                            &harness_env_rel,
                                        );
                                        let port = hp.proxy_env_port.or(harness_local_hint);
                                        let hp_exec = SshExec {
                                            opts: &opts,
                                            cancel: Some(cancel.clone()),
                                        };
                                        let hp_rep = harness_proxy::apply_remote(
                                            &hp_exec,
                                            &alias,
                                            port,
                                            &installed_now,
                                            &[],
                                            false,
                                            &harness_env_rel,
                                            &progress,
                                        );
                                        rep.steps.extend(hp_rep.steps);
                                        rep.notes.extend(hp_rep.notes);
                                    }
                                }
                                rep
                            }
                        }
                    }
                }
            }
        };
        let keep_retry = kind == AgentJobKind::Apply && !report.ok();
        let retry_key = if keep_retry { retry_key } else { None };
        let _ = tx_thread.send(Msg::AgentDone(
            idx,
            kind,
            Box::new(report),
            outcome.map(Box::new),
            final_probe.map(Box::new),
            retry_key,
        ));
    });
}

fn agent_title_line(cfg: &Config, hosts: &[Host], width: usize) -> StyledLine {
    let visible: Vec<&Host> = hosts
        .iter()
        .filter(|h| model::host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let total = visible.len();
    let mut with_data = 0usize;
    let mut installed = 0usize;
    let mut running = 0usize;
    let mut provider_ready = 0usize;
    let mut issues = 0usize;
    for h in &visible {
        let Some(probe) = h.agent.as_ref().and_then(|s| s.last.as_ref()) else {
            continue;
        };
        if probe.ssh_error.is_some() {
            issues += 1;
            with_data += 1;
            continue;
        }
        with_data += 1;
        if probe.installed() {
            installed += 1;
        }
        if probe.running() {
            running += 1;
        }
        let tunnel_port = h
            .magpie
            .as_ref()
            .map(|m| m.tunnel_port(&cfg.local.magpie, &h.alias))
            .unwrap_or_else(|| cfg.local.magpie.port_for(&h.alias));
        let proxy_port = agent_ui::usable_proxy_port(h, cfg);
        let warnings = probe.warnings(tunnel_port, proxy_port);
        let host_provider_ready = probe.installed()
            && probe.running()
            && matches!(probe.provider, ProviderCheck::Points)
            && probe.provider_key_set
            && !probe.provider_models.is_empty();
        if host_provider_ready {
            provider_ready += 1;
        }
        let daemon_issue = probe.daemon_installed && !probe.daemon_active();
        if !host_provider_ready || daemon_issue || !warnings.is_empty() {
            issues += 1;
        }
    }
    let mut line = StyledLine::new();
    line.push(render::Seg::new("◆ ", Tone::Accent));
    line.push(render::Seg::new(&cfg.prog, Tone::Bold));
    line.push(render::Seg::new("  agent", Tone::Accent));
    let compact = width < 140;
    let ultra = width < 70;
    let very_narrow = width < 100;
    let sep = if compact { " · " } else { "  ·  " };
    if !compact {
        line.push(render::Seg::new(
            format!("  {}", chrono::Local::now().format("%H:%M:%S")),
            Tone::Dim,
        ));
    }
    line.push(render::Seg::new(sep, Tone::Faint));
    line.push(render::Seg::new(
        if ultra {
            format!("{total}h")
        } else {
            format!("{total} host{}", if total == 1 { "" } else { "s" })
        },
        Tone::Dim,
    ));
    if with_data == 0 && total > 0 {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new("checking…", Tone::Dim));
    } else if ultra {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("magpie {installed}/{total}"),
            Tone::Dim,
        ));
        if issues > 0 {
            line.push(render::Seg::new(sep, Tone::Faint));
            line.push(render::Seg::new(format!("{issues}!"), Tone::Yellow));
        }
    } else {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("magpie {installed}/{total}"),
            Tone::Dim,
        ));
        if !very_narrow {
            line.push(render::Seg::new(sep, Tone::Faint));
            line.push(render::Seg::new(
                format!("{running} running"),
                if running > 0 { Tone::Green } else { Tone::Dim },
            ));
        }
        if !compact {
            line.push(render::Seg::new(sep, Tone::Faint));
            line.push(render::Seg::new(
                format!("{provider_ready} provider ready"),
                if provider_ready == total && total > 0 {
                    Tone::Green
                } else {
                    Tone::Dim
                },
            ));
        }
        if issues > 0 {
            line.push(render::Seg::new(sep, Tone::Faint));
            line.push(render::Seg::new(
                if very_narrow {
                    format!("{issues}!")
                } else {
                    format!("{issues} need attention")
                },
                Tone::Yellow,
            ));
        }
    }
    if let Some(p) = cfg.filter.as_deref().filter(|p| !p.trim().is_empty()) {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(format!("filter \"{p}\""), Tone::Dim));
    }
    if !cfg.exclude.is_empty() {
        line.push(render::Seg::new(sep, Tone::Faint));
        line.push(render::Seg::new(
            format!("hide \"{}\"", cfg.exclude.join(",")),
            Tone::Dim,
        ));
    }
    let optional = line.segs.len();
    if cfg.watch {
        line.push(render::Seg::new("  r refresh  q quit", Tone::Dim));
    }
    let mut total_w: usize = line.segs.iter().map(render::Seg::width).sum();
    while total_w > width && line.segs.len() > optional {
        if let Some(s) = line.segs.pop() {
            total_w = total_w.saturating_sub(s.width());
        }
    }
    line
}

fn run_tui_handoff(
    terminal: &mut ratatui::Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    req: TuiRequest,
    force_refresh: &Arc<AtomicBool>,
    proxy_refresh: &Arc<AtomicBool>,
    agent_refresh: &Arc<AtomicBool>,
) -> io::Result<()> {
    let spec = embedded_tui::TuiSpec {
        title: "magpie tui",
        alias: req.alias.clone(),
        program: app.opts.ssh.clone(),
        args: agent_ops::magpie_tui_args(
            &app.opts,
            &req.alias,
            req.program.as_deref(),
            req.proxy_port,
        ),
    };
    let res = embedded_tui::run(terminal, &spec, app.terminal_palette)?;
    let (msg, tone) = match res {
        Ok(()) => (format!("{}: magpie tui closed", req.alias), Tone::Green),
        Err(e) => (format!("{}: {e}", req.alias), Tone::Red),
    };
    app.notice = Some((msg, tone, Instant::now(), Duration::from_secs(8)));
    force_refresh.store(true, Ordering::Relaxed);
    proxy_refresh.store(true, Ordering::Relaxed);
    agent_refresh.store(true, Ordering::Relaxed);
    if app.workspace.is_some() {
        // Outside the agent board there is no agent watch thread; arm the
        // workspace's on-demand agent probe so closing the TUI refreshes the
        // host that was just inspected. In the agent board the refresh flag
        // above makes the watch thread re-probe every host.
        if app.cfg.view != View::Agent {
            app.workspace_agent_due = true;
        }
    }
    Ok(())
}

/// Run an extension-requested remote command in the framed PTY modal.
fn run_ext_tui_handoff(
    terminal: &mut ratatui::Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    req: crate::ext::ExtTuiRequest,
    force_refresh: &Arc<AtomicBool>,
    proxy_refresh: &Arc<AtomicBool>,
    agent_refresh: &Arc<AtomicBool>,
) -> io::Result<()> {
    let spec = embedded_tui::TuiSpec {
        title: req.title,
        alias: req.alias.clone(),
        program: req.program,
        args: req.args,
    };
    let res = embedded_tui::run(terminal, &spec, app.terminal_palette)?;
    let (msg, tone) = match res {
        Ok(()) => (format!("{}: {} closed", req.alias, req.title), Tone::Green),
        Err(e) => (format!("{}: {e}", req.alias), Tone::Red),
    };
    app.notice = Some((msg, tone, Instant::now(), Duration::from_secs(8)));
    force_refresh.store(true, Ordering::Relaxed);
    proxy_refresh.store(true, Ordering::Relaxed);
    agent_refresh.store(true, Ordering::Relaxed);
    if req.refresh_workspace && app.workspace.is_some() {
        app.workspace_probe_due = true;
        app.workspace_probe_last = None;
    }
    Ok(())
}

/// Run a failed CLI installer (or a workspace Agent `i` request) inside the
/// framed PTY modal on a remote tty. Vendor installers can then show prompts
/// and wait for answers; on close, refresh host state and drop the retry entry
/// once the remote command exited cleanly (or was closed with Ctrl-]).
fn run_install_handoff(
    terminal: &mut ratatui::Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    req: InstallRequest,
    force_refresh: &Arc<AtomicBool>,
    proxy_refresh: &Arc<AtomicBool>,
    agent_refresh: &Arc<AtomicBool>,
) -> io::Result<()> {
    let args = agent_ops::interactive_install_args(&app.opts, &req.alias, &req.script);
    let spec = embedded_tui::TuiSpec {
        title: req.title,
        alias: req.alias.clone(),
        program: app.opts.ssh.clone(),
        args,
    };
    let res = embedded_tui::run(terminal, &spec, app.terminal_palette)?;
    let succeeded = res.is_ok();
    let (msg, tone) = match res {
        Ok(()) => (
            format!(
                "{}: {} interactive installer closed — state refreshed; close this report and press a to Apply again",
                req.alias, req.label
            ),
            Tone::Green,
        ),
        Err(e) => (
            format!("{}: {e} — state refreshed; press i in the report to retry interactively", req.alias),
            Tone::Red,
        ),
    };
    app.notice = Some((msg, tone, Instant::now(), Duration::from_secs(10)));
    force_refresh.store(true, Ordering::Relaxed);
    proxy_refresh.store(true, Ordering::Relaxed);
    agent_refresh.store(true, Ordering::Relaxed);
    if app.workspace.is_some() {
        app.workspace_probe_due = true;
        app.workspace_probe_last = None;
        app.workspace_agent_due = true;
    }
    if succeeded {
        if let Some(report) = app.agent_report.as_mut() {
            if let Some(pos) = report.retry_installs.iter().position(|r| r.id == req.id) {
                report.retry_installs.remove(pos);
            }
        }
    }
    Ok(())
}

/// Agent probes are read-only and on demand: one baseline pass, then only on
/// `r` or after an operation. Results carry a sequence number so a slow check
/// that started before an operation cannot overwrite its fresher probe.
#[allow(clippy::too_many_arguments)]
fn agent_watch_thread(
    cfg: &Config,
    names: &[String],
    initial_magpie: Vec<LocalService>,
    opts: &SshOpts,
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
    refresh: Arc<AtomicBool>,
    seq_counter: Arc<AtomicU64>,
) {
    let magpie_settings = &cfg.local.magpie;
    let upstream_port = magpie_settings.upstream_port().unwrap_or(3425);
    let n = names.len();
    let mut local_magpies = initial_magpie;
    if local_magpies.len() != n {
        local_magpies = magpie::scan_local(names, magpie_settings);
    }
    let mut queue: VecDeque<usize> = (0..n).collect();
    let mut queued: HashSet<usize> = (0..n).collect();
    let mut in_flight: HashSet<usize> = HashSet::new();
    struct Pending {
        i: usize,
        handle: std::thread::JoinHandle<()>,
    }
    let mut pending: Vec<Pending> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let mut k = 0;
        while k < pending.len() {
            if pending[k].handle.is_finished() {
                let p = pending.swap_remove(k);
                in_flight.remove(&p.i);
                let _ = p.handle.join();
            } else {
                k += 1;
            }
        }
        if refresh.swap(false, Ordering::Relaxed) {
            local_magpies = magpie::scan_local(names, magpie_settings);
            for i in 0..n {
                if queued.insert(i) {
                    queue.push_back(i);
                }
            }
        }
        while pending.len() < MAX_CONCURRENT_PROBES {
            let Some(i) = queue.pop_front() else {
                break;
            };
            queued.remove(&i);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if in_flight.contains(&i) {
                queued.insert(i);
                queue.push_back(i);
                if queue.iter().all(|j| in_flight.contains(j)) {
                    break;
                }
                continue;
            }
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(Msg::AgentChecking(i, seq, true));
            let alias = names[i].clone();
            let port = local_magpies
                .get(i)
                .and_then(|l| l.port())
                .unwrap_or_else(|| magpie_settings.port_for(&alias));
            let opts2 = opts.clone();
            let tx2 = tx.clone();
            in_flight.insert(i);
            let handle = std::thread::spawn(move || {
                let probe = agent::probe_remote(&alias, &opts2, port, upstream_port);
                let at = chrono::Local::now().format("%H:%M:%S").to_string();
                let _ = tx2.send(Msg::AgentRemote(i, seq, Box::new(probe), at));
            });
            pending.push(Pending { i, handle });
        }
        let mut left = 100u64;
        while left > 0 && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(left.min(50)));
            left = left.saturating_sub(50);
        }
    }
}

impl App<'_> {
    /// Draw a standard scrollable/copyable modal using this app's shared
    /// modal state. Extensions can call this from `Extension::draw`.
    pub fn draw_modal_lines(
        &mut self,
        f: &mut Frame,
        area: Rect,
        title: String,
        lines: Vec<Line<'static>>,
        footer: Option<Line<'static>>,
    ) {
        let mv = ModalView {
            scroll: self.modal_scroll,
            max: &self.modal_scroll_max,
            copy: &self.modal_copy,
        };
        draw_lines_modal(f, area, title, lines, footer, mv);
    }

    /// Read the extension-owned UI state installed by `init_app_state`.
    pub fn ext_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.ext.downcast_ref::<T>()
    }

    /// Mutably borrow the extension-owned UI state installed by
    /// `init_app_state`.
    pub fn ext_state_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        self.ext.downcast_mut::<T>()
    }

    fn net_seq_ok(&self, idx: usize, channel: NetChannel, seq: u64) -> bool {
        seq >= self
            .proxy_min_seq
            .get(idx)
            .map(|m| m[channel.index()])
            .unwrap_or(0)
            && !self
                .net_busy
                .as_ref()
                .is_some_and(|b| b.idx == idx && b.channel == channel)
    }

    /// Two selectable rows per visible host: proxy, then magpie.
    fn visible_net_count(&self) -> usize {
        self.hosts
            .iter()
            .filter(|h| model::host_visible(h, &self.cfg.filter, &self.cfg.exclude))
            .count()
            * NetChannel::ALL.len()
    }

    fn clamp_net_selection(&mut self) {
        let n = self.visible_net_count();
        if n == 0 {
            self.net_selected = 0;
        } else if self.net_selected >= n {
            self.net_selected = n - 1;
        }
    }

    fn move_net_selection(&mut self, delta: isize) {
        let n = self.visible_net_count();
        if n == 0 {
            self.net_selected = 0;
            return;
        }
        self.clamp_net_selection();
        let cur = self.net_selected;
        self.net_selected = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize).min(n - 1)
        };
    }

    fn request_net_action(&mut self, action: NetAction) {
        let visible: Vec<usize> = self
            .hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| model::host_visible(h, &self.cfg.filter, &self.cfg.exclude))
            .map(|(i, _)| i)
            .collect();
        if visible.is_empty() {
            self.notice = Some((
                "no visible hosts: adjust or clear the filter first".into(),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(5),
            ));
            return;
        }
        self.clamp_net_selection();
        let host_pos = self.net_selected / NetChannel::ALL.len();
        let channel = NetChannel::ALL[self.net_selected % NetChannel::ALL.len()];
        let Some(&idx) = visible.get(host_pos) else {
            return;
        };
        self.request_net_action_for(idx, channel, action);
    }

    fn request_net_action_for(&mut self, idx: usize, channel: NetChannel, action: NetAction) {
        let Some(host) = self.hosts.get(idx) else {
            return;
        };
        let alias = host.alias.clone();
        let wrapper_dir = proxy_ops::default_wrapper_dir();
        let result = match channel {
            NetChannel::Proxy => {
                let settings = &self.cfg.local.proxy;
                let local = host
                    .proxy
                    .as_ref()
                    .map(|p| p.local.clone())
                    .unwrap_or_else(|| {
                        LocalService::missing(format!("{}.{}", settings.label, alias))
                    });
                let used_ports: HashSet<u16> = self
                    .hosts
                    .iter()
                    .filter_map(|h| h.proxy.as_ref())
                    .filter_map(|p| p.local.port())
                    .collect();
                proxy_ops::plan_action(
                    action,
                    &alias,
                    &local,
                    host.proxy.as_ref(),
                    settings,
                    &used_ports,
                    &wrapper_dir,
                )
            }
            NetChannel::Magpie => {
                let settings = &self.cfg.local.magpie;
                let local = host
                    .magpie
                    .as_ref()
                    .map(|m| m.local.clone())
                    .unwrap_or_else(|| {
                        LocalService::missing(format!("{}.{}", settings.label, alias))
                    });
                proxy_ops::plan_magpie_action(
                    action,
                    &alias,
                    &local,
                    host.magpie.as_ref(),
                    settings,
                    &wrapper_dir,
                )
            }
        };
        match result {
            Ok(plan) => {
                self.net_confirm = Some(NetConfirm {
                    idx,
                    channel,
                    alias,
                    action,
                    plan,
                });
            }
            Err(e) => {
                self.notice = Some((
                    format!("{alias} {}: {e}", channel.label()),
                    Tone::Yellow,
                    Instant::now(),
                    Duration::from_secs(6),
                ));
            }
        }
    }

    fn modal_locked(&self) -> bool {
        self.net_busy.is_some()
            || self.agent_busy.is_some()
            || self.net_confirm.is_some()
            || self.agent_confirm.is_some()
            || self.harness_proxy_panel.is_some()
            || self.harness_proxy_confirm.is_some()
            || self.agent_key_menu.is_some()
            || self.agent_model_picker.is_some()
            || self.agent_tui_confirm.is_some()
            || self.agent_update_confirm.is_some()
            || self.agent_report.is_some()
            || self.filter_input.is_some()
            || crate::ext::get().modal_locked(self)
    }

    fn visible_host_indices(&self) -> Vec<usize> {
        self.hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| model::host_visible(h, &self.cfg.filter, &self.cfg.exclude))
            .map(|(i, _)| i)
            .collect()
    }

    fn move_agent_selection(&mut self, delta: isize) {
        let n = self.visible_host_indices().len();
        if n == 0 {
            self.agent_selected = 0;
            return;
        }
        if self.agent_selected >= n {
            self.agent_selected = n - 1;
        }
        let cur = self.agent_selected;
        self.agent_selected = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize).min(n - 1)
        };
    }

    fn open_selected_host(&mut self, tab: WorkspaceTab) {
        let visible = self.visible_host_indices();
        if visible.is_empty() {
            return;
        }
        let idx = visible[self.agent_selected.min(visible.len() - 1)];
        self.open_workspace_tab(idx, tab);
    }

    #[cfg(test)]
    fn open_workspace(&mut self, idx: usize) {
        self.open_workspace_tab(idx, WorkspaceTab::Agent);
    }

    fn open_workspace_tab(&mut self, idx: usize, tab: WorkspaceTab) {
        self.workspace = Some(AgentWorkspace {
            idx,
            tab,
            selected_agent: 0,
            selected_channel: 0,
        });
        self.workspace_probe_due = true;
        self.workspace_probe_last = None;
        self.workspace_agent_due = true;
        self.workspace_skip.store(idx, Ordering::Relaxed);
        self.agent_checked.clear();
        self.agent_models.clear();
        self.apply_retry_selection = None;
        self.agent_key = None;
        self.agent_model_picker = None;
        self.agent_confirm = None;
        self.agent_tui_confirm = None;
        self.agent_update_confirm = None;
        self.harness_proxy_panel = None;
        self.harness_proxy_confirm = None;
        self.scroll = 0;
        crate::ext::get().on_workspace_open(self);
    }

    pub fn close_workspace(&mut self) {
        self.workspace = None;
        self.workspace_probe_due = false;
        self.workspace_probe_last = None;
        self.workspace_agent_due = false;
        self.workspace_skip.store(usize::MAX, Ordering::Relaxed);
        self.agent_checked.clear();
        self.agent_models.clear();
        self.apply_retry_selection = None;
        self.agent_key = None;
        self.agent_model_picker = None;
        self.agent_confirm = None;
        self.agent_tui_confirm = None;
        self.agent_update_confirm = None;
        self.harness_proxy_panel = None;
        self.harness_proxy_confirm = None;
        self.scroll = 0;
        crate::ext::get().on_workspace_close(self);
    }

    pub fn workspace_host(&self) -> Option<(usize, &Host)> {
        let ws = self.workspace.as_ref()?;
        self.hosts.get(ws.idx).map(|h| (ws.idx, h))
    }

    /// Visible hosts in the host-resource views (online or offline): an
    /// offline host can still be inspected in its workspace.
    fn host_indices(&self) -> Vec<usize> {
        self.hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| host_visible(h, &self.cfg.filter, &self.cfg.exclude))
            .map(|(i, _)| i)
            .collect()
    }

    fn clamp_host_selection(&mut self) -> Vec<usize> {
        let visible = self.host_indices();
        if visible.is_empty() {
            self.host_selected = 0;
        } else if self.host_selected >= visible.len() {
            self.host_selected = visible.len() - 1;
        }
        visible
    }

    fn move_host_selection(&mut self, delta: isize) {
        let visible = self.clamp_host_selection();
        if visible.is_empty() {
            return;
        }
        let cur = self.host_selected;
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize).min(visible.len() - 1)
        };
        if next != cur {
            self.host_selected = next;
            self.host_scroll = true;
        }
    }

    fn selected_host_alias(&mut self) -> Option<String> {
        let visible = self.clamp_host_selection();
        let idx = *visible.get(self.host_selected)?;
        self.hosts.get(idx).map(|h| h.alias.clone())
    }

    fn open_selected_list_host(&mut self) {
        let visible = self.clamp_host_selection();
        let Some(&idx) = visible.get(self.host_selected) else {
            return;
        };
        self.open_workspace_tab(idx, WorkspaceTab::Overview);
    }

    fn probe_for_workspace(&self) -> Option<AgentProbe> {
        let (_, h) = self.workspace_host()?;
        h.agent
            .as_ref()?
            .last
            .clone()
            .filter(|p| p.ssh_error.is_none())
    }

    /// Harness rows shown in the workspace: the last probe's rows (the four
    /// core harnesses plus any extra `magpie ls` detections) or the core rows
    /// before the first probe.
    fn workspace_agent_rows(&self) -> Vec<agent::AgentRow> {
        self.probe_for_workspace()
            .map(|p| p.rows_or_core())
            .unwrap_or_else(agent::core_agent_rows)
    }

    fn open_harness_proxy_panel(&mut self, tx: &Sender<Msg>) {
        let Some((idx, alias)) = self.workspace_host().map(|(i, h)| (i, h.label())) else {
            return;
        };
        if self
            .workspace
            .as_ref()
            .is_none_or(|w| w.tab != WorkspaceTab::Agent)
        {
            return;
        }
        let mut set = HashSet::new();
        for id in harness_proxy::DEFAULT_SELECTED {
            set.insert(id.to_string());
        }
        self.harness_proxy_panel = Some(HarnessProxyPanel {
            idx,
            alias,
            loading: false,
            probe: None,
            set,
            remove: HashSet::new(),
            selected: 0,
            request_seq: 0,
        });
        self.harness_proxy_confirm = None;
        refresh_harness_proxy_probe(self, idx, tx);
    }

    fn open_key_menu(&mut self, then_apply: bool, tx: &Sender<Msg>) {
        self.agent_key_menu = Some(AgentKeyMenu {
            then_apply,
            stage: KeyMenuStage::List,
            selected: 0,
            custom_input: String::new(),
            secret_input: String::new(),
            existing_label: String::new(),
            keys: Vec::new(),
            loading: true,
            error: None,
            info: None,
            remove_target: None,
            removing: false,
        });
        let tx = tx.clone();
        let program = agent::local_magpie_program();
        std::thread::spawn(move || {
            let res = agent::list_local_gateway_keys(&program, Duration::from_secs(10));
            let _ = tx.send(Msg::AgentKeysLoaded(res));
        });
    }

    fn request_apply(&mut self, tx: &Sender<Msg>) {
        let Some((idx, alias, probe)) = self
            .workspace_host()
            .and_then(|(i, h)| Some((i, h.label(), h.agent.as_ref()?.last.clone()?)))
        else {
            self.notice = Some((
                "no agent data yet: wait for the probe or press r".into(),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(4),
            ));
            return;
        };
        if let Some(err) = probe.ssh_error.clone() {
            self.notice = Some((
                format!("{alias}: agent probe failed: {err}"),
                Tone::Red,
                Instant::now(),
                Duration::from_secs(6),
            ));
            return;
        }
        let needs_key = matches!(probe.provider, ProviderCheck::Missing) || !probe.provider_key_set;
        if needs_key && self.agent_key.is_none() {
            self.open_key_menu(true, tx);
            return;
        }
        self.agent_confirm = Some(AgentConfirm {
            idx,
            install_proxy: true,
        });
    }

    fn request_tui(&mut self) {
        let Some((_, h)) = self.workspace_host() else {
            return;
        };
        let alias = h.label();
        let Some(probe) = h.agent.as_ref().and_then(|s| s.last.as_ref()) else {
            self.notice = Some((
                format!("{alias}: no agent data yet — wait for the probe or press r"),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(5),
            ));
            return;
        };
        if let Some(err) = probe.ssh_error.clone() {
            self.notice = Some((
                format!("{alias}: agent probe failed: {err}"),
                Tone::Red,
                Instant::now(),
                Duration::from_secs(6),
            ));
            return;
        }
        if !probe.installed() {
            self.notice = Some((
                format!("{alias}: Magpie is not installed yet (press a to Apply)"),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(5),
            ));
            return;
        }
        let program = probe.magpie_bin.clone();
        let proxy_port = agent_ui::usable_proxy_port(h, &self.cfg);
        if !probe.daemon_active() {
            self.agent_tui_confirm = Some(AgentTuiConfirm {
                alias,
                program,
                proxy_port,
            });
        } else {
            self.tui_request = Some(TuiRequest {
                alias,
                program,
                proxy_port,
            });
        }
    }

    /// Workspace Agent tab `i`: run the selected core agent's official
    /// installer in the framed interactive terminal modal.
    fn request_interactive_install(&mut self) {
        let Some((_, h)) = self.workspace_host() else {
            return;
        };
        let alias = h.label();
        let rows = self.workspace_agent_rows();
        if rows.is_empty() {
            return;
        }
        let sel = self
            .workspace
            .as_ref()
            .map(|w| w.selected_agent)
            .unwrap_or(0);
        let row = &rows[sel.min(rows.len() - 1)];
        let id = row.id.clone();
        let label = row.display_name();
        if id == "agy" || !agent::is_core_agent(&id) {
            self.notice = Some((
                format!(
                    "{label}: no automated interactive installer; install manually and refresh"
                ),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(6),
            ));
            return;
        }
        let proxy_port = agent_ui::usable_proxy_port(h, &self.cfg);
        match agent_ops::script_install_agent_interactive(&id, proxy_port) {
            Ok(script) => {
                self.install_request = Some(InstallRequest {
                    alias,
                    title: agent_ops::interactive_install_title(&id),
                    id,
                    label,
                    script,
                });
            }
            Err(e) => {
                self.notice = Some((
                    format!("{alias}: {e}"),
                    Tone::Yellow,
                    Instant::now(),
                    Duration::from_secs(6),
                ));
            }
        }
    }

    /// Report modal `i`: run the first failed installer interactively.
    fn request_retry_install(&mut self) {
        let Some((_, h)) = self.workspace_host() else {
            self.notice = Some((
                "open the host workspace to run its installer interactively".into(),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(5),
            ));
            return;
        };
        let alias = h.label();
        let Some(retry) = self
            .agent_report
            .as_ref()
            .and_then(|r| r.retry_installs.first().cloned())
        else {
            self.notice = Some((
                "no failed installer available to run interactively".into(),
                Tone::Dim,
                Instant::now(),
                Duration::from_secs(4),
            ));
            return;
        };
        self.install_request = Some(InstallRequest {
            alias,
            title: agent_ops::interactive_install_title(&retry.id),
            id: retry.id,
            label: retry.label,
            script: retry.script,
        });
    }

    fn request_update(&mut self) {
        let Some((idx, h)) = self.workspace_host() else {
            return;
        };
        let alias = h.label();
        let Some(probe) = h.agent.as_ref().and_then(|s| s.last.as_ref()) else {
            self.notice = Some((
                format!("{alias}: no agent data yet — wait for the probe or press r"),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(5),
            ));
            return;
        };
        if let Some(err) = probe.ssh_error.clone() {
            self.notice = Some((
                format!("{alias}: agent probe failed: {err}"),
                Tone::Red,
                Instant::now(),
                Duration::from_secs(6),
            ));
            return;
        }
        if !probe.installed() {
            self.notice = Some((
                format!("{alias}: Magpie is not installed yet (press a to Apply)"),
                Tone::Yellow,
                Instant::now(),
                Duration::from_secs(5),
            ));
            return;
        }
        self.agent_update_confirm = Some(AgentUpdateConfirm { idx, alias });
    }

    fn model_options(&self, agent_id: &str) -> Vec<Option<String>> {
        let _ = agent_id;
        let mut out = vec![None];
        if let Some(probe) = self.probe_for_workspace() {
            out.extend(
                probe
                    .provider_models
                    .iter()
                    .filter(|m| m.starts_with("mac/"))
                    .cloned()
                    .map(Some),
            );
        }
        out
    }

    fn open_model_picker(&mut self) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        let rows = self.workspace_agent_rows();
        if rows.is_empty() {
            return;
        }
        let row = &rows[ws.selected_agent.min(rows.len() - 1)];
        let agent_id = row.id.clone();
        let agent_name = agent_ui::row_display_name(row).to_string();
        let options = self.model_options(&agent_id);
        let selected = match self.agent_models.get(&agent_id) {
            Some(m) => options
                .iter()
                .position(|o| o.as_deref() == Some(m.as_str()))
                .unwrap_or(0),
            None => 0,
        };
        self.agent_model_picker = Some(AgentModelPicker {
            agent_id,
            agent_name,
            selected,
        });
        self.modal_scroll = model_picker_scroll(selected);
    }

    fn change_need(&mut self, delta: i64) {
        let next = self.need_mib.saturating_add(delta).max(0);
        if next != self.need_mib {
            self.need_mib = next;
            // The old streak belongs to the old target; start counting again.
            self.samples.clear();
            self.stable.clear();
        }
    }

    fn change_total(&mut self, delta: i64) {
        self.total_mib = self.total_mib.saturating_add(delta).max(0);
    }

    /// Count one fresh sample for a single host. Hosts are probed on their own
    /// staggered cadence, so a card's streak advances when that host reports,
    /// not on a global round. A card keeps its streak only while its free VRAM
    /// stays at or above the current need.
    fn update_stability(&mut self, i: usize) {
        let Some(h) = self.hosts.get(i) else {
            return;
        };
        let alias = h.alias.clone();
        let mut seen: HashSet<i64> = HashSet::new();
        if h.online {
            for g in &h.gpus {
                if g.shared {
                    continue;
                }
                let Some(free) = model::gpu_avail_mib(g) else {
                    continue;
                };
                seen.insert(g.index);
                let key = (alias.clone(), g.index);
                if free >= self.need_mib {
                    let count = self
                        .samples
                        .get(&key)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1);
                    self.samples.insert(key.clone(), count);
                    if count >= STABLE_CYCLES {
                        self.stable.insert(key);
                    } else {
                        self.stable.remove(&key);
                    }
                } else {
                    self.samples.remove(&key);
                    self.stable.remove(&key);
                }
            }
        }
        // Forget cards that vanished (host went offline or the GPU set changed).
        self.samples
            .retain(|k, _| k.0 != alias || seen.contains(&k.1));
        self.stable.retain(|k| k.0 != alias || seen.contains(&k.1));
    }

    fn copy_current_page_notice(&mut self) {
        let (text, lines) = self.current_page_text();
        self.notice = Some(match set_clipboard(&text) {
            Ok(()) => (
                format!("copied {lines} lines"),
                Tone::Green,
                Instant::now(),
                Duration::from_secs(3),
            ),
            Err(e) => (
                format!("copy failed: {e}"),
                Tone::Red,
                Instant::now(),
                Duration::from_secs(3),
            ),
        });
    }

    /// The smallest visible page as plain text: the topmost modal captured by
    /// the last draw (help, confirmations, reports, …), or
    /// the active workspace tab / top-level view behind it.
    fn current_page_text(&self) -> (String, usize) {
        if let Some(captured) = self.modal_copy.borrow().clone() {
            return captured;
        }
        self.panel_text()
    }

    /// Whether a text field owns printable keys right now, so `q` is literal
    /// input there instead of the global quit key.
    fn text_input_active(&self) -> bool {
        if self.filter_input.is_some() {
            return true;
        }
        if crate::ext::get().text_input_active(self) {
            return true;
        }
        self.agent_key_menu.as_ref().is_some_and(|m| {
            !m.removing
                && matches!(
                    m.stage,
                    KeyMenuStage::CustomName | KeyMenuStage::PasteSecret
                )
        })
    }

    /// The panel body as plain text, without offline hosts and without the
    /// key-hint footer. A short header keeps the timestamp and target in the
    /// pasted copy.
    fn panel_text(&self) -> (String, usize) {
        let visible: Vec<&Host> = self
            .hosts
            .iter()
            .filter(|h| model::host_visible(h, &self.cfg.filter, &self.cfg.exclude))
            .collect();
        let filter_part = self
            .cfg
            .filter
            .as_deref()
            .map(|p| format!("  filter \"{p}\""))
            .unwrap_or_default();
        let mut out = if self.cfg.view == View::Agent || self.workspace.is_some() {
            let title = title_line(&self.cfg, &self.hosts, 300);
            let content: String = title.segs.iter().map(|s| s.text.as_str()).collect();
            format!("{content}{filter_part}\n\n")
        } else if self.cfg.view == View::Net {
            let c = visible_proxy_counts(&self.cfg, &self.hosts);
            let mut summary = format!("ok {}  warn {}  fail {}", c.ok, c.warn, c.fail);
            if c.unchecked > 0 {
                summary.push_str(&format!("  unchecked {}", c.unchecked));
            }
            if c.stopped > 0 {
                summary.push_str(&format!("  stopped {}", c.stopped));
            }
            if c.missing > 0 {
                summary.push_str(&format!("  none {}", c.missing));
            }
            format!(
                "remote-state  {}  {}{}\n\n",
                chrono::Local::now().format("%H:%M:%S"),
                summary,
                filter_part
            )
        } else {
            let online = visible.iter().filter(|h| h.online).count();
            let need = if self.need_mib <= 0 {
                "any".to_string()
            } else {
                model::size_mib(self.need_mib)
            };
            let (need_part, total_part) = if self.cfg.view == View::Data {
                (String::new(), String::new())
            } else {
                (
                    format!("  card need {need}"),
                    if self.total_mib > 0 {
                        format!("  total {}", model::size_mib(self.total_mib))
                    } else {
                        String::new()
                    },
                )
            };
            format!(
                "remote-state  {}  {}/{} online{}{}{}\n\n",
                chrono::Local::now().format("%H:%M:%S"),
                online,
                visible.len(),
                need_part,
                total_part,
                filter_part
            )
        };
        let body = if let Some(ws) = &self.workspace {
            workspace_lines(self, ws).0
        } else if self.cfg.view == View::Agent {
            agent_ui::build_agent(&self.hosts, &self.cfg, self.width)
        } else {
            render::build(
                self.cfg.view,
                &self.hosts,
                &self.cfg,
                self.roles,
                self.width,
                self.sort_free,
                &self.stable,
                self.total_mib,
            )
        };
        let mut count = 0usize;
        for line in &body {
            if line.offline {
                continue;
            }
            let text: String = line.segs.iter().map(|s| s.text.as_str()).collect();
            // The ▸ is a screen-only selection cue; copied text stays clean.
            let text = if line.highlight {
                text.strip_prefix("▸ ").unwrap_or(&text)
            } else {
                &text
            };
            let text = text.trim_end();
            if text.is_empty() {
                out.push('\n');
            } else {
                out.push_str(text);
                out.push('\n');
                count += 1;
            }
        }
        while out.ends_with("\n\n") {
            out.pop();
        }
        out.push('\n');
        (out, count)
    }
}

pub fn set_clipboard(text: &str) -> Result<(), String> {
    let candidates: Vec<(&str, Vec<&str>)> = if cfg!(target_os = "macos") {
        vec![("pbcopy", vec![])]
    } else {
        vec![
            ("wl-copy", vec![]),
            ("xclip", vec!["-selection", "clipboard"]),
            ("xsel", vec!["--clipboard", "--input"]),
        ]
    };
    let mut tried = Vec::new();
    for (cmd, args) in candidates {
        let Ok(mut child) = Command::new(cmd)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            tried.push(cmd);
            continue;
        };
        let wrote = child
            .stdin
            .take()
            .map(|mut stdin| stdin.write_all(text.as_bytes()).is_ok())
            .unwrap_or(false);
        if wrote && child.wait().map(|s| s.success()).unwrap_or(false) {
            return Ok(());
        }
        tried.push(cmd);
    }
    Err(format!("no clipboard tool worked ({})", tried.join(", ")))
}

struct HostSlot {
    next_at: Instant,
    disk_at: Option<Instant>,
    fail_streak: u32,
    in_flight: bool,
}

/// The base refresh interval while the user is interacting. After a quiet
/// spell the tool slows down (3x, capped at 30s) to be polite to shared login
/// nodes; the next key or scroll, or `r`, returns to the fast cadence.
fn effective_interval(cfg: &Config, last_input: &Mutex<Instant>) -> Duration {
    let base_secs = cfg.probe_interval_secs();
    let base = Duration::from_secs(base_secs);
    let quiet = last_input
        .lock()
        .map(|t| t.elapsed() >= Duration::from_secs(IDLE_AFTER_SECS))
        .unwrap_or(false);
    if !quiet {
        return base;
    }
    let idle = base_secs
        .saturating_mul(3)
        .min(IDLE_INTERVAL_CAP_SECS)
        .max(base_secs);
    Duration::from_secs(idle)
}

/// Whether a probe should include the filesystem section. The disk-only
/// `data` view always asks (its cadence is already `disk_interval`), while
/// GPU views refresh disks only every `disk_interval`.
fn disk_probe_due(cfg: &Config, disk_at: Option<Instant>, now: Instant) -> bool {
    if cfg.view == View::Data {
        return true;
    }
    disk_at
        .map(|t| now.saturating_duration_since(t).as_secs() >= cfg.disk_interval)
        .unwrap_or(true)
}

fn offline_delay(base_secs: u64, fail_streak: u32) -> Duration {
    let shift = fail_streak.saturating_sub(1).min(4);
    let secs = base_secs
        .max(1)
        .saturating_mul(1u64 << shift)
        .min(OFFLINE_BACKOFF_CAP_SECS);
    Duration::from_secs(secs)
}

/// One independent schedule per host. A slow probe delays only that host, an
/// offline host backs off exponentially, and starting times stay staggered so
/// a refresh never fires every SSH command at the same instant.
#[allow(clippy::too_many_arguments)]
fn collector(
    cfg: &Config,
    names: &[String],
    opts: &SshOpts,
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
    last_input: Arc<Mutex<Instant>>,
    force_refresh: Arc<AtomicBool>,
    workspace_skip: Arc<AtomicUsize>,
) {
    let n = names.len();
    let want_disk = !matches!(cfg.view, View::Gpu | View::Net);
    let born = Instant::now();
    let mut slots: Vec<HostSlot> = (0..n)
        .map(|i| HostSlot {
            next_at: born
                + Duration::from_millis((i as u64 * PROBE_STAGGER_MS).min(PROBE_STAGGER_CAP_MS)),
            disk_at: None,
            fail_streak: 0,
            in_flight: false,
        })
        .collect();
    let mut pending: Vec<(usize, Instant, std::thread::JoinHandle<Outcome>)> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if force_refresh.swap(false, Ordering::Relaxed) {
            for s in &mut slots {
                s.next_at = now;
            }
        }

        // Reap finished probes and schedule the host's next sample.
        let interval = effective_interval(cfg, &last_input);
        let mut k = 0;
        while k < pending.len() {
            if !pending[k].2.is_finished() {
                k += 1;
                continue;
            }
            let (i, started, handle) = pending.swap_remove(k);
            let Ok(o) = handle.join() else {
                slots[i].in_flight = false;
                slots[i].next_at = Instant::now() + offline_delay(cfg.offline_retry, 1);
                continue;
            };
            slots[i].in_flight = false;
            if o.online {
                slots[i].fail_streak = 0;
                if o.probe.storage.has_data() {
                    slots[i].disk_at = Some(Instant::now());
                }
                // Keep a slow host below ~50% duty cycle instead of probing it
                // back-to-back because its sample took longer than the period.
                let period = interval.max(started.elapsed().saturating_mul(2));
                slots[i].next_at = started + period;
            } else {
                slots[i].fail_streak = slots[i].fail_streak.saturating_add(1);
                // A refused pre-auth connection says nothing about the host
                // itself, so retry quickly instead of applying the full
                // offline backoff.
                let base = if o.retryable { 5 } else { cfg.offline_retry };
                let delay = offline_delay(base, slots[i].fail_streak);
                slots[i].next_at = Instant::now() + delay;
            }
        }

        // Start due probes, bounded concurrency, one in flight per host. The
        // host whose workspace is open is owned by the workspace's direct full
        // probe; skip it here so the two probes do not race or duplicate work.
        let skip = workspace_skip.load(Ordering::Relaxed);
        for i in 0..n {
            if pending.len() >= MAX_CONCURRENT_PROBES {
                break;
            }
            if i == skip || slots[i].in_flight || now < slots[i].next_at {
                continue;
            }
            let disk = want_disk && disk_probe_due(cfg, slots[i].disk_at, now);
            slots[i].in_flight = true;
            let tx = tx.clone();
            let opts = opts.clone();
            let name = names[i].clone();
            let started = Instant::now();
            pending.push((
                i,
                started,
                std::thread::spawn(move || {
                    let o = probe::run(&name, &opts, disk);
                    let _ = tx.send(Msg::Host(i, Box::new(o.clone()), ProbeSource::Collector));
                    o
                }),
            ));
        }

        let mut left = 100u64;
        while left > 0 && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(left.min(50)));
            left = left.saturating_sub(50);
        }
    }
}

/// Local LaunchAgent state is read once at startup, and each installed
/// service on either channel (running or stopped) gets one baseline combined
/// remote check. Stopped services are included because an older remote tunnel
/// may still work. After that nothing is polled: pressing `r` rescans local
/// state, rechecks the Mac-side gateways, and rechecks installed services once.
fn host_needs_probe(proxy: Option<&LocalService>, magpie: Option<&LocalService>) -> bool {
    proxy.is_some_and(|l| l.probe_token().is_some())
        || magpie.is_some_and(|l| l.probe_token().is_some())
}

#[allow(clippy::too_many_arguments)]
fn net_watch_thread(
    cfg: &Config,
    names: &[String],
    initial_proxy: Vec<LocalService>,
    initial_magpie: Vec<LocalService>,
    initial_gateways: LocalGateways,
    opts: &SshOpts,
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
    refresh: Arc<AtomicBool>,
    seq_counter: Arc<AtomicU64>,
) {
    let proxy_settings = &cfg.local.proxy;
    let magpie_settings = &cfg.local.magpie;
    let n = names.len();
    let mut current_proxy: Vec<LocalService> = initial_proxy;
    let mut current_magpie: Vec<LocalService> = initial_magpie;
    let mut prev_proxy: Vec<Option<LocalService>> = vec![None; n];
    let mut prev_magpie: Vec<Option<LocalService>> = vec![None; n];
    let _ = tx.send(Msg::LocalGateways(Box::new(initial_gateways)));
    for i in 0..n {
        if let Some(p) = current_proxy.get(i) {
            prev_proxy[i] = Some(p.clone());
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(Msg::ProxyLocal(i, seq, Box::new(p.clone())));
        }
        if let Some(m) = current_magpie.get(i) {
            prev_magpie[i] = Some(m.clone());
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(Msg::MagpieLocal(i, seq, Box::new(m.clone())));
        }
    }

    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut queued: HashSet<usize> = HashSet::new();
    let mut in_flight: HashSet<usize> = HashSet::new();
    struct Pending {
        i: usize,
        handle: std::thread::JoinHandle<()>,
    }
    let mut pending: Vec<Pending> = Vec::new();

    // Baseline: every installed service on either channel is checked once.
    for i in 0..n {
        if host_needs_probe(current_proxy.get(i), current_magpie.get(i)) && queued.insert(i) {
            queue.push_back(i);
        }
    }

    while !stop.load(Ordering::Relaxed) {
        let mut k = 0;
        while k < pending.len() {
            if pending[k].handle.is_finished() {
                let p = pending.swap_remove(k);
                in_flight.remove(&p.i);
                let _ = p.handle.join();
            } else {
                k += 1;
            }
        }

        if refresh.swap(false, Ordering::Relaxed) {
            let fresh_proxy = proxy::scan_local(names, proxy_settings);
            let fresh_magpie = magpie::scan_local(names, magpie_settings);
            let gateways = magpie::check_local_gateways(proxy_settings, magpie_settings);
            let _ = tx.send(Msg::LocalGateways(Box::new(gateways)));
            for i in 0..n {
                if let Some(fresh) = fresh_proxy.get(i) {
                    if prev_proxy[i].as_ref() != Some(fresh) {
                        prev_proxy[i] = Some(fresh.clone());
                        let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = tx.send(Msg::ProxyLocal(i, seq, Box::new(fresh.clone())));
                    }
                }
                if let Some(fresh) = fresh_magpie.get(i) {
                    if prev_magpie[i].as_ref() != Some(fresh) {
                        prev_magpie[i] = Some(fresh.clone());
                        let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = tx.send(Msg::MagpieLocal(i, seq, Box::new(fresh.clone())));
                    }
                }
            }
            current_proxy = fresh_proxy;
            current_magpie = fresh_magpie;
            for i in 0..n {
                if host_needs_probe(current_proxy.get(i), current_magpie.get(i)) && queued.insert(i)
                {
                    queue.push_back(i);
                }
            }
        }

        while pending.len() < MAX_CONCURRENT_PROBES {
            let Some(i) = queue.pop_front() else {
                break;
            };
            queued.remove(&i);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if in_flight.contains(&i) {
                // A manual recheck arrived while this host's previous probe is
                // still in flight. Keep it queued and run it once that probe
                // finishes instead of silently dropping the request.
                queued.insert(i);
                queue.push_back(i);
                if queue.iter().all(|j| in_flight.contains(j)) {
                    break;
                }
                continue;
            }
            let proxy_token = current_proxy.get(i).and_then(|l| l.probe_token());
            let magpie_token = current_magpie.get(i).and_then(|l| l.probe_token());
            if proxy_token.is_none() && magpie_token.is_none() {
                continue;
            }
            let proxy_port = current_proxy.get(i).and_then(|l| l.port());
            let magpie_port = current_magpie
                .get(i)
                .and_then(|l| l.port())
                .unwrap_or_else(|| magpie_settings.port_for(&names[i]));
            let upstream_port = magpie_settings.upstream_port().unwrap_or(3425);
            in_flight.insert(i);
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(token) = proxy_token {
                let _ = tx.send(Msg::ProxyCheck(i, seq, token));
            }
            if let Some(token) = magpie_token {
                let _ = tx.send(Msg::MagpieCheck(i, seq, token));
            }
            let tx2 = tx.clone();
            let alias = names[i].clone();
            let opts2 = opts.clone();
            let remote_env = proxy_settings.remote_env.clone();
            let handle = std::thread::spawn(move || {
                let (proxy_probe, magpie_probe) = magpie::probe_net_remote(
                    &alias,
                    &opts2,
                    &remote_env,
                    proxy_port,
                    magpie_port,
                    upstream_port,
                );
                let at = chrono::Local::now().format("%H:%M:%S").to_string();
                if let Some(token) = proxy_token {
                    let _ = tx2.send(Msg::ProxyRemote(
                        i,
                        seq,
                        token,
                        Box::new(proxy_probe),
                        at.clone(),
                    ));
                }
                if let Some(token) = magpie_token {
                    let _ = tx2.send(Msg::MagpieRemote(i, seq, token, Box::new(magpie_probe), at));
                }
            });
            pending.push(Pending { i, handle });
        }

        let mut left = 100u64;
        while left > 0 && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(left.min(50)));
            left = left.saturating_sub(50);
        }
    }
}

/// Pick the legend that belongs to the active surface. A host workspace's Net
/// tab must show the proxy legend even when the underlying list view was
/// `agent`, and the Data tab gets disk thresholds instead of GPU bars.
fn legend_for(app: &App, width: usize) -> Option<StyledLine> {
    if width < 70 {
        return None;
    }
    if let Some(ws) = &app.workspace {
        return match ws.tab {
            WorkspaceTab::Overview | WorkspaceTab::Gpu => Some(render::color_legend_for(width)),
            WorkspaceTab::Data => Some(render::disk_legend()),
            WorkspaceTab::Net => Some(render::proxy_legend_for(width)),
            WorkspaceTab::Agent => Some(agent_ui::agent_legend_for(width)),
        };
    }
    match app.cfg.view {
        View::All | View::Gpu => Some(render::color_legend_for(width)),
        View::Data => Some(render::disk_legend()),
        View::Net => Some(render::proxy_legend_for(width)),
        View::Agent => Some(agent_ui::agent_legend_for(width)),
        View::Custom(_) => None,
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let width = app
        .cfg
        .width
        .map(|w| w as usize)
        .unwrap_or(area.width as usize)
        .min(area.width as usize);
    app.width = width;
    let legend = legend_for(app, width);
    let chrome_hidden = app.help_open || !modal_fingerprint(app).is_empty();
    let show_legend = legend.is_some() && !chrome_hidden;
    let notice_line = active_notice(app).map(|(msg, tone)| {
        let mut l = StyledLine::new();
        l.push(render::Seg::new(msg, tone));
        render::clip_to_width(&mut l, width);
        tui_line(&l)
    });
    let has_notice = notice_line.is_some();
    // The notice replaces the legend for its short lifetime instead of adding
    // another row: the body keeps the same height and does not jump every time
    // an operation reports back.
    let base_foot = if chrome_hidden {
        0
    } else if show_legend || has_notice {
        2
    } else {
        1
    };
    let foot_h = base_foot;
    let [title_area, body_area, foot_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(foot_h),
    ])
    .areas(area);

    let title = match app.filter_input.as_deref() {
        Some(input) => filter_title(app, input),
        None => title_line(&app.cfg, &app.hosts, width),
    };
    f.render_widget(Paragraph::new(tui_line(&title)), title_area);

    // Reserve the last column for a persistent scrollbar. The content is laid
    // out for that inner width (panels and tables included), while the title,
    // footer and modals continue to use the full terminal width.
    let scrollbar_visible = width >= 48 && area.height >= 8;
    let body_width = if scrollbar_visible {
        width.saturating_sub(1)
    } else {
        width
    };
    let (mut body, net_span) = {
        let full_width = app.width;
        app.width = body_width;
        let built = if let Some(ws) = app.workspace.clone() {
            workspace_lines(app, &ws)
        } else if app.cfg.view == View::Net {
            app.clamp_net_selection();
            let view =
                render::build_net_view(&app.hosts, &app.cfg, body_width, Some(app.net_selected));
            (view.lines, view.selected)
        } else if app.cfg.view == View::Agent {
            let n = app.visible_host_indices().len();
            if n > 0 && app.agent_selected >= n {
                app.agent_selected = n - 1;
            }
            let sel = if n == 0 {
                None
            } else {
                Some(app.agent_selected)
            };
            let view = agent_ui::build_agent_view(&app.hosts, &app.cfg, body_width, sel);
            (view.lines, view.selected)
        } else {
            (
                render::build(
                    app.cfg.view,
                    &app.hosts,
                    &app.cfg,
                    app.roles,
                    body_width,
                    app.sort_free,
                    &app.stable,
                    app.total_mib,
                ),
                None,
            )
        };
        app.width = full_width;
        built
    };
    if app.workspace.is_none()
        && matches!(app.cfg.view, View::All | View::Gpu)
        && !(app.cfg.view == View::Gpu && app.cfg.free_rank)
    {
        if let Some(alias) = app.selected_host_alias() {
            if let Some(pos) = body
                .iter()
                .position(|l| l.host_marker.as_deref() == Some(alias.as_str()))
            {
                body[pos].highlight = true;
                if let Some(first) = body[pos].segs.first_mut() {
                    if first.text == "▌ " {
                        first.text = "▸ ".into();
                    } else if first.text == "offline " {
                        first.text = "▸ offline ".into();
                    }
                }
                if app.host_scroll {
                    app.scroll = pos.min(u16::MAX as usize) as u16;
                    app.host_scroll = false;
                }
            }
        }
    }
    let lines: Vec<Line> = body
        .iter()
        .map(|l| {
            let mut line = tui_line(l);
            if l.highlight {
                let used: usize = l.segs.iter().map(|s| s.width()).sum();
                if used < body_width {
                    line.spans.push(Span::raw(" ".repeat(body_width - used)));
                }
                let style = if let Some(bg) = app.highlight_bg {
                    Style::default().bg(bg)
                } else {
                    // No reliable terminal colours: underline is the safe,
                    // theme-aware fallback; the ▸ marker still identifies it.
                    Style::default().add_modifier(Modifier::UNDERLINED)
                };
                line = line.style(style);
            }
            line
        })
        .collect();
    let max_scroll = (lines.len() as u16).saturating_sub(body_area.height);
    if let Some((start, end)) = net_span {
        let height = body_area.height as usize;
        if height > 0 {
            let top = app.scroll as usize;
            if start < top {
                app.scroll = start.min(u16::MAX as usize) as u16;
            } else if end > top + height {
                app.scroll = end.saturating_sub(height).min(u16::MAX as usize) as u16;
            }
        }
    }
    if app.scroll > max_scroll {
        app.scroll = max_scroll;
    }
    let content_len = lines.len();
    let para = Paragraph::new(lines).scroll((app.scroll, 0));
    f.render_widget(para, body_area);
    if scrollbar_visible && max_scroll > 0 {
        let bar_area = Rect {
            x: body_area.x + body_width as u16,
            y: body_area.y,
            width: 1,
            height: body_area.height,
        };
        let mut state = ScrollbarState::new(content_len)
            .position(app.scroll as usize)
            .viewport_content_length(body_area.height as usize);
        let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("↑"))
            .end_symbol(Some("↓"))
            .track_symbol(Some("│"))
            .thumb_symbol("█")
            .thumb_style(style(Tone::Accent))
            .track_style(style(Tone::Faint))
            .begin_style(style(Tone::Dim))
            .end_style(style(Tone::Dim));
        f.render_stateful_widget(bar, bar_area, &mut state);
    }

    if !chrome_hidden {
        let mut foot = Vec::new();
        if let Some(notice) = notice_line {
            foot.push(notice);
        } else if show_legend {
            if let Some(legend) = legend {
                foot.push(tui_line(&legend));
            }
        }
        foot.push(tui_line(&footer(app)));
        let foot_style = app
            .footer_bg
            .map(|bg| Style::default().bg(bg))
            .unwrap_or_default();
        f.render_widget(Paragraph::new(foot).style(foot_style), foot_area);
    }

    *app.modal_copy.borrow_mut() = None;
    crate::ext::get().draw(f, app, area);
    let mv = ModalView {
        scroll: app.modal_scroll,
        max: &app.modal_scroll_max,
        copy: &app.modal_copy,
    };
    if let Some(confirm) = &app.net_confirm {
        draw_confirm(f, area, confirm, mv);
    }
    if let Some(busy) = &app.net_busy {
        draw_busy(f, area, busy, mv);
    }
    if let Some(confirm) = &app.agent_confirm {
        draw_agent_confirm(f, area, confirm, app, mv);
    }
    if let Some(picker) = &app.agent_model_picker {
        draw_agent_model_picker(f, area, picker, app, mv);
    }
    if let Some(menu) = &app.agent_key_menu {
        draw_agent_key_menu(f, area, menu, app, mv);
    }
    if let Some(c) = &app.agent_tui_confirm {
        draw_agent_tui_confirm(f, area, c, mv);
    }
    if let Some(c) = &app.agent_update_confirm {
        draw_agent_update_confirm(f, area, c, app, mv);
    }
    if let Some(panel) = &app.harness_proxy_panel {
        draw_harness_proxy_panel(f, area, panel, app, mv);
    }
    if let Some(c) = &app.harness_proxy_confirm {
        draw_harness_proxy_confirm(f, area, c, mv);
    }
    if let Some(report) = &app.agent_report {
        draw_agent_report(f, area, report, mv);
    }
    if let Some(busy) = &app.agent_busy {
        draw_agent_busy(f, area, busy, mv);
    }
    if app.help_open {
        let tab = app.workspace.as_ref().map(|w| w.tab);
        let extra_help = match tab {
            Some(t) => crate::ext::get().workspace_help(app, t),
            None => crate::ext::get().view_help(app.cfg.view),
        };
        let body: Vec<Line<'static>> = keys::help_lines(
            app.cfg.view,
            app.cfg.free_rank,
            tab,
            &extra_help,
            width.saturating_sub(4).clamp(24, 96).saturating_sub(2),
        )
        .iter()
        .map(tui_line)
        .collect();
        let footer = modal_line(vec![(
            "↑↓ / PgUp PgDn scroll · Esc close · Ctrl-C copy · q quit",
            Tone::Accent,
        )]);
        let title = match tab {
            Some(t) => format!("help · {}", t.label()),
            None => "help".into(),
        };
        draw_lines_modal(f, area, title, body, Some(footer), mv);
    }
    let _ = mv;
}

fn workspace_loading_line(probing: bool) -> StyledLine {
    let mut l = StyledLine::new();
    l.push(render::Seg::new("  resources  ", Tone::Dim));
    l.push(render::Seg::new(
        if probing {
            "probing host resources…"
        } else {
            "no resource sample yet · press r"
        },
        Tone::Dim,
    ));
    l
}

fn workspace_resource_lines(app: &App, host: &Host, idx: usize) -> Vec<StyledLine> {
    if host.online {
        return Vec::new();
    }
    if host.tried {
        return vec![render::workspace_offline_line(host, app.width)];
    }
    let inflight = app
        .workspace_probe_inflight
        .get(idx)
        .copied()
        .unwrap_or(false);
    vec![workspace_loading_line(inflight || app.workspace_probe_due)]
}

fn workspace_lines(app: &App, ws: &AgentWorkspace) -> (Vec<StyledLine>, Option<(usize, usize)>) {
    let Some(host) = app.hosts.get(ws.idx) else {
        return (Vec::new(), None);
    };
    let (mut lines, span) = match ws.tab {
        WorkspaceTab::Overview => {
            let mut lines = vec![
                agent_ui::workspace_header(host, ws.tab, app.width),
                StyledLine::new(),
            ];
            if host.online {
                let cards = render::workspace_stat_cards(host, &app.cfg, app.width);
                if !cards.is_empty() {
                    lines.extend(cards);
                    lines.push(StyledLine::new());
                }
                lines.push(render::section_heading("status", app.width));
                let readiness = status::host_readiness(host, &app.cfg);
                lines.extend(status::wrap_labelled("status", readiness.segs, app.width));
                for w in &readiness.warnings {
                    lines.extend(status::wrap_labelled(
                        "! note",
                        vec![render::Seg::new(w.clone(), Tone::Yellow)],
                        app.width,
                    ));
                }
                if !agent_ui::local_gateways_ok(&app.cfg) {
                    let mut local = agent_ui::local_gateways_line(&app.cfg);
                    agent_ui::clip_lines(std::slice::from_mut(&mut local), app.width);
                    lines.push(local);
                }
                lines.push(StyledLine::new());

                lines.push(render::section_heading("host", app.width));
                lines.extend(render::workspace_host_lines(
                    host, &app.cfg, app.roles, app.width,
                ));
                lines.push(StyledLine::new());

                if let Some((heading, extra_lines)) =
                    crate::ext::get().workspace_overview(app, host, app.width)
                {
                    if !extra_lines.is_empty() {
                        lines.push(render::section_heading(&heading, app.width));
                        lines.extend(extra_lines);
                        lines.push(StyledLine::new());
                    }
                }

                let agent_lines =
                    agent_ui::build_workspace_overview_agent(host, &app.cfg, app.width);
                if !agent_lines.is_empty() {
                    lines.push(render::section_heading("agent", app.width));
                    lines.extend(agent_lines);
                }
            } else {
                lines.push(render::section_heading("status", app.width));
                lines.extend(workspace_resource_lines(app, host, ws.idx));
                let agent_lines =
                    agent_ui::build_workspace_overview_agent(host, &app.cfg, app.width);
                if !agent_lines.is_empty() {
                    lines.push(StyledLine::new());
                    lines.push(render::section_heading("agent", app.width));
                    lines.extend(agent_lines);
                }
            }
            (lines, None)
        }
        WorkspaceTab::Gpu => {
            let mut lines = vec![
                agent_ui::workspace_header(host, ws.tab, app.width),
                StyledLine::new(),
                render::section_heading("gpu", app.width),
            ];
            if host.online {
                lines.push(render::workspace_gpu_summary_line(
                    host,
                    &app.cfg,
                    app.total_mib,
                ));
                if !host.gpus.is_empty() || (app.cfg.procs && !host.procs.is_empty()) {
                    lines.push(StyledLine::new());
                    lines.extend(render::build_workspace_gpu(
                        host,
                        &app.cfg,
                        app.width,
                        app.sort_free,
                        &app.stable,
                    ));
                }
            } else {
                lines.extend(workspace_resource_lines(app, host, ws.idx));
            }
            (lines, None)
        }
        WorkspaceTab::Data => {
            let mut lines = vec![
                agent_ui::workspace_header(host, ws.tab, app.width),
                StyledLine::new(),
                render::section_heading("storage", app.width),
            ];
            if host.online {
                lines.extend(render::build_workspace_data(host, app.roles, app.width));
            } else {
                lines.extend(workspace_resource_lines(app, host, ws.idx));
            }
            (lines, None)
        }
        WorkspaceTab::Net => {
            let mut lines = vec![
                agent_ui::workspace_header(host, ws.tab, app.width),
                StyledLine::new(),
                render::section_heading("network", app.width),
                StyledLine::new(),
            ];
            let view = render::build_workspace_net(
                host,
                &app.cfg,
                app.width,
                Some(
                    ws.selected_channel
                        .min(NetChannel::ALL.len().saturating_sub(1)),
                ),
            );
            let offset = lines.len();
            lines.extend(view.lines);
            (lines, view.selected.map(|(s, e)| (s + offset, e + offset)))
        }
        WorkspaceTab::Agent => {
            let key_label = app.agent_key.as_ref().map(|k| k.label.clone());
            agent_ui::build_workspace_agent(
                host,
                &app.cfg,
                app.width,
                ws.tab,
                ws.selected_agent,
                &app.agent_checked,
                &app.agent_models,
                key_label.as_deref(),
            )
        }
    };
    agent_ui::clip_lines(&mut lines, app.width);
    (lines, span)
}

pub fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn draw_confirm(f: &mut Frame, area: Rect, confirm: &NetConfirm, mv: ModalView<'_>) {
    let plan = &confirm.plan;
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("current  ", style(Tone::Dim)),
        Span::styled(plan.current.clone(), style(Tone::Bold)),
    ]));
    if let Some(port) = plan.port {
        let mut spans = vec![
            Span::styled("port     ", style(Tone::Dim)),
            Span::styled(format!(":{port}"), style(Tone::Bold)),
        ];
        if let Some(note) = &plan.port_note {
            spans.push(Span::styled(format!("  ·  {note}"), style(Tone::Dim)));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled("steps", style(Tone::Dim))));
    for (i, step) in plan.steps.iter().enumerate() {
        lines.push(Line::from(Span::styled(
            format!("  {}. {step}", i + 1),
            style(Tone::Plain),
        )));
    }
    if let Some(warning) = &plan.warning {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("! {warning}"),
            style(Tone::Yellow),
        )));
    }
    let footer = modal_line(vec![("Enter confirm  ·  Esc cancel", Tone::Accent)]);
    draw_lines_modal(
        f,
        area,
        format!(
            "{} · {} · {}",
            confirm.channel.label(),
            plan.title,
            confirm.alias
        ),
        lines,
        Some(footer),
        mv,
    );
}

fn draw_busy(f: &mut Frame, area: Rect, busy: &NetBusy, mv: ModalView<'_>) {
    let frames = ['|', '/', '-', '\\'];
    let frame = frames[((busy.started.elapsed().as_millis() / 120) as usize) % frames.len()];
    let lines = vec![
        Line::from(vec![
            Span::styled(format!("{} · ", busy.channel.label()), style(Tone::Dim)),
            Span::styled(busy.action.verb(), style(Tone::Bold)),
            Span::styled(format!("  {}", busy.alias), style(Tone::Bold)),
        ]),
        Line::default(),
        Line::from(Span::styled(
            "running in background · applying changes and verifying",
            style(Tone::Dim),
        )),
        Line::from(Span::styled(
            format!("{frame} waiting for the real end-to-end check"),
            style(Tone::Accent),
        )),
        Line::from(Span::styled(
            "Esc stays locked until this finishes; Ctrl-C copies this page; q quits",
            style(Tone::Dim),
        )),
    ];
    let footer = modal_line(vec![("Esc locked · Ctrl-C copy · q quit", Tone::Dim)]);
    draw_lines_modal(
        f,
        area,
        format!("{} operation", busy.channel.label()),
        lines,
        Some(footer),
        mv,
    );
}

#[derive(Clone, Copy)]
pub struct ModalView<'a> {
    pub scroll: u16,
    pub max: &'a Cell<u16>,
    pub copy: &'a RefCell<Option<(String, usize)>>,
}

pub fn wrapped_height(lines: &[Line<'static>], inner_w: usize) -> usize {
    // Word-wrap can produce more rows than ceil(text_width / inner_w) because
    // it never splits words at a boundary. Simulate the greedy word wrap so
    // the last modal rows are reachable with End/PgDn.
    let width = inner_w.max(1);
    lines
        .iter()
        .map(|line| {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            if text.is_empty() {
                return 1;
            }
            let trimmed = text.trim_start_matches(' ');
            let leading = text[..text.len() - trimmed.len()].width();
            let words: Vec<&str> = trimmed.split_whitespace().collect();
            if words.is_empty() {
                return 1;
            }
            let min_rows = (leading
                + words.iter().map(|w| w.width()).sum::<usize>()
                + words.len().saturating_sub(1))
            .div_ceil(width)
            .max(1);
            let mut rows = 1usize;
            let mut col = leading.min(width);
            for (i, word) in words.iter().enumerate() {
                let mut w = word.width();
                let sep = usize::from(i > 0);
                if col > 0 && col + sep + w > width {
                    rows += 1;
                    col = 0;
                } else if col > 0 {
                    col += sep;
                }
                while w > width {
                    rows += 1;
                    w -= width;
                }
                if col + w > width {
                    rows += 1;
                    col = 0;
                }
                col += w;
            }
            rows.max(min_rows)
        })
        .sum()
}

/// Shared modal renderer. The body scrolls; the footer key hints stay pinned
/// at the bottom and are never pushed off-screen by long confirmations,
/// manual-continuation guides or reports. `PgUp`/`PgDn` scroll when the body
/// overflows, and the title shows `more ↑/↓` so clipped content is obvious.
pub fn draw_lines_modal(
    f: &mut Frame,
    area: Rect,
    title: String,
    lines: Vec<Line<'static>>,
    footer: Option<Line<'static>>,
    mv: ModalView<'_>,
) {
    *mv.copy.borrow_mut() = Some(modal_copy_text(&title, &lines));
    let modal_w = area
        .width
        .saturating_sub(4)
        .clamp(24, 96)
        .min(area.width.max(1));
    let content_w = modal_w.saturating_sub(2).max(1) as usize;
    let body_rows = wrapped_height(&lines, content_w);
    let footer_rows = footer
        .as_ref()
        .map(|f| wrapped_height(std::slice::from_ref(f), content_w).min(3))
        .unwrap_or(0);
    let desired = body_rows + footer_rows + 2;
    let modal_h = desired.min(area.height.max(1) as usize).max(1) as u16;
    let inner_h = modal_h.saturating_sub(2) as usize;
    let footer_h = footer_rows.min(inner_h);
    let body_h = inner_h.saturating_sub(footer_h);
    let max_scroll = body_rows.saturating_sub(body_h).min(u16::MAX as usize) as u16;
    mv.max.set(max_scroll);
    let scroll = mv.scroll.min(max_scroll);
    let indicator = match (scroll > 0, scroll < max_scroll) {
        (false, true) => " · more ↓ (PgDn)",
        (true, true) => " · more ↑↓ (PgUp/PgDn)",
        (true, false) => " · more ↑ (PgUp)",
        (false, false) => "",
    };
    let rect = centered_rect(area, modal_w, modal_h);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(style(Tone::Accent))
        .title(Span::styled(
            format!(" {title}{indicator} "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    f.render_widget(block, rect);
    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
    };
    if body_h > 0 && inner.height > 0 {
        let body_area = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: body_h.min(inner.height as usize) as u16,
        };
        let para = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0));
        f.render_widget(para, body_area);
    }
    if let (Some(footer), true) = (footer, footer_h > 0 && inner.height > 0) {
        let footer_area = Rect {
            x: inner.x,
            y: inner.y + inner.height.saturating_sub(footer_h as u16),
            width: inner.width,
            height: footer_h.min(inner.height as usize) as u16,
        };
        let para = Paragraph::new(vec![footer]).wrap(Wrap { trim: false });
        f.render_widget(para, footer_area);
    }
}

pub fn modal_line(segs: Vec<(&str, Tone)>) -> Line<'static> {
    Line::from(
        segs.into_iter()
            .map(|(t, tone)| Span::styled(t.to_string(), style(tone)))
            .collect::<Vec<_>>(),
    )
}

/// One modal body line as plain text for Ctrl-C: selection markers are
/// screen-only chrome and stripped, everything else keeps its spacing.
fn modal_copy_line(line: &Line<'_>) -> String {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let trimmed = text.trim_start_matches(' ');
    let indent = text.len() - trimmed.len();
    let cleaned = if let Some(rest) = trimmed.strip_prefix("▸ ") {
        format!("{}{}", &text[..indent], rest)
    } else {
        text
    };
    cleaned
        .trim_end()
        .trim_end_matches('▏')
        .trim_end()
        .to_string()
}

/// Plain text for the topmost modal (title + body, without key-hint footer).
fn modal_copy_text(title: &str, lines: &[Line<'_>]) -> (String, usize) {
    let mut out = String::new();
    if !title.trim().is_empty() {
        out.push_str(title.trim());
        out.push_str("\n\n");
    }
    let mut count = 0usize;
    for line in lines {
        let text = modal_copy_line(line);
        if text.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&text);
            out.push('\n');
            count += 1;
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    (out, count)
}

fn draw_agent_confirm(
    f: &mut Frame,
    area: Rect,
    confirm: &AgentConfirm,
    app: &App,
    mv: ModalView<'_>,
) {
    let Some(host) = app.hosts.get(confirm.idx) else {
        return;
    };
    let alias = host.label();
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::default());
    match &app.agent_key {
        Some(k) => {
            lines.push(modal_line(vec![
                ("key      ", Tone::Dim),
                (&k.label, Tone::Accent),
            ]));
        }
        None => {
            lines.push(modal_line(vec![
                ("key      ", Tone::Dim),
                ("keep the existing remote gateway key", Tone::Plain),
            ]));
        }
    }
    let proxy = agent_ui::usable_proxy_port(host, &app.cfg);
    let route = match proxy {
        Some(p) => format!("proxy-first via 127.0.0.1:{p} on the remote, direct fallback"),
        None => {
            "no proxy confirmed yet (rechecked before start; direct if unavailable)".to_string()
        }
    };
    lines.push(modal_line(vec![
        ("network  ", Tone::Dim),
        (&route, Tone::Plain),
    ]));
    let tunnel_port = host
        .magpie
        .as_ref()
        .map(|m| m.tunnel_port(&app.cfg.local.magpie, &alias))
        .unwrap_or_else(|| app.cfg.local.magpie.port_for(&alias));
    let tunnel_reachable = host
        .magpie
        .as_ref()
        .and_then(|m| m.remote.last.as_ref())
        .is_some_and(|p| p.tunnel_reachable());
    let tunnel_label = format!("{}.{}", app.cfg.local.magpie.label, alias);
    let tunnel = if tunnel_reachable {
        format!("already reachable on 127.0.0.1:{tunnel_port}; no tunnel LaunchAgent/file changes")
    } else {
        match host.magpie.as_ref().map(|m| m.local.status) {
            Some(proxy::LocalStatus::Running) => format!(
                "repair/restart local LaunchAgent {tunnel_label} for 127.0.0.1:{tunnel_port} (wrapper/plist may be rewritten; remote Magpie untouched)"
            ),
            _ => format!(
                "install/start local LaunchAgent {tunnel_label} for 127.0.0.1:{tunnel_port} (wrapper/plist under ~/.local; remote Magpie untouched)"
            ),
        }
    };
    lines.push(modal_line(vec![
        ("tunnel   ", Tone::Dim),
        (&tunnel, Tone::Plain),
    ]));
    lines.push(Line::default());
    lines.push(Line::from(Span::styled("checked agents", style(Tone::Dim))));
    let mut any = false;
    let default_model = host
        .agent
        .as_ref()
        .and_then(|s| s.last.as_ref())
        .and_then(|p| p.default_model());
    let rows = host
        .agent
        .as_ref()
        .and_then(|s| s.last.as_ref())
        .map(|p| p.rows_or_core())
        .unwrap_or_else(agent::core_agent_rows);
    for row in &rows {
        if !app.agent_checked.contains(&row.id) {
            continue;
        }
        any = true;
        let id = row.id.as_str();
        let name = agent_ui::row_display_name(row);
        let model = match app.agent_models.get(id) {
            Some(m) => m.clone(),
            None => match &default_model {
                Some(d) => format!("default → {d}"),
                None => "default (from provider after refresh)".into(),
            },
        };
        let action = if row.installed {
            format!("wire {model}")
        } else if id == "agy" || !agent::is_core_agent(id) {
            "manual install only (reported as failed, nothing installed)".into()
        } else {
            format!("install, then wire {model}")
        };
        lines.push(modal_line(vec![
            ("  [x] ", Tone::Accent),
            (name, Tone::Bold),
            (&format!("  {action}"), Tone::Plain),
        ]));
    }
    if !any {
        lines.push(modal_line(vec![(
            "  none — converge Magpie, daemon and provider mac only; harness routes stay untouched",
            Tone::Plain,
        )]));
    } else {
        lines.push(modal_line(vec![(
            "  unchecked harnesses keep their current native or Magpie route",
            Tone::Dim,
        )]));
    }
    let proxy_eligible: Vec<String> = rows
        .iter()
        .filter(|r| {
            app.agent_checked.contains(&r.id)
                && !r.installed
                && harness_proxy::supports_install_proxy(&r.id)
        })
        .map(|r| harness_proxy::display_name(&r.id).to_string())
        .collect();
    if !proxy_eligible.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "harness proxy for newly installed agents",
            style(Tone::Dim),
        )));
        lines.push(modal_line(vec![
            (
                if confirm.install_proxy {
                    "  [x] "
                } else {
                    "  [ ] "
                },
                if confirm.install_proxy {
                    Tone::Accent
                } else {
                    Tone::Dim
                },
            ),
            ("also configure harness proxy after install: ", Tone::Plain),
            (&proxy_eligible.join(", "), Tone::Bold),
            ("   p toggle", Tone::Dim),
        ]));
        lines.push(modal_line(vec![(
            "      writes only managed harness proxy config after the agents are installed; no tunnel health check; port from remote proxy.env or local tunnel; backups kept",
            Tone::Dim,
        )]));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled("steps", style(Tone::Dim))));
    let steps = [
        "ensure the Magpie tunnel only if it is not already reachable (see tunnel detail above)",
        "if Magpie is missing: download and execute the vendor's official https installer (TLS 1.2+); not reviewed/pinned by remote-state",
        "install/refresh the user daemon with deliberate PATH and proxy env if needed",
        "add or point remote provider mac at the tunnel port, set key via stdin if needed, refresh models",
        "install/wire only checked harnesses; missing CLIs run the vendor installer/package manager, unchecked rows stay untouched",
        "re-probe and report every step; partial failures are listed and completed steps are not rolled back",
    ];
    for (i, step) in steps.iter().enumerate() {
        lines.push(modal_line(vec![(
            &format!("  {}. {step}", i + 1),
            Tone::Plain,
        )]));
    }
    if !proxy_eligible.is_empty() && confirm.install_proxy {
        lines.push(modal_line(vec![(
            "  7. after successful install, write managed harness proxy config for the newly installed agents (no tunnel health check; backups kept)",
            Tone::Plain,
        )]));
    }
    lines.push(Line::default());
    lines.push(modal_line(vec![(
        "network downloads use https only with TLS 1.2+; Apply is not transactional and retry is idempotent",
        Tone::Dim,
    )]));
    let footer = modal_line(vec![(
        if proxy_eligible.is_empty() {
            "Enter apply  ·  Esc cancel"
        } else {
            "Enter apply  ·  p toggle proxy prompt  ·  Esc cancel"
        },
        Tone::Accent,
    )]);
    draw_lines_modal(f, area, format!("apply · {alias}"), lines, Some(footer), mv);
}

fn harness_state_visual(state: &harness_proxy::ProxyRowState) -> (&'static str, Tone, String) {
    use harness_proxy::ProxyRowState as S;
    match state {
        S::Configured => ("✓", Tone::Green, "configured".into()),
        S::NotConfigured => ("–", Tone::Dim, "not configured".into()),
        S::Differs(d) => ("~", Tone::Yellow, format!("differs: {d}")),
        S::Custom(d) => ("~", Tone::Yellow, format!("custom: {d}")),
        S::Warning(w) => ("!", Tone::Yellow, format!("warning: {w}")),
        S::Conflict(c) => ("✗", Tone::Red, format!("conflict: {c}")),
    }
}

fn draw_harness_proxy_panel(
    f: &mut Frame,
    area: Rect,
    panel: &HarnessProxyPanel,
    app: &App,
    mv: ModalView<'_>,
) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let local_hint = app.hosts.get(panel.idx).and_then(harness_local_port);
    let env_rel = harness_proxy::safe_env_rel(&app.cfg.local.proxy.remote_env);
    let env_label = format!("~/{env_rel}");
    let failed = panel.probe.as_ref().is_some_and(|p| p.ssh_error.is_some());
    match &panel.probe {
        None if panel.loading => {
            lines.push(modal_line(vec![
                ("checking  ", Tone::Dim),
                ("reading remote proxy config (read-only)…", Tone::Accent),
            ]));
        }
        None => {
            lines.push(modal_line(vec![(
                "no proxy probe result yet · press r to recheck",
                Tone::Yellow,
            )]));
        }
        Some(p) if p.ssh_error.is_some() => {
            lines.push(modal_line(vec![
                ("ssh error ", Tone::Dim),
                (p.ssh_error.as_deref().unwrap_or("unknown error"), Tone::Red),
            ]));
            lines.push(modal_line(vec![(
                "remote proxy state is unknown; fix SSH and press r to recheck",
                Tone::Yellow,
            )]));
        }
        Some(p) => {
            let port = p.target_port(local_hint);
            let source = if p.proxy_env_port.is_some() {
                format!("remote {env_label}")
            } else if local_hint.is_some() {
                "local tunnel LaunchAgent fallback".to_string()
            } else {
                "none".to_string()
            };
            match port {
                Some(port) => lines.push(modal_line(vec![
                    ("target   ", Tone::Dim),
                    (&format!("http://127.0.0.1:{port}"), Tone::Bold),
                    (&format!("  ({source})"), Tone::Dim),
                ])),
                None => lines.push(modal_line(vec![
                    ("target   ", Tone::Dim),
                    ("none", Tone::Yellow),
                    (
                        &format!(
                            " — no port in {env_label} or local tunnel; set/update will fail, removal still works"
                        ),
                        Tone::Dim,
                    ),
                ])),
            }
            lines.push(modal_line(vec![
                ("check    ", Tone::Dim),
                (
                    "read-only probe; tunnel reachability is not a precondition",
                    Tone::Dim,
                ),
            ]));
            lines.push(Line::default());
            for (i, id) in harness_proxy::IDS.iter().enumerate() {
                let selected = i == panel.selected.min(harness_proxy::IDS.len() - 1);
                let state = harness_proxy::row_state(id, p, port, local_hint);
                let (glyph, tone, status) = harness_state_visual(&state);
                let name = harness_proxy::display_name(id);
                let kind = harness_proxy::kind_label(id);
                let target = harness_proxy::target_label(id, p.codex_home_custom);
                let set_on = panel.set.contains(*id);
                let rm_on = panel.remove.contains(*id);
                let marker = if selected { "▸ " } else { "  " };
                lines.push(modal_line(vec![
                    (marker, Tone::Accent),
                    (glyph, tone),
                    (" ", Tone::Plain),
                    (
                        &format!("{:<12}", name),
                        if selected { Tone::Bold } else { Tone::Plain },
                    ),
                    ("  ", Tone::Faint),
                    (&format!("{:<8}", kind), Tone::Dim),
                    ("  ", Tone::Faint),
                    (&format!("{:<27}", target), Tone::Plain),
                    ("  ", Tone::Faint),
                    (
                        if set_on { "[x] set" } else { "[ ] set" },
                        if set_on { Tone::Accent } else { Tone::Dim },
                    ),
                    ("  ", Tone::Faint),
                    (
                        if rm_on { "[x] remove" } else { "[ ] remove" },
                        if rm_on { Tone::Accent } else { Tone::Dim },
                    ),
                ]));
                lines.push(modal_line(vec![
                    ("        ", Tone::Dim),
                    (glyph, tone),
                    (" ", tone),
                    (&status, tone),
                ]));
                if let Some(note) = harness_proxy::row_note(id, p) {
                    lines.push(modal_line(vec![
                        ("        ", Tone::Dim),
                        ("note: ", Tone::Dim),
                        (&note, Tone::Dim),
                    ]));
                }
            }
            lines.push(Line::default());
            lines.push(modal_line(vec![(
                "set/update writes only managed harness proxy config; x reverts only managed entries; backups stay on the remote",
                Tone::Dim,
            )]));
        }
    }
    let footer_text = if panel.loading {
        "Esc close"
    } else if failed {
        "r recheck · Esc close"
    } else {
        "↑↓ row · Space set/update · x remove · r recheck · Enter review · Esc close"
    };
    let footer = modal_line(vec![(footer_text, Tone::Accent)]);
    draw_lines_modal(
        f,
        area,
        format!("harness proxy · {}", panel.alias),
        lines,
        Some(footer),
        mv,
    );
}

fn first_claude_proxy(probe: &harness_proxy::HarnessProxyProbe) -> Option<&str> {
    ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
        .iter()
        .find_map(|k| probe.claude_env.get(*k).map(String::as_str))
}

fn draw_harness_proxy_confirm(
    f: &mut Frame,
    area: Rect,
    c: &HarnessProxyConfirm,
    mv: ModalView<'_>,
) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(modal_line(vec![
        ("host     ", Tone::Dim),
        (&c.alias, Tone::Bold),
    ]));
    match (c.port, c.set.is_empty()) {
        (Some(port), false) => lines.push(modal_line(vec![
            ("port     ", Tone::Dim),
            (&format!("http://127.0.0.1:{port}"), Tone::Bold),
            (&format!("  ({})", c.port_source), Tone::Dim),
        ])),
        (Some(port), true) => lines.push(modal_line(vec![
            ("port     ", Tone::Dim),
            (&format!("http://127.0.0.1:{port}"), Tone::Plain),
            ("  (not needed for removal)", Tone::Dim),
        ])),
        (None, _) => lines.push(modal_line(vec![
            ("port     ", Tone::Dim),
            ("none needed for removal", Tone::Dim),
        ])),
    }
    lines.push(modal_line(vec![
        ("check    ", Tone::Dim),
        (
            "no tunnel health/reachability check before writing; only configured ports are used",
            Tone::Dim,
        ),
    ]));
    lines.push(Line::default());
    let url = format!("http://127.0.0.1:{}", c.port.unwrap_or(0));
    if !c.set.is_empty() {
        lines.push(Line::from(Span::styled(
            "configure / update",
            style(Tone::Dim),
        )));
        for id in &c.set {
            match id.as_str() {
                "codex" => {
                    let target = harness_proxy::target_label("codex", c.probe.codex_home_custom);
                    let old_http = c.probe.codex_http.as_deref().unwrap_or("(unset)");
                    let old_https = c.probe.codex_https.as_deref().unwrap_or("(unset)");
                    let old_no = c.probe.codex_no.as_deref().unwrap_or("(unset)");
                    lines.push(modal_line(vec![
                        ("  Codex · ", Tone::Bold),
                        (&target, Tone::Plain),
                    ]));
                    lines.push(modal_line(vec![
                        ("    HTTP_PROXY  ", Tone::Dim),
                        (old_http, Tone::Plain),
                        (" → ", Tone::Dim),
                        (&url, Tone::Accent),
                    ]));
                    lines.push(modal_line(vec![
                        ("    HTTPS_PROXY ", Tone::Dim),
                        (old_https, Tone::Plain),
                        (" → ", Tone::Dim),
                        (&url, Tone::Accent),
                    ]));
                    lines.push(modal_line(vec![
                        ("    NO_PROXY    ", Tone::Dim),
                        (old_no, Tone::Plain),
                        (" → ", Tone::Dim),
                        (harness_proxy::NO_PROXY_CANON, Tone::Accent),
                    ]));
                    lines.push(modal_line(vec![(
                        "    update first matching key line in place and drop duplicates; append marker block only for missing keys; mode 600",
                        Tone::Dim,
                    )]));
                }
                "agy" => {
                    let env_label = format!("~/{}", c.proxy_env_rel);
                    lines.push(modal_line(vec![
                        ("  agy · ", Tone::Bold),
                        ("~/.bashrc managed agy() wrapper block", Tone::Plain),
                    ]));
                    lines.push(modal_line(vec![
                        ("    sources ", Tone::Dim),
                        (&env_label, Tone::Plain),
                        (
                            " in a subshell, unsets all_proxy/ALL_PROXY, execs real agy via type -P; port follows proxy.env",
                            Tone::Dim,
                        ),
                    ]));
                    if let Some(conflict) = &c.probe.agy_conflict {
                        lines.push(modal_line(vec![
                            ("    ! ", Tone::Red),
                            (
                                &format!(
                                    "conflict: {conflict} — script refuses until resolved in ~/.bashrc"
                                ),
                                Tone::Red,
                            ),
                        ]));
                    }
                    lines.push(modal_line(vec![(
                        "    caveat: new/resourced interactive bash only; IDE/Orca/ssh command launchers bypass it; restart an active `agy server` manually",
                        Tone::Dim,
                    )]));
                }
                "claude" => {
                    let old = first_claude_proxy(&c.probe).unwrap_or("(unset)");
                    let old_no = c
                        .probe
                        .claude_env
                        .get("NO_PROXY")
                        .or_else(|| c.probe.claude_env.get("no_proxy"))
                        .map(String::as_str)
                        .unwrap_or("(unset)");
                    lines.push(modal_line(vec![
                        ("  Claude Code · ", Tone::Bold),
                        ("~/.claude/settings.json env", Tone::Plain),
                    ]));
                    lines.push(modal_line(vec![
                        (
                            "    HTTP_PROXY / HTTPS_PROXY / http_proxy / https_proxy: ",
                            Tone::Dim,
                        ),
                        (old, Tone::Plain),
                        (" → ", Tone::Dim),
                        (&url, Tone::Accent),
                    ]));
                    lines.push(modal_line(vec![
                        ("    NO_PROXY / no_proxy: ", Tone::Dim),
                        (old_no, Tone::Plain),
                        (" → ", Tone::Dim),
                        (harness_proxy::NO_PROXY_CANON, Tone::Accent),
                    ]));
                    lines.push(modal_line(vec![(
                        "    merge env keys only; other settings/env keys preserved; invalid JSON left untouched; mode preserved",
                        Tone::Dim,
                    )]));
                }
                _ => {}
            }
        }
    }
    if !c.remove.is_empty() {
        if !c.set.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            "remove / revert (managed entries only)",
            style(Tone::Dim),
        )));
        for id in &c.remove {
            match id.as_str() {
                "codex" => {
                    let target = harness_proxy::target_label("codex", c.probe.codex_home_custom);
                    lines.push(modal_line(vec![
                        ("  Codex · ", Tone::Bold),
                        (&target, Tone::Plain),
                        (": drop the managed marker block and canonical loopback HTTP proxy / NO_PROXY lines; custom values untouched", Tone::Plain),
                    ]));
                }
                "agy" => {
                    lines.push(modal_line(vec![
                        ("  agy · ", Tone::Bold),
                        ("~/.bashrc", Tone::Plain),
                        (
                            ": remove the managed agy() wrapper block only; rest of file untouched",
                            Tone::Plain,
                        ),
                    ]));
                }
                "claude" => {
                    lines.push(modal_line(vec![
                        ("  Claude Code · ", Tone::Bold),
                        ("~/.claude/settings.json", Tone::Plain),
                        (": remove canonical managed proxy keys from env only; custom values and other fields untouched", Tone::Plain),
                    ]));
                }
                _ => {}
            }
        }
    }
    let touches_codex = c.set.iter().chain(c.remove.iter()).any(|id| id == "codex");
    if touches_codex {
        lines.push(Line::default());
        if c.restart_codex_daemon {
            lines.push(modal_line(vec![
                ("daemon   ", Tone::Dim),
                (
                    "Codex app-server active: run `codex app-server daemon restart` after the change (interrupts running turns)",
                    Tone::Yellow,
                ),
            ]));
        } else {
            lines.push(modal_line(vec![
                ("daemon   ", Tone::Dim),
                (
                    "no active Codex app-server daemon detected: nothing restarted",
                    Tone::Plain,
                ),
            ]));
        }
    }
    lines.push(Line::default());
    lines.push(modal_line(vec![
        ("backup   ", Tone::Dim),
        (
            "each modified file gets <file>.bak-rs-<timestamp> (mode 600); other lines/settings preserved; no sudo",
            Tone::Dim,
        ),
    ]));
    let footer = modal_line(vec![("Enter apply · Esc back", Tone::Accent)]);
    draw_lines_modal(
        f,
        area,
        format!("harness proxy · {}", c.alias),
        lines,
        Some(footer),
        mv,
    );
}

fn draw_agent_model_picker(
    f: &mut Frame,
    area: Rect,
    picker: &AgentModelPicker,
    app: &App,
    mv: ModalView<'_>,
) {
    let options = app.model_options(&picker.agent_id);
    let default_model = app.probe_for_workspace().and_then(|p| p.default_model());
    let current = app
        .probe_for_workspace()
        .and_then(|p| p.agent(&picker.agent_id).cloned())
        .and_then(|r| r.model);
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(modal_line(vec![
        ("current (read-only)  ", Tone::Dim),
        (current.as_deref().unwrap_or("—"), Tone::Plain),
    ]));
    lines.push(modal_line(vec![(
        "Choose the model Apply will wire for this agent.",
        Tone::Dim,
    )]));
    lines.push(Line::default());
    for (i, opt) in options.iter().enumerate() {
        let marker = if i == picker.selected { "▸ " } else { "  " };
        let text = match opt {
            None => match &default_model {
                Some(d) => format!("default · first mac/... model ({d})"),
                None => "default · first mac/... model once provider mac exists".into(),
            },
            Some(m) => m.clone(),
        };
        let tone = if i == picker.selected {
            Tone::Accent
        } else {
            Tone::Plain
        };
        lines.push(modal_line(vec![(marker, Tone::Accent), (&text, tone)]));
    }
    if options.len() == 1 {
        lines.push(Line::default());
        lines.push(modal_line(vec![(
            "No mac/... models are visible in the current probe.",
            Tone::Yellow,
        )]));
    }
    let footer = modal_line(vec![(
        "↑↓ choose  ·  Enter select  ·  Esc cancel",
        Tone::Accent,
    )]);
    draw_lines_modal(
        f,
        area,
        format!("model · {}", picker.agent_name),
        lines,
        Some(footer),
        mv,
    );
}

fn draw_agent_key_menu(
    f: &mut Frame,
    area: Rect,
    menu: &AgentKeyMenu,
    app: &App,
    mv: ModalView<'_>,
) {
    let alias = app
        .workspace_host()
        .map(|(_, h)| h.label())
        .unwrap_or_default();
    let mut lines: Vec<Line<'static>> = Vec::new();
    match menu.stage {
        KeyMenuStage::List => {
            lines.push(Line::from(Span::styled(
                "The remote provider needs a gateway key. Choose where it comes from:",
                style(Tone::Dim),
            )));
            lines.push(Line::default());
            let default_ok = agent_ops::valid_key_name(&alias);
            let default_exists = default_ok && menu.keys.iter().any(|k| k.name == alias);
            let labels = [
                (
                    if default_ok {
                        format!("Create a new key named '{alias}' on this Mac (default)")
                    } else {
                        "Create a new key named after the host (needs a valid custom name)"
                            .to_string()
                    },
                    if default_exists {
                        format!("'{alias}' already exists on this Mac — choose the existing key below or use a custom name")
                    } else {
                        "runs magpie gateway-key add; the secret goes to the remote on stdin only"
                            .to_string()
                    },
                ),
                (
                    "Create a new key with a custom name…".to_string(),
                    "you type the name; the key is created on this Mac".to_string(),
                ),
            ];
            for (i, (label, note)) in labels.iter().enumerate() {
                let sel = menu.selected == i;
                lines.push(modal_line(vec![
                    (if sel { "▸ " } else { "  " }, Tone::Accent),
                    (label, if sel { Tone::Accent } else { Tone::Plain }),
                ]));
                let (prefix, tone) = if i == 0 && default_exists {
                    ("      ! ", Tone::Yellow)
                } else {
                    ("      ", Tone::Dim)
                };
                lines.push(modal_line(vec![(prefix, tone), (note, tone)]));
            }
            if let Some(info) = &menu.info {
                lines.push(Line::default());
                lines.push(modal_line(vec![("✓ ", Tone::Green), (info, Tone::Green)]));
            }
            if let Some(err) = &menu.error {
                lines.push(Line::default());
                lines.push(modal_line(vec![("! ", Tone::Red), (err, Tone::Red)]));
            }
            let section = menu.selected >= 2;
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                if section {
                    "▾ Existing keys on this Mac (Enter paste secret · d remove)"
                } else {
                    "  Existing keys on this Mac"
                },
                style(if section { Tone::Bold } else { Tone::Dim }),
            )));
            if menu.loading {
                lines.push(modal_line(vec![(
                    "    loading local gateway keys…",
                    Tone::Dim,
                )]));
            } else if menu.keys.is_empty() {
                if let Some(err) = &menu.error {
                    lines.push(modal_line(vec![("    ! ", Tone::Red), (err, Tone::Red)]));
                } else {
                    lines.push(modal_line(vec![(
                        "    none listed (create a new key above)",
                        Tone::Dim,
                    )]));
                }
            } else {
                for (j, key) in menu.keys.iter().enumerate() {
                    let i = 2 + j;
                    let sel = menu.selected == i;
                    let label = format!(
                        "{}  ·  id {}  ·  {}  ·  {}  ·  {}",
                        key.name, key.id, key.state, key.masked, key.access
                    );
                    lines.push(modal_line(vec![
                        (if sel { "  ▸ " } else { "    " }, Tone::Accent),
                        (&label, if sel { Tone::Accent } else { Tone::Plain }),
                    ]));
                }
            }
        }
        KeyMenuStage::CustomName => {
            lines.push(Line::from(Span::styled(
                "Name for the new gateway key on this Mac:",
                style(Tone::Dim),
            )));
            lines.push(Line::default());
            lines.push(modal_line(vec![
                ("  ", Tone::Plain),
                (&format!("{}▏", menu.custom_input), Tone::Accent),
            ]));
            if let Some(err) = &menu.error {
                lines.push(Line::default());
                lines.push(modal_line(vec![("! ", Tone::Red), (err, Tone::Red)]));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "Created with magpie gateway-key add; the secret is sent on stdin only.",
                style(Tone::Dim),
            )));
            lines.push(Line::from(Span::styled(
                "Enter create  ·  Esc back",
                style(Tone::Accent),
            )));
        }
        KeyMenuStage::PasteSecret => {
            lines.push(modal_line(vec![(
                "Magpie's CLI cannot reveal an existing key's secret.",
                Tone::Dim,
            )]));
            lines.push(modal_line(vec![(
                "Paste it below; it is kept in memory only for Apply.",
                Tone::Dim,
            )]));
            lines.push(Line::default());
            lines.push(modal_line(vec![
                ("  key     ", Tone::Dim),
                (&menu.existing_label, Tone::Accent),
            ]));
            let masked = "•".repeat(menu.secret_input.chars().count().min(64));
            lines.push(modal_line(vec![
                ("  secret  ", Tone::Dim),
                (&format!("{masked}▏"), Tone::Accent),
            ]));
            if let Some(err) = &menu.error {
                lines.push(Line::default());
                lines.push(modal_line(vec![("! ", Tone::Red), (err, Tone::Red)]));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "Never stored, logged, shown or put in argv; sent to the remote over stdin for this Apply.",
                style(Tone::Dim),
            )));
        }
        KeyMenuStage::ConfirmRemove => {
            if let Some(key) = &menu.remove_target {
                if menu.removing {
                    lines.push(Line::from(Span::styled(
                        format!("removing local gateway key '{}' ({})…", key.name, key.id),
                        style(Tone::Accent),
                    )));
                    lines.push(Line::default());
                    lines.push(Line::from(Span::styled(
                        "keys are locked until the local Magpie CLI returns",
                        style(Tone::Dim),
                    )));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!("Remove local gateway key '{}'?", key.name),
                        style(Tone::Bold),
                    )));
                    lines.push(Line::default());
                    lines.push(modal_line(vec![
                        ("  id     ", Tone::Dim),
                        (&key.id, Tone::Accent),
                    ]));
                    lines.push(modal_line(vec![
                        ("  state  ", Tone::Dim),
                        (
                            &format!("{} · {} · {}", key.state, key.masked, key.access),
                            Tone::Plain,
                        ),
                    ]));
                    lines.push(Line::default());
                    lines.push(modal_line(vec![(
                        "Runs `magpie gateway-key remove <id>` on this Mac. The local key stops authenticating; remote providers using it are not changed.",
                        Tone::Yellow,
                    )]));
                    lines.push(modal_line(vec![(
                        "Local only; no remote host is touched. This cannot be undone.",
                        Tone::Dim,
                    )]));
                }
            }
        }
    }
    let footer_text = match menu.stage {
        KeyMenuStage::List => {
            "↑↓ choose  ·  Enter continue  ·  d/Delete remove existing  ·  Esc cancel"
        }
        KeyMenuStage::CustomName => "Enter create  ·  Esc back",
        KeyMenuStage::PasteSecret => "Enter use key  ·  Esc back",
        KeyMenuStage::ConfirmRemove if menu.removing => {
            "keys are locked until the local Magpie CLI returns"
        }
        KeyMenuStage::ConfirmRemove => "Enter remove  ·  Esc cancel",
    };
    let footer = modal_line(vec![(footer_text, Tone::Accent)]);
    draw_lines_modal(
        f,
        area,
        format!("gateway key · {alias}"),
        lines,
        Some(footer),
        mv,
    );
}

fn draw_agent_tui_confirm(f: &mut Frame, area: Rect, c: &AgentTuiConfirm, mv: ModalView<'_>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(modal_line(vec![(
        &format!("Run `magpie tui` on {} in this terminal?", c.alias),
        Tone::Bold,
    )]));
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "The daemon is not active. On Linux, a TUI that serves the gateway may install or start Magpie's service when it exits, using the environment it was started with.",
        style(Tone::Yellow),
    )));
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "The TUI runs inside this framed terminal view. Keys go to the TUI; Ctrl-C copies its screen and Ctrl-] returns to remote-state, which re-probes afterwards. The TUI is a client of the existing tunnel; it does not change agents.",
        style(Tone::Dim),
    )));
    let footer = modal_line(vec![("Enter open Magpie TUI  ·  Esc cancel", Tone::Accent)]);
    draw_lines_modal(
        f,
        area,
        format!("magpie tui · {}", c.alias),
        lines,
        Some(footer),
        mv,
    );
}

fn draw_agent_update_confirm(
    f: &mut Frame,
    area: Rect,
    c: &AgentUpdateConfirm,
    app: &App,
    mv: ModalView<'_>,
) {
    let version = app
        .hosts
        .get(c.idx)
        .and_then(|h| h.agent.as_ref())
        .and_then(|s| s.last.as_ref())
        .and_then(|p| p.version())
        .unwrap_or("unknown");
    let proxy = app
        .hosts
        .get(c.idx)
        .and_then(|h| agent_ui::usable_proxy_port(h, &app.cfg));
    let route = match proxy {
        Some(p) => format!("proxy-first via 127.0.0.1:{p}, retrying directly if the proxy fails"),
        None => {
            "no proxy confirmed yet (rechecked before start; direct if unavailable)".to_string()
        }
    };
    let lines = vec![
        modal_line(vec![
            ("current  ", Tone::Dim),
            (&format!("magpie {version}"), Tone::Bold),
        ]),
        modal_line(vec![("network  ", Tone::Dim), (&route, Tone::Plain)]),
        Line::default(),
        Line::from(Span::styled(
            "Runs `magpie update` on the remote. Magpie downloads the newest release, verifies it and restarts the running Magpie; in-flight requests are allowed to finish (up to 10 minutes).",
            style(Tone::Plain),
        )),
    ];
    let footer = modal_line(vec![("Enter update  ·  Esc cancel", Tone::Accent)]);
    draw_lines_modal(
        f,
        area,
        format!("update Magpie · {}", c.alias),
        lines,
        Some(footer),
        mv,
    );
}

fn draw_agent_report(f: &mut Frame, area: Rect, report: &AgentReport, mv: ModalView<'_>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let failures = report.failures();
    lines.push(Line::from(if failures == 0 {
        Span::styled("all steps succeeded", style(Tone::Green))
    } else {
        Span::styled(format!("{failures} step(s) failed"), style(Tone::Red))
    }));
    lines.push(Line::default());
    for step in &report.steps {
        if step.ok {
            lines.push(modal_line(vec![
                ("  ✓ ", Tone::Green),
                (&step.text, Tone::Plain),
            ]));
        } else {
            lines.push(modal_line(vec![
                ("  ✗ ", Tone::Red),
                (&step.text, Tone::Red),
            ]));
        }
    }
    if failures > 0 && !report.manual.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "manual continuation ($KEY = gateway secret, passed on stdin)",
            style(Tone::Yellow),
        )));
        for item in &report.manual {
            lines.push(modal_line(vec![("  · ", Tone::Dim), (item, Tone::Plain)]));
        }
    }
    if !report.retry_installs.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "interactive installer available (framed remote terminal)",
            style(Tone::Yellow),
        )));
        for r in &report.retry_installs {
            lines.push(modal_line(vec![
                ("  · ", Tone::Dim),
                (
                    &format!(
                        "{}: press i to run the official installer interactively and answer its prompts; after it closes, Apply again to wire",
                        r.label
                    ),
                    Tone::Plain,
                ),
            ]));
        }
    }
    if !report.notes.is_empty() {
        lines.push(Line::default());
        for note in &report.notes {
            lines.push(modal_line(vec![
                ("  ! ", Tone::Yellow),
                (note, Tone::Yellow),
            ]));
        }
    }
    let footer_text = if report.retry_installs.is_empty() {
        "Enter / Esc back  ·  Ctrl-C copy  ·  q quit"
    } else {
        "Enter/Esc back  ·  i run installer interactively  ·  Ctrl-C copy  ·  q quit"
    };
    let footer = modal_line(vec![(footer_text, Tone::Accent)]);
    draw_lines_modal(f, area, report.title.clone(), lines, Some(footer), mv);
}

fn format_step_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

fn draw_agent_busy(f: &mut Frame, area: Rect, busy: &AgentBusy, mv: ModalView<'_>) {
    let frames = ['|', '/', '-', '\\'];
    let frame = frames[((busy.started.elapsed().as_millis() / 120) as usize) % frames.len()];
    let mut lines = vec![
        modal_line(vec![
            (busy.kind.verb(), Tone::Bold),
            (&format!("  {}", busy.alias), Tone::Bold),
        ]),
        Line::default(),
        Line::from(Span::styled(
            format!(
                "{frame} {}  ·  {}",
                busy.progress,
                format_step_elapsed(busy.step_started.elapsed())
            ),
            style(Tone::Accent),
        )),
        Line::from(Span::styled(
            "secrets stay in the worker only",
            style(Tone::Dim),
        )),
    ];
    for h in busy.history.iter().rev().take(2).skip(1) {
        lines.push(Line::from(Span::styled(
            format!("  · {h}"),
            style(Tone::Dim),
        )));
    }
    let footer = modal_line(vec![(
        "Ctrl-X cancel (stops the remote script)  ·  Ctrl-C copy  ·  q quit",
        Tone::Accent,
    )]);
    draw_lines_modal(
        f,
        area,
        format!("{} · {}", busy.kind.verb(), busy.alias),
        lines,
        Some(footer),
        mv,
    );
}

pub fn active_notice<'a>(app: &'a App<'_>) -> Option<(&'a str, Tone)> {
    app.notice
        .as_ref()
        .and_then(|(msg, tone, at, ttl)| (at.elapsed() < *ttl).then_some((msg.as_str(), *tone)))
}

/// Key hints for a host workspace, independent of which view opened it. Both
/// the full and narrow strings come from the shared keymap table so the footer
/// and `?` help cannot drift apart.
fn workspace_footer_text(app: &App, tab: WorkspaceTab) -> (String, String) {
    let extra = crate::ext::get().workspace_action_hints(app, tab);
    let hints = keys::workspace_hints(tab, &extra);
    (
        keys::format_hints(&hints, false),
        keys::format_hints(&hints, true),
    )
}

fn fitted_footer(full: &str, primary: &str, minimal: &str, width: usize) -> String {
    if full.width() <= width {
        full.to_string()
    } else if primary.width() <= width {
        primary.to_string()
    } else {
        minimal.to_string()
    }
}

fn footer_text(app: &App) -> String {
    let cfg = &app.cfg;
    let width = app.width;
    if app.help_open {
        return "↑↓ / PgUp PgDn scroll · Esc close · Ctrl-C copy · q quit".into();
    }
    if app.net_busy.is_some() {
        return "working… Esc locked · Ctrl-C copy · q quit".into();
    }
    if app.agent_busy.is_some() {
        return "working… Ctrl-X cancel · Ctrl-C copy · PgUp PgDn scroll · q quit".into();
    }
    if app.agent_report.is_some() {
        return if app
            .agent_report
            .as_ref()
            .is_some_and(|r| !r.retry_installs.is_empty())
        {
            "↑↓ / PgUp PgDn scroll · i interactive install · Enter/Esc back · Ctrl-C copy · q quit"
                .into()
        } else {
            "↑↓ / PgUp PgDn scroll · Enter/Esc back · Ctrl-C copy · q quit".into()
        };
    }
    if app.net_confirm.is_some() {
        return "Enter confirm · Esc cancel".into();
    }
    if app.agent_confirm.is_some() {
        return "p toggle install proxy · Enter apply · Esc cancel".into();
    }
    if app.agent_model_picker.is_some() {
        return "↑↓ model · Enter choose · Esc cancel".into();
    }
    if app.agent_key_menu.is_some() {
        return "↑↓ select · Enter confirm · d delete · Esc back".into();
    }
    if app.agent_tui_confirm.is_some() || app.agent_update_confirm.is_some() {
        return "Enter confirm · Esc cancel".into();
    }
    if app.harness_proxy_confirm.is_some() {
        return "Enter apply harness proxy changes · Esc back".into();
    }
    if app.harness_proxy_panel.is_some() {
        return "↑↓ row · Space set/update · x remove · r recheck · Enter review · Esc close"
            .into();
    }
    if let Some(text) = crate::ext::get().footer_text(app) {
        return text;
    }
    if let Some(ws) = app.workspace.as_ref() {
        let (full, narrow) = workspace_footer_text(app, ws.tab);
        let minimal = match ws.tab {
            WorkspaceTab::Overview => "g/d/n/a · Tab · Esc · ?",
            WorkspaceTab::Gpu => "s sort · +/- need · Tab · Esc · ?",
            WorkspaceTab::Data => "Tab · Esc · ? help",
            WorkspaceTab::Net => "↑↓ · i/Enter ensure · s stop · u remove · Tab · Esc · ?",
            WorkspaceTab::Agent => "↑↓ · Space · m · a Apply · p proxy · t TUI · Tab · Esc · ?",
        };
        return fitted_footer(&full, &narrow, minimal, width);
    }
    let order = if app.sort_free { "free" } else { "name" };
    let need = if app.need_mib <= 0 {
        "any".to_string()
    } else {
        model::size_mib(app.need_mib)
    };
    let card_need = format!("need {need}");
    let total_need = if app.total_mib > 0 {
        format!("total {}", model::size_mib(app.total_mib))
    } else {
        "total off".to_string()
    };
    if cfg.view == View::Gpu && cfg.free_rank {
        let lead = if let Some(need) = cfg.need {
            if need.cards > 1 {
                format!("{} · FIT idle/warm · MEM busy", model::need_label(&need))
            } else {
                format!("{} · idle first", model::need_label(&need))
            }
        } else if cfg.min_free_mib > 0 {
            format!("idle first · min {}", model::size_mib(cfg.min_free_mib))
        } else {
            "idle first · then free VRAM".to_string()
        };
        let util = cfg
            .max_util
            .map(|m| format!("util≤{m}% · "))
            .unwrap_or_default();
        let hints = vec![
            keys::Hint::primary("↑↓/PgUp/PgDn", "scroll"),
            keys::Hint::primary("+/-", &card_need),
            keys::Hint::primary("/", "filter"),
            keys::Hint::new("]", "total [/]"),
            keys::Hint::primary("r", "refresh"),
            keys::Hint::new("^C", "copy"),
            keys::Hint::primary("?", "help"),
            keys::Hint::primary("q", "quit"),
        ];
        let full = format!(
            "{lead} · {util}{} · {}",
            keys::format_hints(&hints, false),
            ""
        );
        let primary = format!("{lead} · {}", keys::format_hints(&hints, true));
        return fitted_footer(
            &full.replace(" ·  ·", " ·"),
            &primary,
            "+/- · / · r · ? · q",
            width,
        );
    }
    let hints: Vec<keys::Hint> = match cfg.view {
        View::All | View::Gpu => vec![
            keys::Hint::primary("↑↓", "host"),
            keys::Hint::primary("Enter", "workspace"),
            keys::Hint::new(&format!("s sort: {order}"), ""),
            keys::Hint::primary("+/-", &card_need),
            keys::Hint::new("]", &total_need),
            keys::Hint::primary("/", "filter"),
            keys::Hint::primary("r", "refresh"),
            keys::Hint::new("^C", "copy"),
            keys::Hint::primary("?", "help"),
            keys::Hint::primary("q", "quit"),
        ],
        View::Data => vec![
            keys::Hint::new("shared", "= network filesystem"),
            keys::Hint::primary("/", "filter"),
            keys::Hint::primary("r", "refresh"),
            keys::Hint::new("^C", "copy"),
            keys::Hint::new("↑↓", "scroll"),
            keys::Hint::primary("?", "help"),
            keys::Hint::primary("q", "quit"),
        ],
        View::Net => vec![
            keys::Hint::primary("↑↓", "select"),
            keys::Hint::primary("i/Enter", "ensure"),
            keys::Hint::new("s", "stop"),
            keys::Hint::new("u", "uninstall"),
            keys::Hint::primary("r", "reread + recheck"),
            keys::Hint::primary("/", "filter"),
            keys::Hint::new("^C", "copy"),
            keys::Hint::primary("?", "help"),
            keys::Hint::primary("q", "quit"),
        ],
        View::Custom(_) => Vec::new(),
        View::Agent => vec![
            keys::Hint::primary("↑↓", "host"),
            keys::Hint::primary("Enter", "workspace"),
            keys::Hint::new("a", "agent"),
            keys::Hint::new("n", "net"),
            keys::Hint::primary("/", "filter"),
            keys::Hint::primary("r", "refresh"),
            keys::Hint::new("^C", "copy"),
            keys::Hint::primary("?", "help"),
            keys::Hint::primary("q", "quit"),
        ],
    };
    let full = keys::format_hints(&hints, false);
    let primary = keys::format_hints(&hints, true);
    let minimal = match cfg.view {
        View::All | View::Gpu => "↑↓ · Enter · / · r · ? · q",
        View::Data => "/ · r · ? · q",
        View::Net => "↑↓ · i · s · u · r · ? · q",
        View::Agent => "↑↓ · Enter · / · r · ? · q",
        View::Custom(_) => "/ · ? · q",
    };
    fitted_footer(&full, &primary, minimal, width)
}

fn hint_key_token(token: &str) -> bool {
    matches!(
        token,
        "↑↓" | "↑↓/PgUp/PgDn"
            | "Enter"
            | "Esc"
            | "Tab/←→"
            | "Space"
            | "PgUp"
            | "PgDn"
            | "Ctrl-C"
            | "Ctrl-X"
            | "i/Enter"
            | "Enter/Esc"
            | "Enter/y"
            | "Esc/n"
            | "1-5"
            | "Home/End"
            | "q"
            | "r"
            | "s"
            | "u"
            | "i"
            | "d"
            | "a"
            | "p"
            | "m"
            | "b"
            | "c"
            | "t"
            | "e"
            | "k"
            | "x"
            | "/"
            | "?"
            | "+"
            | "-"
            | "+/-"
            | "[ ]"
            | "[/]"
    )
}

/// Footer hints are stored as plain text so the same string can be copied and
/// tested. Render that text with a two-level hierarchy: key tokens in accent,
/// their meaning dim, separators faint. This keeps dozens of shortcuts legible
/// without turning the footer into a wall of equally-weighted grey.
fn footer(app: &App) -> StyledLine {
    let text = footer_text(app);
    let mut l = StyledLine::new();
    l.push(render::Seg::new("❯ ", Tone::Accent));
    for (i, part) in text.split(" · ").enumerate() {
        if i > 0 {
            l.push(render::Seg::new(" · ", Tone::Faint));
        }
        let mut words = part.splitn(2, ' ');
        let first = words.next().unwrap_or("");
        match words.next() {
            Some(rest) if hint_key_token(first) => {
                l.push(render::Seg::new(first, Tone::Accent));
                l.push(render::Seg::new(format!(" {rest}"), Tone::Dim));
            }
            _ => l.push(render::Seg::new(part, Tone::Dim)),
        }
    }
    render::clip_to_width(&mut l, app.width);
    l
}

pub fn tui_line(l: &StyledLine) -> Line<'static> {
    let spans: Vec<Span<'static>> = l
        .segs
        .iter()
        .map(|s| Span::styled(s.text.clone(), style(s.tone)))
        .collect();
    Line::from(spans)
}

pub fn style(t: Tone) -> Style {
    match t {
        Tone::Plain => Style::default(),
        Tone::Dim => Style::default().fg(Color::DarkGray),
        Tone::Faint => Style::default().add_modifier(Modifier::DIM),
        Tone::Bold => Style::default().add_modifier(Modifier::BOLD),
        Tone::Accent => Style::default().fg(Color::Cyan),
        Tone::Focus => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        Tone::Green => Style::default().fg(Color::Green),
        Tone::Yellow => Style::default().fg(Color::Yellow),
        Tone::Red => Style::default().fg(Color::Red),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local;
    use std::path::Path;

    fn press(app: &mut App, k: KeyEvent) -> bool {
        let (tx, _rx) = mpsc::channel();
        handle_key(app, k, &tx)
    }

    fn test_ssh_opts() -> SshOpts {
        SshOpts {
            ssh: "ssh".into(),
            connect_timeout: 2,
            probe_timeout: 2,
            debug: false,
            control_path: None,
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        }
    }

    #[test]
    fn selection_fill_is_a_luminance_step_on_dark_and_light_themes() {
        let dark = selection_fill_rgb((0, 0, 0), (255, 255, 255));
        let dark_ratio = contrast_ratio(dark, (0, 0, 0));
        assert!(dark_ratio >= SELECTION_CONTRAST, "{dark:?} {dark_ratio}");
        assert!(dark_ratio < 2.0, "fill should stay quiet: {dark:?}");

        let light = selection_fill_rgb((255, 255, 255), (0, 0, 0));
        let light_ratio = contrast_ratio(light, (255, 255, 255));
        assert!(light_ratio >= SELECTION_CONTRAST, "{light:?} {light_ratio}");
        assert!(light_ratio < 2.0, "fill should stay quiet: {light:?}");
    }

    #[test]
    fn footer_fill_is_a_quieter_step_than_selection_on_dark_and_light_themes() {
        let dark = ((0, 0, 0), (255, 255, 255));
        let sel = selection_fill_rgb(dark.0, dark.1);
        let foot = footer_fill_rgb(dark.0, dark.1);
        let (sr, fr) = (contrast_ratio(dark.0, sel), contrast_ratio(dark.0, foot));
        assert!(fr >= FOOTER_CONTRAST, "{foot:?} {fr}");
        assert!(fr < 1.35, "footer band should stay quiet: {foot:?} {fr}");
        assert!(fr < sr, "footer {fr} should be quieter than selection {sr}");
        assert_ne!(foot, dark.0);

        let light = ((255, 255, 255), (0, 0, 0));
        let sel = selection_fill_rgb(light.0, light.1);
        let foot = footer_fill_rgb(light.0, light.1);
        let (sr, fr) = (contrast_ratio(light.0, sel), contrast_ratio(light.0, foot));
        assert!(fr >= FOOTER_CONTRAST, "{foot:?} {fr}");
        assert!(fr < 1.35, "footer band should stay quiet: {foot:?} {fr}");
        assert!(fr < sr, "footer {fr} should be quieter than selection {sr}");
        assert_ne!(foot, light.0);
    }

    #[test]
    fn footer_background_covers_only_the_footer_rows() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![card_host("alpha", 50000)]);
        app.cfg.view = View::All;
        app.footer_bg = Some(Color::Rgb(24, 24, 24));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let (w, h) = (buf.area.width, buf.area.height);
        // All view at 100 columns has a two-row footer: hint + legend.
        for y in [h - 2, h - 1] {
            for x in [0, 1, w / 2, w - 1] {
                let cell = buf.cell((x, y)).unwrap();
                assert_eq!(cell.bg, Color::Rgb(24, 24, 24), "x={x} y={y}");
            }
        }
        // Title and body keep the terminal background.
        for y in [0, 1] {
            assert_eq!(buf.cell((0, y)).unwrap().bg, Color::Reset, "y={y}");
        }
    }

    #[test]
    fn host_workspace_opens_from_all_and_gpu_views_and_returns_to_the_list() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![card_host("alpha", 0), card_host("beta", 0)]);
        app.cfg.view = View::All;
        app.opts.ssh = "/bin/false".into();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 36)).unwrap();

        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.host_selected, 1);
        press(&mut app, key(KeyCode::Enter));
        let ws = app.workspace.as_ref().expect("workspace open from all");
        assert_eq!((ws.idx, ws.tab), (1, WorkspaceTab::Overview));
        assert!(app.workspace_probe_due);
        assert!(app.workspace_agent_due);
        assert_eq!(app.workspace_skip.load(Ordering::Relaxed), 1);

        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let overview = buffer_text(terminal.backend().buffer());
        assert!(overview.contains("▌ beta  [overview]"), "{overview}");
        // Workspace hints replace the host-list hints in every view.
        assert!(
            overview.contains("g gpu · d data · n net · a agent · Tab/←→"),
            "{overview}"
        );
        assert!(!overview.contains("Enter workspace"), "{overview}");

        // Workspace content is copied, not the hidden host list.
        let (copy, _) = app.panel_text();
        assert!(copy.contains("[overview]"), "{copy}");
        assert!(copy.contains("▌ beta"), "{copy}");

        // Gpu shortcuts work without leaking to the underlying all view.
        press(&mut app, key(KeyCode::Char('g')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Gpu);
        let before = app.sort_free;
        press(&mut app, key(KeyCode::Char('s')));
        assert_ne!(app.sort_free, before);
        // An unhandled shortcut like `+` on Overview must not change the
        // list's need while the workspace is open.
        press(&mut app, key(KeyCode::Char('1')));
        let need = app.need_mib;
        press(&mut app, key(KeyCode::Char('+')));
        assert_eq!(app.need_mib, need);

        press(&mut app, key(KeyCode::Esc));
        assert!(app.workspace.is_none());
        assert_eq!(app.workspace_skip.load(Ordering::Relaxed), usize::MAX);
        assert_eq!(app.host_selected, 1);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let list = buffer_text(terminal.backend().buffer());
        assert!(list.contains("▸ beta"), "{list}");
        assert!(list.contains("Enter workspace"), "{list}");

        // The same Enter route works in the gpu view.
        app.cfg.view = View::Gpu;
        press(&mut app, key(KeyCode::Enter));
        assert_eq!(
            app.workspace.as_ref().map(|w| (w.idx, w.tab)),
            Some((1, WorkspaceTab::Overview))
        );
    }

    #[test]
    fn offline_hosts_are_selectable_and_their_workspace_explains_the_error() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut offline = Host::new("zzz-offline".into());
        offline.tried = true;
        offline.online = false;
        offline.error = Some("timed out".into());
        let mut app = net_app(&roles, vec![card_host("alpha", 0), offline]);
        app.cfg.view = View::Gpu;
        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.host_selected, 1);
        press(&mut app, key(KeyCode::Enter));
        let ws = app.workspace.as_ref().expect("offline host workspace");
        assert_eq!((ws.idx, ws.tab), (1, WorkspaceTab::Overview));
        let (lines, _) = workspace_lines(&app, ws);
        let body: String = lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>() + "\n")
            .collect();
        assert!(body.contains("offline zzz-offline"), "{body}");
        assert!(body.contains("timed out"), "{body}");
    }

    #[test]
    fn non_agent_workspace_fetches_agent_facts_on_demand() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![card_host("alpha", 0)]);
        app.cfg.view = View::All;
        app.opts.ssh = "/bin/false".into();
        press(&mut app, key(KeyCode::Enter));
        assert!(app.workspace_agent_due);
        let (tx, rx) = mpsc::channel();
        maybe_start_workspace_agent_probe(&mut app, &tx);
        assert!(!app.workspace_agent_due);
        assert!(app.workspace_agent_inflight[0]);
        assert!(app.hosts[0].agent.as_ref().unwrap().checking);
        // A second call while the probe is in flight does not start another.
        maybe_start_workspace_agent_probe(&mut app, &tx);
        let msg = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("on-demand agent probe result");
        let Msg::AgentRemote(idx, seq, probe, at) = msg else {
            panic!("unexpected message");
        };
        assert_eq!(idx, 0);
        assert!(probe.ssh_error.is_some(), "probe: {probe:?}");
        // Mirror the watch-loop handler.
        app.workspace_agent_inflight[idx] = false;
        apply_agent_remote(&mut app, idx, seq, *probe, at);
        let st = app.hosts[0].agent.as_ref().unwrap();
        assert!(!st.checking);
        assert!(st.last.is_some());
        let ws = app.workspace.clone().unwrap();
        let (lines, _) = workspace_lines(&app, &ws);
        let body: String = lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>() + "\n")
            .collect();
        assert!(body.contains("agent"), "{body}");
        assert!(body.contains("ssh:"), "{body}");

        // On a non-resource tab the agent probe is not started eagerly.
        press(&mut app, key(KeyCode::Esc));
        press(&mut app, key(KeyCode::Enter));
        press(&mut app, key(KeyCode::Char('2')));
        app.workspace_agent_due = true;
        maybe_start_workspace_agent_probe(&mut app, &tx);
        assert!(app.workspace_agent_due, "deferred until overview/agent tab");
        assert!(!app.workspace_agent_inflight[0]);
        // Switching back to overview with r arms it again.
        press(&mut app, key(KeyCode::Char('r')));
        assert!(app.workspace_agent_due);
        assert!(app.workspace_probe_due);
    }

    fn card_host(alias: &str, mem_used: i64) -> Host {
        let mut h = Host::new(alias.into());
        h.online = true;
        h.tried = true;
        h.gpus = vec![model::Gpu {
            index: 0,
            name: "NVIDIA A100-SXM4-80GB".into(),
            util: 0,
            mem_used,
            mem_total: 81920,
            ..Default::default()
        }];
        h
    }

    #[test]
    fn stability_needs_three_rounds_and_resets() {
        let cfg = Config::default();
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = App {
            cfg: cfg.clone(),
            hosts: vec![card_host("h", 50000)],
            roles: &roles,
            scroll: 0,
            sort_free: false,
            width: 120,
            need_mib: NEED_STEP_MIB,
            total_mib: 0,
            filter_input: None,
            help_open: false,
            modal_scroll: 0,
            modal_fp: None,
            modal_scroll_max: Cell::new(0),
            modal_copy: RefCell::new(None),
            samples: HashMap::new(),
            stable: HashSet::new(),
            highlight_bg: None,
            footer_bg: None,
            terminal_palette: None,
            notice: None,
            net_selected: 0,
            net_confirm: None,
            net_busy: None,
            pending_op: None,
            opts: test_ssh_opts(),
            proxy_seq: Arc::new(AtomicU64::new(0)),
            proxy_min_seq: Vec::new(),
            agent_selected: 0,
            workspace: None,
            workspace_probe_inflight: vec![false; 1],
            workspace_probe_due: false,
            workspace_probe_last: None,
            workspace_agent_inflight: vec![false; 1],
            workspace_agent_due: false,
            workspace_skip: Arc::new(AtomicUsize::new(usize::MAX)),
            agent_checked: HashSet::new(),
            agent_models: HashMap::new(),
            agent_key: None,
            agent_key_menu: None,
            agent_model_picker: None,
            agent_confirm: None,
            agent_tui_confirm: None,
            agent_update_confirm: None,
            agent_report: None,
            agent_busy: None,
            harness_proxy_panel: None,
            harness_proxy_confirm: None,
            harness_req_seq: 0,
            pending_agent: None,
            tui_request: None,
            install_request: None,
            agent_seq: Arc::new(AtomicU64::new(0)),
            agent_min_seq: Vec::new(),
            host_selected: 0,
            host_scroll: false,
            apply_retry_selection: None,
            ext: crate::ext::get().init_app_state(&cfg),
        };

        app.update_stability(0);
        app.update_stability(0);
        assert!(app.stable.is_empty());
        app.update_stability(0);
        assert!(app.stable.contains(&("h".into(), 0)));

        // A dip below the target breaks the streak immediately.
        app.hosts[0].gpus[0].mem_used = 70000;
        app.update_stability(0);
        assert!(app.stable.is_empty());
        assert!(app.samples.is_empty());

        // And the next rise starts counting from one again.
        app.hosts[0].gpus[0].mem_used = 50000;
        app.update_stability(0);
        assert!(app.stable.is_empty());
        app.update_stability(0);
        app.update_stability(0);
        assert!(app.stable.contains(&("h".into(), 0)));

        // Changing the target invalidates the old streak.
        app.change_need(NEED_STEP_MIB);
        assert_eq!(app.need_mib, 2 * NEED_STEP_MIB);
        assert!(app.stable.is_empty());
        assert!(app.samples.is_empty());

        app.change_need(-3 * NEED_STEP_MIB);
        assert_eq!(app.need_mib, 0);
    }

    #[test]
    fn panel_copy_text_omits_offline_hosts() {
        let cfg = Config {
            watch: true,
            ..Default::default()
        };
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut offline = Host::new("zzz-offline".into());
        offline.tried = true;
        let app = App {
            cfg: cfg.clone(),
            hosts: vec![card_host("online", 50000), offline],
            roles: &roles,
            scroll: 0,
            sort_free: false,
            width: 140,
            need_mib: NEED_STEP_MIB,
            total_mib: 0,
            filter_input: None,
            help_open: false,
            modal_scroll: 0,
            modal_fp: None,
            modal_scroll_max: Cell::new(0),
            modal_copy: RefCell::new(None),
            samples: HashMap::new(),
            stable: HashSet::new(),
            highlight_bg: None,
            footer_bg: None,
            terminal_palette: None,
            notice: None,
            net_selected: 0,
            net_confirm: None,
            net_busy: None,
            pending_op: None,
            opts: test_ssh_opts(),
            proxy_seq: Arc::new(AtomicU64::new(0)),
            proxy_min_seq: Vec::new(),
            agent_selected: 0,
            workspace: None,
            workspace_probe_inflight: vec![false; 2],
            workspace_probe_due: false,
            workspace_probe_last: None,
            workspace_agent_inflight: vec![false; 2],
            workspace_agent_due: false,
            workspace_skip: Arc::new(AtomicUsize::new(usize::MAX)),
            agent_checked: HashSet::new(),
            agent_models: HashMap::new(),
            agent_key: None,
            agent_key_menu: None,
            agent_model_picker: None,
            agent_confirm: None,
            agent_tui_confirm: None,
            agent_update_confirm: None,
            agent_report: None,
            agent_busy: None,
            harness_proxy_panel: None,
            harness_proxy_confirm: None,
            harness_req_seq: 0,
            pending_agent: None,
            tui_request: None,
            install_request: None,
            agent_seq: Arc::new(AtomicU64::new(0)),
            agent_min_seq: Vec::new(),
            host_selected: 0,
            host_scroll: false,
            apply_retry_selection: None,
            ext: crate::ext::get().init_app_state(&cfg),
        };

        let (text, count) = app.panel_text();
        assert!(count > 0);
        assert!(text.contains("online"));
        assert!(!text.contains("zzz-offline"));
        assert!(!text.contains("offline"));
    }

    #[test]
    fn idle_refresh_slows_then_snaps_back() {
        let cfg = Config::default();
        let last = Mutex::new(Instant::now());
        assert_eq!(
            effective_interval(&cfg, &last).as_secs(),
            cfg.interval,
            "recent input keeps the base cadence"
        );

        *last.lock().unwrap() = Instant::now() - Duration::from_secs(IDLE_AFTER_SECS + 1);
        assert_eq!(
            effective_interval(&cfg, &last).as_secs(),
            (cfg.interval * 3).min(IDLE_INTERVAL_CAP_SECS)
        );

        // A very slow base interval is never sped up by the idle rule.
        let slow = Config {
            interval: 60,
            ..Config::default()
        };
        assert_eq!(effective_interval(&slow, &last).as_secs(), 60);

        *last.lock().unwrap() = Instant::now();
        assert_eq!(effective_interval(&slow, &last).as_secs(), 60);
    }

    #[test]
    fn view_cadence_is_slow_for_data_and_keeps_gpu_fast() {
        let mut cfg = Config::default();
        assert_eq!(cfg.probe_interval_secs(), 5);
        cfg.view = View::Data;
        assert_eq!(cfg.probe_interval_secs(), 60);
        let now = Instant::now();
        assert!(disk_probe_due(&cfg, Some(now), now));
        cfg.view = View::Gpu;
        assert_eq!(cfg.probe_interval_secs(), 5);
        assert!(!disk_probe_due(&cfg, Some(now), now));
        assert!(disk_probe_due(&cfg, None, now));
        let later = now + Duration::from_secs(cfg.disk_interval);
        assert!(disk_probe_due(&cfg, Some(now), later));
        // User-configured disk cadence also governs the data view refresh.
        cfg.view = View::Data;
        cfg.interval = 10;
        cfg.disk_interval = 90;
        assert_eq!(cfg.probe_interval_secs(), 90);
        let last = Mutex::new(Instant::now() - Duration::from_secs(IDLE_AFTER_SECS + 1));
        assert_eq!(effective_interval(&cfg, &last).as_secs(), 90);
    }

    #[test]
    fn extra_harness_rows_are_selectable_checkable_and_open_the_model_picker() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut probe = full_agent_probe();
        probe.agents.push(agent::AgentRow {
            id: "opencode".into(),
            name: "OpenCode".into(),
            installed: true,
            cli_missing: false,
            model: Some("magpie/auto/demo".into()),
        });
        let hosts = vec![agent_test_host("alpha", probe)];
        let mut app = agent_app(&roles, hosts);
        press(&mut app, key(KeyCode::Enter));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Overview);
        press(&mut app, key(KeyCode::Char('a')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Agent);
        assert_eq!(app.workspace_agent_rows().len(), 5);
        for _ in 0..4 {
            press(&mut app, key(KeyCode::Down));
        }
        assert_eq!(app.workspace.as_ref().unwrap().selected_agent, 4);
        press(&mut app, key(KeyCode::Char(' ')));
        assert!(app.agent_checked.contains("opencode"));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let ws_text = buffer_text(terminal.backend().buffer());
        assert!(ws_text.contains("[x] OpenCode"), "{ws_text}");
        press(&mut app, key(KeyCode::Char('m')));
        let picker = app.agent_model_picker.as_ref().expect("model picker");
        assert_eq!(picker.agent_id, "opencode");
        assert_eq!(picker.agent_name, "OpenCode");
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let picker_text = buffer_text(terminal.backend().buffer());
        assert!(picker_text.contains("model · OpenCode"), "{picker_text}");
        assert!(picker_text.contains("magpie/auto/demo"), "{picker_text}");
    }

    #[test]
    fn offline_backoff_doubles_and_caps() {
        let secs = |streak| offline_delay(30, streak).as_secs();
        assert_eq!(secs(1), 30);
        assert_eq!(secs(2), 60);
        assert_eq!(secs(3), 120);
        assert_eq!(secs(4), 240);
        assert_eq!(secs(5), 300);
        assert_eq!(secs(20), 300);
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn net_local(alias: &str, status: proxy::LocalStatus) -> LocalService {
        let label = format!("local.remote-state.proxy.{alias}");
        let mut local = LocalService::missing(label);
        local.status = status;
        if status != proxy::LocalStatus::Missing {
            local.plist = Some(Path::new("/tmp/fake.plist").to_path_buf());
            local.forward = proxy::parse_forward("127.0.0.1:27890:127.0.0.1:7897");
            if status == proxy::LocalStatus::Running {
                local.pid = Some(42);
            }
        }
        local
    }

    fn net_host(alias: &str, status: proxy::LocalStatus) -> Host {
        let mut h = Host::new(alias.into());
        h.proxy = Some(ProxyState::new(net_local(alias, status)));
        let mut mlocal = LocalService::missing(format!("local.remote-state.magpie.{alias}"));
        mlocal.status = status;
        h.magpie = Some(MagpieState::new(mlocal));
        h
    }

    fn net_app<'a>(roles: &'a Roles, hosts: Vec<Host>) -> App<'a> {
        let cfg = Config {
            view: View::Net,
            watch: true,
            ..Default::default()
        };
        let probe_slots = hosts.len();
        App {
            width: 120,
            cfg: cfg.clone(),
            hosts,
            roles,
            scroll: 0,
            sort_free: false,
            need_mib: NEED_STEP_MIB,
            total_mib: 0,
            filter_input: None,
            help_open: false,
            modal_scroll: 0,
            modal_fp: None,
            modal_scroll_max: Cell::new(0),
            modal_copy: RefCell::new(None),
            samples: HashMap::new(),
            stable: HashSet::new(),
            highlight_bg: None,
            footer_bg: None,
            terminal_palette: None,
            notice: None,
            net_selected: 0,
            net_confirm: None,
            net_busy: None,
            pending_op: None,
            opts: test_ssh_opts(),
            proxy_seq: Arc::new(AtomicU64::new(0)),
            proxy_min_seq: vec![[0, 0]; 2],
            agent_selected: 0,
            workspace: None,
            workspace_probe_inflight: vec![false; probe_slots],
            workspace_probe_due: false,
            workspace_probe_last: None,
            workspace_agent_inflight: vec![false; probe_slots],
            workspace_agent_due: false,
            workspace_skip: Arc::new(AtomicUsize::new(usize::MAX)),
            agent_checked: HashSet::new(),
            agent_models: HashMap::new(),
            agent_key: None,
            agent_key_menu: None,
            agent_model_picker: None,
            agent_confirm: None,
            agent_tui_confirm: None,
            agent_update_confirm: None,
            agent_report: None,
            agent_busy: None,
            harness_proxy_panel: None,
            harness_proxy_confirm: None,
            harness_req_seq: 0,
            pending_agent: None,
            tui_request: None,
            install_request: None,
            agent_seq: Arc::new(AtomicU64::new(0)),
            agent_min_seq: Vec::new(),
            host_selected: 0,
            host_scroll: false,
            apply_retry_selection: None,
            ext: crate::ext::get().init_app_state(&cfg),
        }
    }

    #[test]
    fn net_keys_select_confirm_and_block_while_busy() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            net_host("alpha", proxy::LocalStatus::Missing),
            net_host("beta", proxy::LocalStatus::Stopped),
        ];
        let mut app = net_app(&roles, hosts);
        assert_eq!(app.net_selected, 0);
        // Two selectable rows per host: proxy then magpie.
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.net_selected, 1);
        press(&mut app, key(KeyCode::Char('k')));
        assert_eq!(app.net_selected, 0);
        press(&mut app, key(KeyCode::End));
        assert_eq!(app.net_selected, 3);
        press(&mut app, key(KeyCode::Home));
        assert_eq!(app.net_selected, 0);

        // Missing host: install opens a plan, stop/uninstall explain refusal.
        press(&mut app, key(KeyCode::Char('i')));
        let confirm = app.net_confirm.as_ref().expect("install plan");
        assert_eq!(confirm.idx, 0);
        assert_eq!(confirm.action, NetAction::Ensure);
        // beta's configured port 27890 is avoided even though it is stopped.
        assert_eq!(confirm.plan.port, Some(27891));
        assert!(confirm.plan.title.contains("Install"));
        // q quits fully from every page; Esc cancels the modal and goes back.
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.net_confirm.is_some());
        assert!(app.pending_op.is_none());
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.net_confirm.is_none());
        press(&mut app, key(KeyCode::Char('s')));
        assert!(app.net_confirm.is_none());
        assert!(app.notice.is_some());
        press(&mut app, key(KeyCode::Char('u')));
        assert!(app.net_confirm.is_none());

        // Magpie row of a missing host: install opens a magpie plan on the
        // fixed remote port; stop/uninstall explain refusal.
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.net_selected, 1);
        press(&mut app, key(KeyCode::Char('i')));
        let confirm = app.net_confirm.as_ref().expect("magpie install plan");
        assert_eq!(confirm.channel, NetChannel::Magpie);
        assert_eq!(confirm.plan.channel, NetChannel::Magpie);
        assert_eq!(confirm.plan.port, Some(34250));
        assert!(confirm.plan.title.contains("Magpie"));
        app.net_confirm = None;

        // Stopped host: stop/uninstall plans exist; Enter hands off to the loop.
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.net_selected, 2);
        press(&mut app, key(KeyCode::Char('s')));
        let confirm = app.net_confirm.as_ref().expect("stop plan");
        assert_eq!(confirm.action, NetAction::Stop);
        assert_eq!(confirm.alias, "beta");
        assert_eq!(confirm.channel, NetChannel::Proxy);
        press(&mut app, key(KeyCode::Enter));
        assert_eq!(
            app.pending_op,
            Some((1, NetChannel::Proxy, NetAction::Stop))
        );
        assert!(app.net_confirm.is_none());

        press(&mut app, key(KeyCode::Char('u')));
        assert_eq!(
            app.net_confirm.as_ref().map(|c| c.action),
            Some(NetAction::Uninstall)
        );
        app.net_confirm = None;
        app.pending_op = None;

        // While an operation runs, action keys and Esc stay locked, while
        // global q quits fully and Ctrl-C copies the busy modal.
        app.net_busy = Some(NetBusy {
            idx: 1,
            channel: NetChannel::Proxy,
            alias: "beta".into(),
            action: NetAction::Stop,
            started: Instant::now(),
        });
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(!press(&mut app, key(KeyCode::Esc)));
        press(&mut app, key(KeyCode::Char('i')));
        press(&mut app, key(KeyCode::Char('s')));
        assert!(app.net_confirm.is_none());
        assert!(app.pending_op.is_none());
    }

    #[test]
    fn net_outcome_applies_state_and_ignores_stale_proxy_messages() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            net_host("alpha", proxy::LocalStatus::Missing),
            net_host("beta", proxy::LocalStatus::Missing),
        ];
        let mut app = net_app(&roles, hosts);
        app.proxy_seq = Arc::new(AtomicU64::new(5));
        app.net_busy = Some(NetBusy {
            idx: 0,
            channel: NetChannel::Proxy,
            alias: "alpha".into(),
            action: NetAction::Ensure,
            started: Instant::now(),
        });
        assert!(!app.net_seq_ok(0, NetChannel::Proxy, 99));
        assert!(app.net_seq_ok(1, NetChannel::Proxy, 1));
        assert!(
            app.net_seq_ok(0, NetChannel::Magpie, 1),
            "a proxy action must not block magpie results"
        );

        let local = net_local("alpha", proxy::LocalStatus::Running);
        let probe = RemoteProbe {
            ssh_error: None,
            env_present: true,
            env_port: Some(27890),
            listeners: vec![proxy::Listener {
                port: 27890,
                addr: "127.0.0.1".into(),
            }],
            reach: proxy::Reach::Ok {
                code: 204,
                latency_ms: 8,
            },
        };
        let outcome = OpOutcome {
            idx: 0,
            channel: NetChannel::Proxy,
            action: NetAction::Ensure,
            kind: OpKind::Ok,
            message: "proxy_on usable on :27890".into(),
            local: Some(local),
            probe: Some(probe),
            magpie: None,
            checked_at: Some("12:34:56".into()),
        };
        finish_net_op(&mut app, outcome);
        assert!(app.net_busy.is_none());
        assert_eq!(app.proxy_min_seq[0][0], 6);
        assert!(!app.net_seq_ok(0, NetChannel::Proxy, 5));
        assert!(app.net_seq_ok(0, NetChannel::Proxy, 6));
        assert!(
            app.net_seq_ok(0, NetChannel::Magpie, 1),
            "proxy action only invalidates proxy results"
        );
        let st = app.hosts[0].proxy.as_ref().unwrap();
        assert_eq!(st.local.status, proxy::LocalStatus::Running);
        assert_eq!(st.local.port(), Some(27890));
        assert_eq!(st.remote.checked_at.as_deref(), Some("12:34:56"));
        assert_eq!(st.health(&app.cfg.local.proxy), Health::Ok);
        assert!(app.notice.as_ref().unwrap().0.contains("usable on :27890"));

        // Uninstall outcome resets the remote state (missing host).
        let outcome = OpOutcome {
            idx: 0,
            channel: NetChannel::Proxy,
            action: NetAction::Uninstall,
            kind: OpKind::Ok,
            message: "uninstalled".into(),
            local: Some(net_local("alpha", proxy::LocalStatus::Missing)),
            probe: None,
            magpie: None,
            checked_at: None,
        };
        finish_net_op(&mut app, outcome);
        let st = app.hosts[0].proxy.as_ref().unwrap();
        assert_eq!(st.local.status, proxy::LocalStatus::Missing);
        assert!(st.remote.last.is_none());
    }

    fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push_str(cell.symbol());
                }
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn net_draw_renders_selection_confirm_and_busy_overlays() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            net_host("alpha", proxy::LocalStatus::Missing),
            net_host("beta", proxy::LocalStatus::Missing),
        ];
        let mut app = net_app(&roles, hosts);
        let backend = TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("▌ alpha"), "{text}");
        assert!(text.contains("▸ proxy"), "{text}");
        assert!(text.contains("local stopped"), "{text}");
        assert!(text.contains("→ ? remote unchecked"), "{text}");
        assert!(text.contains("i/Enter ensure"), "{text}");

        press(&mut app, key(KeyCode::Char('i')));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("Install and enable proxy forwarding"),
            "{text}"
        );
        assert!(text.contains("Enter confirm"), "{text}");
        assert!(text.contains("Esc cancel"), "{text}");
        assert!(text.contains(":27890"), "{text}");

        app.net_confirm = None;
        app.net_busy = Some(NetBusy {
            idx: 0,
            channel: NetChannel::Proxy,
            alias: "alpha".into(),
            action: NetAction::Ensure,
            started: Instant::now(),
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("proxy operation"), "{text}");
        assert!(text.contains("install/repair"), "{text}");
        assert!(
            text.contains("Esc stays locked until this finishes"),
            "{text}"
        );
        assert!(text.contains("Ctrl-C copy"), "{text}");
        assert!(text.contains("q quit"), "{text}");
    }

    fn magpie_ready_probe(port: u16) -> MagpieProbe {
        MagpieProbe {
            ssh_error: None,
            listeners: vec![proxy::Listener {
                port,
                addr: "127.0.0.1".into(),
            }],
            reach: proxy::Reach::Ok {
                code: 200,
                latency_ms: 6,
            },
            installed: true,
            running: true,
            version: Some("0.1.6776".into()),
            provider: crate::magpie::ProviderCheck::Points,
        }
    }

    #[test]
    fn net_magpie_outcome_is_isolated_per_channel_and_invalidates_only_magpie() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            net_host("alpha", proxy::LocalStatus::Running),
            net_host("beta", proxy::LocalStatus::Missing),
        ];
        let mut app = net_app(&roles, hosts);
        app.proxy_seq = Arc::new(AtomicU64::new(10));
        app.net_busy = Some(NetBusy {
            idx: 0,
            channel: NetChannel::Magpie,
            alias: "alpha".into(),
            action: NetAction::Ensure,
            started: Instant::now(),
        });
        assert!(!app.net_seq_ok(0, NetChannel::Magpie, 99));
        assert!(app.net_seq_ok(0, NetChannel::Proxy, 1));
        assert!(app.net_seq_ok(1, NetChannel::Magpie, 1));

        let mut mlocal = LocalService::missing("local.remote-state.magpie.alpha".into());
        mlocal.status = proxy::LocalStatus::Running;
        mlocal.pid = Some(43);
        mlocal.forward = proxy::parse_forward("127.0.0.1:34250:127.0.0.1:3425");
        let outcome = OpOutcome {
            idx: 0,
            channel: NetChannel::Magpie,
            action: NetAction::Ensure,
            kind: OpKind::Ok,
            message: "Magpie tunnel usable on :34250".into(),
            local: Some(mlocal),
            probe: None,
            magpie: Some(magpie_ready_probe(34250)),
            checked_at: Some("12:34:56".into()),
        };
        let proxy_before = app.hosts[0].proxy.clone();
        finish_net_op(&mut app, outcome);
        assert!(app.net_busy.is_none());
        assert_eq!(app.proxy_min_seq[0][1], 11);
        assert_eq!(app.proxy_min_seq[0][0], 0);
        assert!(!app.net_seq_ok(0, NetChannel::Magpie, 10));
        assert!(app.net_seq_ok(0, NetChannel::Magpie, 11));
        assert!(
            app.net_seq_ok(0, NetChannel::Proxy, 1),
            "a magpie action must not invalidate proxy results"
        );
        let st = app.hosts[0].magpie.as_ref().unwrap();
        assert_eq!(st.local.status, proxy::LocalStatus::Running);
        assert_eq!(st.local.port(), Some(34250));
        assert_eq!(st.remote.checked_at.as_deref(), Some("12:34:56"));
        assert_eq!(st.health(&app.cfg.local.magpie, "alpha"), Health::Ok);
        // Proxy channel is untouched by a Magpie outcome.
        let proxy_after = app.hosts[0].proxy.clone().unwrap();
        let proxy_before = proxy_before.unwrap();
        assert_eq!(proxy_after.local.status, proxy_before.local.status);
        assert_eq!(
            proxy_after.remote.checked_at,
            proxy_before.remote.checked_at
        );
        assert!(
            app.notice.as_ref().unwrap().0.contains("magpie"),
            "{:?}",
            app.notice
        );
    }

    fn full_agent_probe() -> AgentProbe {
        let text = "GB\t1\nGM\t1\t0.1.6896\nGP\tpoints\t127.0.0.1:34250\nAX\t/home/u/.local/bin/magpie\nAR\tserve\n\
AL\t  Claude Code   mac/auto/x  ·  ~/.claude/settings.json\n\
AL\t  Pi   mac/group/demo  ·  ~/.pi/agent/settings.json\n\
AL\t  Codex   demo-current  ·  ~/.codex/config.toml\n\
AL\t  Antigravity CLI   —  ·  ~/.gemini/antigravity-cli/settings.json\n\
AM\tclaude\t0\tClaude Code model mac/auto/x\nAM\tpi\t0\tPi model mac/group/demo\n\
AM\tcodex\t0\tCodex model demo-current\nAM\tagy\t0\tAntigravity CLI model default\n\
PX\t0\tRemote magpie  mac\nPV\t  chat       http://127.0.0.1:34250/v1\n\
PV\t  key        sk-…abcd\nPV\t  models     2 exposed · fetched 2m ago\n\
PV\t             mac/auto/x  X\nPV\t             mac/group/demo  M\n\
AD\t1\tactive\t7897\t1\nAI\tyes\n";
        agent::parse_agent_probe(text, 34250)
    }

    fn missing_provider_probe() -> AgentProbe {
        let text =
            "GB\t1\nGM\t1\t0.1.6896\nGP\tmissing\tmac\nAX\t/home/u/.local/bin/magpie\nAR\tserve\n\
AL\t  Claude Code   CLI not found   ~/.claude/settings.json\n\
AM\tclaude\t0\t\nPX\t1\tno provider \"mac\"\nAD\t1\tactive\t7897\t1\nAI\tyes\n";
        agent::parse_agent_probe(text, 34250)
    }

    fn agent_test_host(alias: &str, probe: AgentProbe) -> Host {
        let mut h = net_host(alias, proxy::LocalStatus::Missing);
        h.agent = Some(AgentState {
            last: Some(probe),
            checked_at: Some("12:00:00".into()),
            checking: false,
        });
        h
    }

    fn agent_app<'a>(roles: &'a Roles, hosts: Vec<Host>) -> App<'a> {
        let mut app = net_app(roles, hosts);
        app.cfg.view = View::Agent;
        app.agent_min_seq = vec![0; app.hosts.len()];
        app
    }

    #[test]
    fn agent_board_workspace_keys_and_tabs() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            agent_test_host("alpha", full_agent_probe()),
            agent_test_host("beta", full_agent_probe()),
        ];
        let mut app = agent_app(&roles, hosts);

        // Board selection clamps at both ends and skips to first/last.
        assert_eq!(app.agent_selected, 0);
        press(&mut app, key(KeyCode::Up));
        assert_eq!(app.agent_selected, 0);
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.agent_selected, 1);
        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.agent_selected, 1);
        press(&mut app, key(KeyCode::Char('k')));
        assert_eq!(app.agent_selected, 0);
        press(&mut app, key(KeyCode::End));
        assert_eq!(app.agent_selected, 1);
        press(&mut app, key(KeyCode::Char('g')));
        assert_eq!(app.agent_selected, 0);

        // Board renders each heading once and asks Enter to open.
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 36)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let board = buffer_text(terminal.backend().buffer());
        // Matrix rows: the selected host carries the marker, the other row
        // is a plain aligned row; each host appears once.
        assert_eq!(board.matches("▸ alpha").count(), 1, "{board}");
        assert_eq!(
            board.matches("▌ alpha").count() + board.matches("▸ alpha").count(),
            1,
            "{board}"
        );
        assert_eq!(board.matches("beta").count(), 1, "{board}");
        assert!(board.contains("HOST"), "{board}");
        assert!(board.contains("Enter opens host workspace"), "{board}");
        assert!(board.contains("key ✓ set"), "{board}");

        // Enter opens the host workspace on its overview; `a` jumps to the
        // agent section.
        press(&mut app, key(KeyCode::Enter));
        let ws = app.workspace.as_ref().expect("workspace open");
        assert_eq!(ws.idx, 0);
        assert_eq!(ws.tab, WorkspaceTab::Overview);
        assert!(app.workspace_probe_due);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let overview = buffer_text(terminal.backend().buffer());
        assert!(overview.contains("[overview]"), "{overview}");
        assert!(overview.contains(" gpu "), "{overview}");
        assert!(overview.contains(" data "), "{overview}");
        assert!(overview.contains(" net "), "{overview}");
        assert!(overview.contains(" agent "), "{overview}");
        assert!(overview.contains("magpie"), "{overview}");
        assert!(
            overview.contains("g gpu · d data · n net · a agent"),
            "{overview}"
        );
        press(&mut app, key(KeyCode::Char('a')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Agent);
        assert_eq!(app.workspace.as_ref().unwrap().selected_agent, 0);
        assert!(app.agent_checked.is_empty());

        // Checkboxes start empty and toggle only the selected agent.
        press(&mut app, key(KeyCode::Char(' ')));
        assert!(app.agent_checked.contains("claude"));
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.workspace.as_ref().unwrap().selected_agent, 2);
        press(&mut app, key(KeyCode::Up));
        press(&mut app, key(KeyCode::Char(' ')));
        assert!(app.agent_checked.contains("pi"));
        assert!(!app.agent_checked.contains("codex"));
        press(&mut app, key(KeyCode::Char(' ')));
        assert!(!app.agent_checked.contains("pi"));
        press(&mut app, key(KeyCode::Up));
        assert_eq!(app.workspace.as_ref().unwrap().selected_agent, 0);

        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let ws_text = buffer_text(terminal.backend().buffer());
        assert!(ws_text.contains("[agent]"), "{ws_text}");
        assert!(ws_text.contains(" net "), "{ws_text}");
        assert!(ws_text.contains("[x] Claude Code"), "{ws_text}");
        assert!(ws_text.contains("[ ] Pi"), "{ws_text}");
        assert!(ws_text.contains("default → mac/auto/x"), "{ws_text}");
        assert!(ws_text.contains("gateway key"), "{ws_text}");
        assert!(ws_text.contains("Apply"), "{ws_text}");
        let (copy, _) = app.panel_text();
        assert!(copy.contains("[x] Claude Code"), "{copy}");
        assert_eq!(copy.matches("▌ alpha").count(), 1, "{copy}");

        // Tab / arrows cycle through every host section; number keys jump
        // directly; Esc closes and clears transient checks, picks and key.
        press(&mut app, key(KeyCode::Tab));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Overview);
        press(&mut app, key(KeyCode::Right));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Gpu);
        press(&mut app, key(KeyCode::Left));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Overview);
        press(&mut app, key(KeyCode::BackTab));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Agent);
        press(&mut app, key(KeyCode::Char('4')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Net);
        press(&mut app, key(KeyCode::Char('5')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Agent);

        app.agent_models
            .insert("claude".into(), "mac/group/demo".into());
        app.agent_key = Some(PendingKey {
            label: "new key 'alpha' on this Mac".into(),
            spec: KeySpec::Create {
                name: "alpha".into(),
            },
        });
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.workspace.is_none());
        assert!(app.agent_checked.is_empty());
        assert!(app.agent_models.is_empty());
        assert!(app.agent_key.is_none());

        // q still quits from the board.
        assert!(press(&mut app, key(KeyCode::Char('q'))));
    }

    #[test]
    fn agent_board_enter_a_n_open_host_workspace_sections_and_title_says_provider_ready() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            agent_test_host("alpha", full_agent_probe()),
            agent_test_host("beta", full_agent_probe()),
        ];
        let mut app = agent_app(&roles, hosts);

        let mut terminal = ratatui::Terminal::new(TestBackend::new(150, 36)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let board = buffer_text(terminal.backend().buffer());
        assert!(board.contains("provider ready"), "{board}");
        assert!(!board.contains(" 0 ready"), "{board}");
        assert!(board.contains("a agent · n net"), "{board}");

        // Select beta: Enter opens the host workspace overview; a/n open the
        // same host directly on their section.
        press(&mut app, key(KeyCode::Char('j')));
        press(&mut app, key(KeyCode::Char('n')));
        let ws = app.workspace.as_ref().expect("workspace open via n");
        assert_eq!(ws.idx, 1);
        assert_eq!(ws.tab, WorkspaceTab::Net);
        press(&mut app, key(KeyCode::Esc));
        press(&mut app, key(KeyCode::Char('a')));
        let ws = app.workspace.as_ref().expect("workspace open via a");
        assert_eq!(ws.idx, 1);
        assert_eq!(ws.tab, WorkspaceTab::Agent);
        press(&mut app, key(KeyCode::Esc));
        press(&mut app, key(KeyCode::Enter));
        let ws = app.workspace.as_ref().expect("workspace open via Enter");
        assert_eq!(ws.idx, 1);
        assert_eq!(ws.tab, WorkspaceTab::Overview);
    }

    #[test]
    fn failed_apply_retains_key_secret_for_retry_and_success_clears_it() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(
            &roles,
            vec![agent_test_host("alpha", missing_provider_probe())],
        );
        app.open_workspace(0);
        let secret = ["test", "retained", "secret"].join("-");
        let retry = PendingKey {
            label: "new key 'alpha' on this Mac".into(),
            spec: KeySpec::Created {
                secret: secret.clone(),
            },
        };
        let failed = AgentReport {
            retry_installs: Vec::new(),
            title: "Apply · alpha".into(),
            steps: vec![Step {
                ok: false,
                text: "Provider mac: connection failed".into(),
            }],
            manual: Vec::new(),
            notes: Vec::new(),
        };
        finish_agent_done(
            &mut app,
            0,
            AgentJobKind::Apply,
            failed,
            None,
            None,
            Some(retry.clone()),
        );
        let kept = app.agent_key.as_ref().expect("failed Apply retains key");
        assert_eq!(kept.label, "new key 'alpha' on this Mac");
        match &kept.spec {
            KeySpec::Created {
                secret: kept_secret,
            } => assert_eq!(kept_secret, &secret),
            _ => panic!("expected retained created key"),
        }
        let notice = &app.notice.as_ref().unwrap().0;
        assert!(
            notice.contains("gateway key retained in memory for retry"),
            "{notice}"
        );
        assert!(
            !notice.contains(&secret),
            "secret leaked in notice: {notice}"
        );
        assert!(!kept.label.contains(&secret));

        // Next Apply sees the retained key and goes straight to confirmation
        // instead of opening the key menu or creating another local key.
        app.agent_report = None;
        press(&mut app, key(KeyCode::Char('a')));
        assert!(
            app.agent_key_menu.is_none(),
            "retained key must skip key menu"
        );
        assert!(app.agent_confirm.is_some());
        app.agent_confirm = None;

        // Success clears the retained secret even if a retry value was passed.
        let ok_report = AgentReport {
            retry_installs: Vec::new(),
            title: "Apply · alpha".into(),
            steps: vec![Step {
                ok: true,
                text: "Done".into(),
            }],
            manual: Vec::new(),
            notes: Vec::new(),
        };
        finish_agent_done(
            &mut app,
            0,
            AgentJobKind::Apply,
            ok_report,
            None,
            None,
            Some(retry.clone()),
        );
        assert!(app.agent_key.is_none(), "success must drop the key secret");

        // Update failures never retain a gateway key.
        finish_agent_done(
            &mut app,
            0,
            AgentJobKind::Update,
            AgentReport {
                retry_installs: Vec::new(),
                title: "Update Magpie · alpha".into(),
                steps: Vec::new(),
                manual: Vec::new(),
                notes: Vec::new(),
            },
            None,
            None,
            Some(retry),
        );
        assert!(app.agent_key.is_none());
    }

    #[test]
    fn agent_key_menu_removes_local_key_only_after_confirmation() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(
            &roles,
            vec![agent_test_host("alpha", missing_provider_probe())],
        );
        app.open_workspace(0);
        let removable = GatewayKey {
            id: "k1".into(),
            name: "laptop".into(),
            state: "enabled".into(),
            masked: "sk-…abcd".into(),
            access: "full".into(),
        };
        press(&mut app, key(KeyCode::Char('k')));
        {
            let menu = app.agent_key_menu.as_mut().unwrap();
            menu.loading = false;
            menu.keys = vec![removable];
            menu.selected = 2;
        }
        press(&mut app, key(KeyCode::Char('d')));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::ConfirmRemove);
            assert_eq!(menu.remove_target.as_ref().unwrap().id, "k1");
            assert_eq!(menu.keys.len(), 1);
        }
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(
            shown.contains("Remove local gateway key 'laptop'?"),
            "{shown}"
        );
        assert!(shown.contains("magpie gateway-key remove"), "{shown}");
        assert!(shown.contains("cannot be undone"), "{shown}");
        // Esc backs out without changing the list or calling the CLI.
        press(&mut app, key(KeyCode::Esc));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::List);
            assert!(menu.remove_target.is_none());
            assert_eq!(menu.keys.len(), 1);
        }

        // A failed CLI removal keeps the key listed and reports the error.
        app.agent_key = Some(PendingKey {
            label: "existing key 'laptop'".into(),
            spec: KeySpec::Existing {
                secret: "test-secret".into(),
            },
        });
        press(&mut app, key(KeyCode::Char('d')));
        apply_agent_key_removed(
            &mut app,
            Err("magpie gateway-key remove failed: busy".into()),
        );
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::List);
            assert_eq!(menu.keys.len(), 1);
            assert!(!menu.removing);
            assert!(menu.error.as_deref().unwrap().contains("busy"));
        }
        assert!(app.agent_key.is_some(), "failed removal leaves pending key");

        // Success updates the list and clears a pending selection for that key.
        press(&mut app, key(KeyCode::Char('d')));
        apply_agent_key_removed(&mut app, Ok(()));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::List);
            assert!(menu.keys.is_empty());
            assert!(menu.error.is_none());
            let info = menu.info.as_deref().unwrap();
            assert!(
                info.contains("removed local gateway key 'laptop' (k1)"),
                "{info}"
            );
            assert!(info.contains("pending key selection cleared"), "{info}");
        }
        assert!(app.agent_key.is_none());

        // While the CLI call is in flight the menu locks all keys, including Esc.
        let menu = app.agent_key_menu.as_mut().unwrap();
        menu.stage = KeyMenuStage::ConfirmRemove;
        menu.removing = true;
        menu.remove_target = Some(GatewayKey {
            id: "k1".into(),
            name: "laptop".into(),
            state: "enabled".into(),
            masked: "sk-…abcd".into(),
            access: "full".into(),
        });
        press(&mut app, key(KeyCode::Esc));
        assert!(app.agent_key_menu.is_some());
        assert!(app.agent_key_menu.as_ref().unwrap().removing);
    }

    #[test]
    fn ctrl_c_copies_agent_report_and_q_quits_esc_backs() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        let make_report = || AgentReport {
            retry_installs: Vec::new(),
            title: "Apply · alpha".into(),
            steps: vec![Step {
                ok: false,
                text: "Provider mac: refresh failed".into(),
            }],
            manual: vec!["magpie provider refresh mac".into()],
            notes: Vec::new(),
        };
        app.agent_report = Some(make_report());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let (copy, _) = app.current_page_text();
        assert!(copy.contains("Apply · alpha"), "{copy}");
        assert!(copy.contains("Provider mac: refresh failed"), "{copy}");
        assert!(copy.contains("magpie provider refresh mac"), "{copy}");
        assert!(!copy.contains("Enter / Esc back"), "{copy}");

        // Ctrl-C copies the report, Esc goes back, q quits fully.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!press(&mut app, ctrl_c));
        assert!(app.agent_report.is_some());
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.agent_report.is_none());
        app.agent_report = Some(make_report());
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.agent_report.is_some());
    }

    fn workspace_resource_host(alias: &str) -> Host {
        let mut h = agent_test_host(alias, full_agent_probe());
        let mut net = net_host(alias, proxy::LocalStatus::Running);
        h.proxy = net.proxy.take();
        h.magpie = net.magpie.take();
        h.online = true;
        h.tried = true;
        h.info = Some(model::HostInfo {
            hostname: "node-a".into(),
            kernel: "6.8.0".into(),
            nproc: 64,
            load: [1.25, 0.8, 0.5],
            uptime: 90_000,
            mem_total: 64 * 1024 * 1024,
            mem_avail: 32 * 1024 * 1024,
        });
        h.gpus = vec![
            model::Gpu {
                index: 0,
                name: "NVIDIA A100-SXM4-80GB".into(),
                util: 0,
                mem_used: 4096,
                mem_total: 81920,
                temp: 35,
                power: 50.0,
                ..Default::default()
            },
            model::Gpu {
                index: 1,
                name: "NVIDIA A100-SXM4-80GB".into(),
                util: 80,
                mem_used: 81920 - 20480,
                mem_total: 81920,
                temp: 70,
                power: 300.0,
                ..Default::default()
            },
        ];
        h.fs = vec![
            model::Fs {
                mount: "/".into(),
                fstype: "ext4".into(),
                source: "/dev/sda".into(),
                size: 200 * 1024 * 1024,
                used: 100 * 1024 * 1024,
                avail: 100 * 1024 * 1024,
            },
            model::Fs {
                mount: "/data".into(),
                fstype: "ext4".into(),
                source: "/dev/sdb".into(),
                size: 100 * 1024 * 1024,
                used: 40 * 1024 * 1024,
                avail: 60 * 1024 * 1024,
            },
        ];
        h.layout = Some(local::HostLayout {
            host: alias.into(),
            name: "demo".into(),
            paths: vec![("DATA".into(), "/data".into())],
        });
        h
    }

    #[test]
    fn host_workspace_overview_collects_all_sections_and_tabs() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![workspace_resource_host("alpha")]);
        app.cfg.show_ram = true;

        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let board = buffer_text(terminal.backend().buffer());
        assert!(board.contains("Enter workspace"), "{board}");

        press(&mut app, key(KeyCode::Enter));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Overview);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let overview = buffer_text(terminal.backend().buffer());
        for needle in [
            "[overview]",
            " gpu ",
            " data ",
            " net ",
            " agent ",
            "node-a",
            "64c",
            "load 1.25",
            "RAM 32/64G 50%",
            "max free 76G",
            "1/2 idle",
            "demo  DATA",
            "/data",
            "net      proxy",
            "magpie",
            "agents",
        ] {
            assert!(overview.contains(needle), "missing {needle:?}:\n{overview}");
        }
        assert_eq!(overview.matches("local  proxy").count(), 1, "{overview}");
        assert_eq!(overview.matches("▌ alpha").count(), 1, "{overview}");

        // Overview shortcuts jump directly to the collected sections.
        press(&mut app, key(KeyCode::Char('g')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Gpu);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let gpu = buffer_text(terminal.backend().buffer());
        assert!(gpu.contains("[gpu]"), "{gpu}");
        assert!(gpu.contains("GPU0"), "{gpu}");
        assert!(gpu.contains("A100 80G"), "{gpu}");
        assert_eq!(gpu.matches("▌ alpha").count(), 1, "{gpu}");
        let before = app.sort_free;
        press(&mut app, key(KeyCode::Char('s')));
        assert_ne!(app.sort_free, before);
        let need = app.need_mib;
        press(&mut app, key(KeyCode::Char('+')));
        assert_eq!(app.need_mib, need + NEED_STEP_MIB);

        press(&mut app, key(KeyCode::Char('1')));
        press(&mut app, key(KeyCode::Char('d')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Data);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let data = buffer_text(terminal.backend().buffer());
        assert!(data.contains("[data]"), "{data}");
        assert!(data.contains("MOUNT"), "{data}");
        assert!(data.contains("/data"), "{data}");
        assert!(data.contains("ext4"), "{data}");
        assert!(data.contains("100G"), "{data}");
        assert_eq!(data.matches("▌ alpha").count(), 1, "{data}");

        press(&mut app, key(KeyCode::Char('1')));
        press(&mut app, key(KeyCode::Char('n')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Net);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let net = buffer_text(terminal.backend().buffer());
        assert!(net.contains("[net]"), "{net}");
        assert!(net.contains("proxy"), "{net}");
        assert!(net.contains("magpie"), "{net}");
        assert!(
            net.contains("local running") || net.contains("local stopped"),
            "{net}"
        );
        assert_eq!(net.matches("▌ alpha").count(), 1, "{net}");

        press(&mut app, key(KeyCode::Char('1')));
        press(&mut app, key(KeyCode::Char('a')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Agent);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let agent = buffer_text(terminal.backend().buffer());
        assert!(agent.contains("[agent]"), "{agent}");
        assert!(agent.contains("[ ] Claude Code"), "{agent}");
    }

    #[test]
    fn host_workspace_loading_offline_and_probe_options() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        press(&mut app, key(KeyCode::Enter));
        let ws = app.workspace.clone().unwrap();
        let lines = workspace_lines(&app, &ws).0;
        let body: String = lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>() + "\n")
            .collect();
        assert!(body.contains("probing host resources…"), "{body}");
        assert!(body.contains("magpie"), "{body}");
        assert!(body.contains("agents"), "{body}");

        // A failed resource probe shows the error while keeping agent facts.
        app.hosts[0].tried = true;
        app.hosts[0].online = false;
        app.hosts[0].error = Some("timed out".into());
        let lines = workspace_lines(&app, &ws).0;
        let body: String = lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>() + "\n")
            .collect();
        assert!(body.contains("offline alpha"), "{body}");
        assert!(body.contains("timed out"), "{body}");
        assert!(body.contains("agents"), "{body}");

        // Resource probes always ask for GPU, memory, disk and processes even
        // though the agent view's regular collector is off.
        app.cfg.procs = true;
        let opts = workspace_probe_opts(&app);
        assert!(opts.gpu && opts.mem && opts.procs);
        app.cfg.procs = false;
        app.cfg.top = true;
        assert!(workspace_probe_opts(&app).procs);

        // `r` inside the workspace requests an immediate resource refresh.
        app.workspace_probe_due = false;
        press(&mut app, key(KeyCode::Char('r')));
        assert!(app.workspace_probe_due);
    }

    #[test]
    fn host_workspace_tabs_stay_within_narrow_widths() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![workspace_resource_host("alpha")]);
        press(&mut app, key(KeyCode::Enter));
        for w in [60usize, 80, 100, 120, 160] {
            app.width = w;
            for tab in WorkspaceTab::ALL {
                app.workspace.as_mut().unwrap().tab = tab;
                let ws = app.workspace.clone().unwrap();
                let (lines, _) = workspace_lines(&app, &ws);
                assert!(!lines.is_empty(), "w={w} tab={:?}", tab);
                for line in &lines {
                    let used: usize = line.segs.iter().map(|s| s.width()).sum();
                    assert!(
                        used <= w,
                        "w={w} tab={:?} width={used}: {}",
                        tab,
                        line.segs
                            .iter()
                            .map(|s| s.text.as_str())
                            .collect::<String>()
                    );
                }
            }
        }
    }

    #[test]
    fn responsive_contract_holds_for_top_views_and_footers() {
        use unicode_width::UnicodeWidthStr;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![workspace_resource_host("alpha")]);
        for w in [60usize, 80, 100, 120, 160] {
            app.width = w;
            for view in [View::All, View::Gpu, View::Data, View::Net, View::Agent] {
                app.cfg.view = view;
                app.cfg.free_rank = false;
                app.workspace = None;
                let lines = if view == View::Net {
                    render::build_net_view(&app.hosts, &app.cfg, w, Some(0)).lines
                } else {
                    render::build(
                        view,
                        &app.hosts,
                        &app.cfg,
                        &roles,
                        w,
                        app.sort_free,
                        &app.stable,
                        app.total_mib,
                    )
                };
                assert!(!lines.is_empty(), "w={w} view={view:?}");
                for line in &lines {
                    let used: usize = line.segs.iter().map(render::Seg::width).sum();
                    assert!(
                        used <= w,
                        "w={w} view={view:?} width={used}: {:?}",
                        line.segs
                            .iter()
                            .map(|s| s.text.as_str())
                            .collect::<String>()
                    );
                }
                let footer = footer_text(&app);
                assert!(
                    UnicodeWidthStr::width(footer.as_str()) <= w,
                    "w={w} view={view:?} footer clipped: {footer:?}"
                );
                assert!(footer.contains('?'), "w={w} view={view:?}: {footer:?}");
            }
            // GPU rank mode footer (compatibility `free` alias).
            app.cfg.view = View::Gpu;
            app.cfg.free_rank = true;
            let footer = footer_text(&app);
            assert!(
                UnicodeWidthStr::width(footer.as_str()) <= w,
                "w={w} rank footer clipped: {footer:?}"
            );
            app.cfg.free_rank = false;
            // Workspace footers for every tab.
            app.open_workspace(0);
            for tab in WorkspaceTab::ALL {
                app.workspace.as_mut().unwrap().tab = tab;
                let footer = footer_text(&app);
                assert!(
                    UnicodeWidthStr::width(footer.as_str()) <= w,
                    "w={w} tab={tab:?} footer clipped: {footer:?}"
                );
            }
            app.close_workspace();
        }
        // Host field stays valid; no panic on draw at the narrowest width.
        app.cfg.view = View::Agent;
        app.width = 60;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("alpha"), "{text}");
        assert!(text.contains("magpie"), "{text}");
    }

    #[test]
    fn long_modal_scrolls_with_its_footer_pinned_on_a_short_terminal() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.agent_report = Some(AgentReport {
            retry_installs: Vec::new(),
            title: "Apply · alpha".into(),
            steps: (0..40)
                .map(|i| Step {
                    ok: i != 5,
                    text: format!("step {i:02} finished with a long diagnostic line"),
                })
                .collect(),
            manual: vec![
                "manual line A that should only be visible after scrolling".into(),
                "manual line B that should only be visible after scrolling".into(),
            ],
            notes: vec!["final note at the very bottom".into()],
        });
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let first = buffer_text(terminal.backend().buffer());
        assert!(first.contains("Apply · alpha"), "{first}");
        assert!(
            first.contains("more ↓ (PgDn)"),
            "overflow indicator missing: {first}"
        );
        assert!(first.contains("step 00"), "{first}");
        assert!(!first.contains("step 39"), "body should overflow: {first}");
        assert!(
            first.contains("Enter / Esc back"),
            "pinned footer missing: {first}"
        );
        assert!(
            first.contains("Ctrl-C copy"),
            "pinned footer truncated: {first}"
        );
        assert!(app.modal_scroll_max.get() > 0);

        // PgDn scrolls the body while the footer stays pinned.
        for _ in 0..20 {
            press(&mut app, key(KeyCode::PageDown));
        }
        assert!(app.modal_scroll > 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let last = buffer_text(terminal.backend().buffer());
        assert!(last.contains("step 39"), "{last}");
        assert!(last.contains("final note at the very bottom"), "{last}");
        assert!(
            last.contains("Enter / Esc back"),
            "footer must stay pinned: {last}"
        );
        assert!(
            last.contains("more ↑") || !last.contains("more ↓ (PgDn)"),
            "scroll indicator should reflect bottom: {last}"
        );

        // Changing the modal stage/report resets the shared scroll offset.
        press(&mut app, key(KeyCode::Esc));
        assert!(app.agent_report.is_none());
        app.agent_report = Some(AgentReport {
            retry_installs: Vec::new(),
            title: "Update · alpha".into(),
            steps: vec![Step {
                ok: true,
                text: "short report".into(),
            }],
            manual: Vec::new(),
            notes: Vec::new(),
        });
        press(&mut app, key(KeyCode::Char('x')));
        assert_eq!(app.modal_scroll, 0);
    }

    #[test]
    fn help_overlay_opens_scrolls_and_closes() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        press(&mut app, key(KeyCode::Char('?')));
        assert!(app.help_open);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("help"), "{text}");
        assert!(text.contains("fleet keys"), "{text}");
        assert!(text.contains("glyphs and state words"), "{text}");
        assert!(text.contains("Esc close"), "{text}");
        assert!(text.contains("Ctrl-C copy"), "{text}");
        assert!(text.contains("q quit"), "{text}");
        assert!(
            text.contains("more ↓ (PgDn)"),
            "help should overflow 24 rows: {text}"
        );
        assert!(app.modal_scroll_max.get() > 0);

        press(&mut app, key(KeyCode::PageDown));
        assert!(app.modal_scroll > 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let scrolled = buffer_text(terminal.backend().buffer());
        assert!(scrolled.contains("Esc close"), "{scrolled}");

        press(&mut app, key(KeyCode::Esc));
        assert!(!app.help_open);
        // ? opens contextual workspace help.
        app.open_workspace(0);
        app.workspace.as_mut().unwrap().tab = WorkspaceTab::Agent;
        press(&mut app, key(KeyCode::Char('?')));
        assert!(app.help_open);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let ws = buffer_text(terminal.backend().buffer());
        assert!(ws.contains("host workspace keys"), "{ws}");
        assert!(ws.contains("harness proxy"), "{ws}");
        press(&mut app, key(KeyCode::Char('?')));
        assert!(!app.help_open);
    }

    #[test]
    fn agent_workspace_net_tab_routes_actions() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![
            net_host("alpha", proxy::LocalStatus::Missing),
            net_host("beta", proxy::LocalStatus::Stopped),
        ];
        let mut app = net_app(&roles, hosts);
        app.cfg.view = View::Agent;
        app.open_workspace(1);
        press(&mut app, key(KeyCode::Char('4')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Net);
        // Starts on the proxy channel; Down chooses Magpie.
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.workspace.as_ref().unwrap().selected_channel, 1);
        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.workspace.as_ref().unwrap().selected_channel, 1);
        press(&mut app, key(KeyCode::Char('i')));
        let confirm = app.net_confirm.as_ref().expect("magpie plan in workspace");
        assert_eq!(confirm.idx, 1);
        assert_eq!(confirm.channel, NetChannel::Magpie);
        assert_eq!(confirm.action, NetAction::Ensure);
        assert_eq!(confirm.alias, "beta");
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        press(&mut app, key(KeyCode::Esc));
        assert!(app.net_confirm.is_none());

        // Proxy channel stop also routes to the selected host only.
        press(&mut app, key(KeyCode::Char('k')));
        assert_eq!(app.workspace.as_ref().unwrap().selected_channel, 0);
        press(&mut app, key(KeyCode::Char('s')));
        let confirm = app.net_confirm.as_ref().expect("stop refusal plan");
        assert_eq!(confirm.idx, 1);
        assert_eq!(confirm.channel, NetChannel::Proxy);
        app.net_confirm = None;

        // Back on agent tab, keys no longer act on the net selection.
        press(&mut app, key(KeyCode::Tab));
        press(&mut app, key(KeyCode::Char('i')));
        assert!(app.net_confirm.is_none());
    }

    #[test]
    fn agent_apply_opens_key_menu_when_needed_and_create_default_flows_to_confirm() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(
            &roles,
            vec![agent_test_host("alpha", missing_provider_probe())],
        );
        app.open_workspace(0);

        // Missing provider/key: Apply opens the gateway key menu and does not
        // arm the job yet.
        press(&mut app, key(KeyCode::Char('a')));
        assert!(app.agent_confirm.is_none());
        assert!(app.pending_agent.is_none());
        {
            let menu = app.agent_key_menu.as_ref().expect("key menu");
            assert!(menu.then_apply);
            assert_eq!(menu.stage, KeyMenuStage::List);
            assert_eq!(menu.selected, 0);
        }
        // Simulate the local key-list thread finishing (or failing).
        app.agent_key_menu.as_mut().unwrap().loading = false;
        app.agent_key_menu.as_mut().unwrap().keys = vec![GatewayKey {
            id: "k1".into(),
            name: "laptop".into(),
            state: "enabled".into(),
            masked: "sk-…abcd".into(),
            access: "full".into(),
        }];
        // Default option creates a key named after the SSH alias.
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_key_menu.is_none());
        let chosen_key = app.agent_key.as_ref().expect("pending key");
        assert_eq!(chosen_key.label, "new key 'alpha' on this Mac");
        match &chosen_key.spec {
            KeySpec::Create { name } => assert_eq!(name, "alpha"),
            _ => panic!("expected create key"),
        }
        let confirm = app.agent_confirm.as_ref().expect("apply confirm");
        assert_eq!(confirm.idx, 0);
        assert_eq!(app.agent_confirm.as_ref().unwrap().idx, 0);

        // Esc cancels the confirm but keeps the chosen key for the next Apply.
        press(&mut app, key(KeyCode::Esc));
        assert!(app.agent_confirm.is_none());
        assert!(app.agent_key.is_some());
        press(&mut app, key(KeyCode::Char('a')));
        assert!(app.agent_key_menu.is_none(), "key already chosen");
        assert!(app.agent_confirm.is_some());
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_confirm.is_none());
        let job = app.pending_agent.as_ref().expect("pending apply job");
        assert_eq!(job.idx, 0);
        assert_eq!(job.kind, AgentJobKind::Apply);
    }

    #[test]
    fn agent_key_menu_custom_name_existing_paste_and_masking() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();
        let mut app = agent_app(
            &roles,
            vec![agent_test_host("alpha", missing_provider_probe())],
        );
        app.open_workspace(0);

        // Custom name: prefilled with the alias; invalid names stay in the
        // editor with an error, Esc returns to the list.
        press(&mut app, key(KeyCode::Char('k')));
        assert!(app.agent_key_menu.is_some());
        assert!(!app.agent_confirm.is_some());
        {
            let menu = app.agent_key_menu.as_mut().unwrap();
            menu.loading = false;
            menu.selected = 1;
        }
        press(&mut app, key(KeyCode::Enter));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::CustomName);
            assert_eq!(menu.custom_input, "alpha");
        }
        // Clear and type an invalid leading-dash name.
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, ctrl_u);
        for ch in "-bad".chars() {
            press(&mut app, key(KeyCode::Char(ch)));
        }
        press(&mut app, key(KeyCode::Enter));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::CustomName);
            assert!(menu.error.is_some());
            assert!(app.agent_key.is_none());
        }
        press(&mut app, key(KeyCode::Esc));
        assert_eq!(
            app.agent_key_menu.as_ref().unwrap().stage,
            KeyMenuStage::List
        );
        // Valid custom name.
        press(&mut app, key(KeyCode::Enter));
        press(&mut app, ctrl_u);
        for ch in "team-key".chars() {
            press(&mut app, key(KeyCode::Char(ch)));
        }
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_key_menu.is_none());
        let chosen_key = app.agent_key.as_ref().unwrap();
        assert_eq!(chosen_key.label, "new key 'team-key' on this Mac");
        match &chosen_key.spec {
            KeySpec::Create { name } => assert_eq!(name, "team-key"),
            _ => panic!("expected custom create"),
        }
        assert!(app.agent_confirm.is_none(), "then_apply was false");

        // Existing key: select from the list, then paste the secret (masked
        // on screen, never stored in the label).
        app.agent_key = None;
        press(&mut app, key(KeyCode::Char('k')));
        {
            let menu = app.agent_key_menu.as_mut().unwrap();
            menu.loading = false;
            menu.keys = vec![
                GatewayKey {
                    id: "k1".into(),
                    name: "laptop".into(),
                    state: "enabled".into(),
                    masked: "sk-…abcd".into(),
                    access: "full".into(),
                },
                GatewayKey {
                    id: "k2".into(),
                    name: "desk".into(),
                    state: "disabled".into(),
                    masked: "sk-…9999".into(),
                    access: "read-only".into(),
                },
            ];
            menu.selected = 3; // second existing key (2 + 1)
        }
        press(&mut app, key(KeyCode::Enter));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::PasteSecret);
            assert_eq!(menu.existing_label, "existing key 'desk'");
        }
        // Empty paste is rejected.
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_key_menu.as_ref().unwrap().error.is_some());
        let fake_secret = ["test", "paste", "secret"].join("-");
        for ch in fake_secret.chars() {
            press(&mut app, key(KeyCode::Char(ch)));
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(
            !shown.contains(&fake_secret),
            "secret leaked on screen:\n{shown}"
        );
        assert!(!shown.contains("test-paste"), "{shown}");
        assert!(shown.contains("••••"), "secret should be masked:\n{shown}");
        assert!(shown.contains("existing key 'desk'"), "{shown}");
        assert!(shown.contains("Paste it below"), "{shown}");
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_key_menu.is_none());
        let chosen_key = app.agent_key.as_ref().unwrap();
        assert_eq!(chosen_key.label, "existing key 'desk'");
        assert!(!chosen_key.label.contains(&fake_secret));
        match &chosen_key.spec {
            KeySpec::Existing { secret } => assert_eq!(secret, &fake_secret),
            _ => panic!("expected existing key"),
        }
        // Esc from paste clears the typed secret and returns to the list.
        app.agent_key = None;
        press(&mut app, key(KeyCode::Char('k')));
        {
            let menu = app.agent_key_menu.as_mut().unwrap();
            menu.loading = false;
            menu.keys.clear();
            menu.selected = 0;
        }
        press(&mut app, key(KeyCode::Enter)); // default alias, then_apply false
        app.agent_key = None;
        press(&mut app, key(KeyCode::Char('k')));
        {
            let menu = app.agent_key_menu.as_mut().unwrap();
            menu.loading = false;
            menu.keys = vec![GatewayKey {
                id: "k1".into(),
                name: "laptop".into(),
                state: "enabled".into(),
                masked: "sk-…abcd".into(),
                access: "full".into(),
            }];
            menu.selected = 2;
        }
        press(&mut app, key(KeyCode::Enter));
        press(&mut app, key(KeyCode::Char('x')));
        press(&mut app, key(KeyCode::Esc));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::List);
            assert!(menu.secret_input.is_empty());
        }
    }

    #[test]
    fn agent_model_picker_keeps_long_selection_visible() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut probe = full_agent_probe();
        probe.provider_models = (0..24).map(|i| format!("mac/model/{i}")).collect();
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", probe)]);
        app.open_workspace(0);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
        press(&mut app, key(KeyCode::Char('m')));
        press(&mut app, key(KeyCode::End));
        assert_eq!(app.agent_model_picker.as_ref().unwrap().selected, 24);
        assert!(
            app.modal_scroll > 0,
            "selected option must scroll into view"
        );
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("mac/model/23"), "{shown}");
    }

    #[test]
    fn agent_model_picker_update_and_tui_confirm_flows() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.open_workspace(0);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();

        // Model picker: default is option 0; Down reaches mac models; Enter
        // stores the selected override; reopening starts on the current pick.
        press(&mut app, key(KeyCode::Char('m')));
        let picker = app.agent_model_picker.as_ref().expect("model picker");
        assert_eq!(picker.agent_id, "claude");
        assert_eq!(picker.selected, 0);
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.agent_model_picker.as_ref().unwrap().selected, 2);
        press(&mut app, key(KeyCode::Up));
        assert_eq!(app.agent_model_picker.as_ref().unwrap().selected, 1);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("mac/auto/x"), "{shown}");
        assert!(shown.contains("mac/group/demo"), "{shown}");
        assert!(shown.contains("current (read-only)  mac/auto/x"), "{shown}");
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_model_picker.is_none());
        assert_eq!(
            app.agent_models.get("claude").map(String::as_str),
            Some("mac/auto/x")
        );
        press(&mut app, key(KeyCode::Char('m')));
        assert_eq!(app.agent_model_picker.as_ref().unwrap().selected, 1);
        press(&mut app, key(KeyCode::Up));
        press(&mut app, key(KeyCode::Enter));
        assert!(
            !app.agent_models.contains_key("claude"),
            "default clears override"
        );
        // Picker keys never leak to the workspace.
        press(&mut app, key(KeyCode::Char(' ')));
        assert!(app.agent_checked.contains("claude"));
        assert!(app.workspace.as_ref().is_some());

        // Update confirmation -> pending Update job on Enter, cancel on Esc.
        press(&mut app, key(KeyCode::Char('u')));
        assert!(app.agent_update_confirm.is_some());
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("update Magpie · alpha"), "{shown}");
        assert!(
            shown.contains("no proxy confirmed yet (rechecked before start"),
            "{shown}"
        );
        press(&mut app, key(KeyCode::Esc));
        assert!(app.agent_update_confirm.is_none());
        press(&mut app, key(KeyCode::Char('u')));
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_update_confirm.is_none());
        let job = app.pending_agent.as_ref().expect("pending update");
        assert_eq!(job.idx, 0);
        assert_eq!(job.kind, AgentJobKind::Update);
        app.pending_agent = None;

        // TUI: active daemon hands off directly; inactive daemon asks first.
        press(&mut app, key(KeyCode::Char('t')));
        let req = app.tui_request.take().expect("tui request");
        assert_eq!(req.alias, "alpha");
        assert_eq!(req.program.as_deref(), Some("/home/u/.local/bin/magpie"));
        assert_eq!(req.proxy_port, None);

        // With a confirmed remote proxy, the TUI handoff carries its port.
        {
            let host = &mut app.hosts[0];
            let st = host.proxy.as_mut().unwrap();
            st.remote.last = Some(RemoteProbe {
                ssh_error: None,
                env_present: true,
                env_port: Some(7897),
                listeners: vec![proxy::Listener {
                    port: 7897,
                    addr: "127.0.0.1".into(),
                }],
                reach: proxy::Reach::Ok {
                    code: 204,
                    latency_ms: 5,
                },
            });
        }
        press(&mut app, key(KeyCode::Char('t')));
        assert_eq!(app.tui_request.take().unwrap().proxy_port, Some(7897));

        // Inactive daemon: confirm modal first, Esc cancels, Enter hands off.
        if let Some(p) = app.hosts[0].agent.as_mut().unwrap().last.as_mut() {
            p.daemon_state = "failed".into();
            p.daemon_proxy_port = Some(7897);
        }
        press(&mut app, key(KeyCode::Char('t')));
        assert!(app.tui_request.is_none());
        let c = app.agent_tui_confirm.as_ref().expect("tui confirm");
        assert_eq!(c.alias, "alpha");
        assert_eq!(c.proxy_port, Some(7897));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("Run `magpie tui` on alpha"), "{shown}");
        press(&mut app, key(KeyCode::Esc));
        assert!(app.agent_tui_confirm.is_none());
        press(&mut app, key(KeyCode::Char('t')));
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_tui_confirm.is_none());
        let req = app.tui_request.take().expect("confirmed tui request");
        assert_eq!(req.proxy_port, Some(7897));

        // Not installed: update and TUI explain instead of arming anything.
        app.hosts[0].agent.as_mut().unwrap().last = Some(missing_provider_probe());
        app.hosts[0]
            .agent
            .as_mut()
            .unwrap()
            .last
            .as_mut()
            .unwrap()
            .magpie
            .installed = false;
        press(&mut app, key(KeyCode::Char('u')));
        assert!(app.agent_update_confirm.is_none());
        assert!(app.notice.as_ref().unwrap().0.contains("not installed"));
        press(&mut app, key(KeyCode::Char('t')));
        assert!(app.tui_request.is_none());
        assert!(app.agent_tui_confirm.is_none());
        assert!(app.notice.as_ref().unwrap().0.contains("not installed"));
    }

    #[test]
    fn agent_busy_locks_keys_and_stale_probes_are_ignored() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(
            &roles,
            vec![
                agent_test_host("alpha", full_agent_probe()),
                agent_test_host("beta", full_agent_probe()),
            ],
        );
        assert!(!app.modal_locked());
        app.open_workspace(0);
        app.agent_checked.insert("claude".into());
        app.agent_models
            .insert("claude".into(), "mac/group/demo".into());
        app.agent_key = Some(PendingKey {
            label: "new key 'alpha' on this Mac".into(),
            spec: KeySpec::Create {
                name: "alpha".into(),
            },
        });
        app.agent_seq = Arc::new(AtomicU64::new(10));
        app.agent_busy = Some(AgentBusy {
            idx: 0,
            alias: "alpha".into(),
            kind: AgentJobKind::Apply,
            started: Instant::now(),
            step_started: Instant::now(),
            progress: "working".into(),
            history: vec!["started".into()],
            cancel: Arc::new(AtomicBool::new(false)),
        });
        assert!(app.modal_locked());
        // q quits fully from every page; other action keys and Esc stay
        // locked while the job runs.
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(!press(&mut app, key(KeyCode::Char(' '))));
        assert!(!press(&mut app, key(KeyCode::Char('a'))));
        assert!(app.agent_confirm.is_none());
        assert!(app.pending_agent.is_none());

        // Fresh probes are dropped for a busy host and for stale sequences.
        let mut stale = full_agent_probe();
        stale.role = Some("stale-role".into());
        apply_agent_remote(&mut app, 0, 11, stale.clone(), "12:01:00".into());
        assert_eq!(
            app.hosts[0]
                .agent
                .as_ref()
                .unwrap()
                .last
                .as_ref()
                .unwrap()
                .role
                .as_deref(),
            Some("serve"),
            "busy host ignores probes"
        );
        app.agent_min_seq[1] = 10;
        apply_agent_remote(&mut app, 1, 9, stale.clone(), "12:01:00".into());
        assert_eq!(
            app.hosts[1]
                .agent
                .as_ref()
                .unwrap()
                .last
                .as_ref()
                .unwrap()
                .role
                .as_deref(),
            Some("serve"),
            "stale sequence ignored"
        );
        let mut fresh = full_agent_probe();
        fresh.role = Some("fresh-role".into());
        apply_agent_remote(&mut app, 1, 11, fresh.clone(), "12:02:00".into());
        let st = app.hosts[1].agent.as_ref().unwrap();
        assert_eq!(
            st.last.as_ref().unwrap().role.as_deref(),
            Some("fresh-role")
        );
        assert_eq!(st.checked_at.as_deref(), Some("12:02:00"));
        assert!(!st.checking);
        apply_agent_checking(&mut app, 1, 12, true);
        assert!(app.hosts[1].agent.as_ref().unwrap().checking);
        apply_agent_checking(&mut app, 1, 9, false);
        assert!(
            app.hosts[1].agent.as_ref().unwrap().checking,
            "stale checking flag ignored"
        );

        // Finishing the job cleans transient state, invalidates older probes
        // and opens the report modal.
        let report = AgentReport {
            retry_installs: Vec::new(),
            title: "Apply · alpha".into(),
            steps: vec![
                Step {
                    ok: true,
                    text: "Magpie daemon already active".into(),
                },
                Step {
                    ok: false,
                    text: "Provider mac: a gateway key is required".into(),
                },
            ],
            manual: Vec::new(),
            notes: Vec::new(),
        };
        finish_agent_done(
            &mut app,
            0,
            AgentJobKind::Apply,
            report,
            None,
            Some(fresh.clone()),
            None,
        );
        assert!(app.agent_busy.is_none());
        assert_eq!(app.agent_min_seq[0], 11);
        assert!(app.agent_key.is_none());
        assert!(app.agent_checked.is_empty());
        assert!(app.agent_models.is_empty());
        assert!(app.notice.as_ref().unwrap().0.contains("1 step(s) failed"));
        let rep = app.agent_report.as_ref().expect("report modal");
        assert_eq!(rep.title, "Apply · alpha");
        // Probe with seq 10 is stale now even though the host is idle.
        let mut older = full_agent_probe();
        older.role = Some("old-role".into());
        apply_agent_remote(&mut app, 0, 10, older, "12:03:00".into());
        assert_eq!(
            app.hosts[0]
                .agent
                .as_ref()
                .unwrap()
                .last
                .as_ref()
                .unwrap()
                .role
                .as_deref(),
            Some("fresh-role")
        );
        // q quits fully from the report modal without closing it; Esc/Enter
        // go back and close the modal.
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.agent_report.is_some());
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.agent_report.is_none());
        finish_agent_done(
            &mut app,
            0,
            AgentJobKind::Update,
            AgentReport {
                retry_installs: Vec::new(),
                title: "Update Magpie · alpha".into(),
                steps: Vec::new(),
                manual: Vec::new(),
                notes: Vec::new(),
            },
            None,
            None,
            None,
        );
        assert!(!press(&mut app, key(KeyCode::Char('a'))));
        assert!(app.agent_report.is_some());
        assert!(app.agent_confirm.is_none());
        press(&mut app, key(KeyCode::Enter));
        assert!(app.agent_report.is_none());
        assert!(app.workspace.is_some());
        // A stale completion for a different kind cannot clear a busy job.
        app.agent_busy = Some(AgentBusy {
            idx: 0,
            alias: "alpha".into(),
            kind: AgentJobKind::Update,
            started: Instant::now(),
            step_started: Instant::now(),
            progress: "working".into(),
            history: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
        });
        finish_agent_done(
            &mut app,
            0,
            AgentJobKind::Apply,
            AgentReport {
                retry_installs: Vec::new(),
                title: "old".into(),
                steps: Vec::new(),
                manual: Vec::new(),
                notes: Vec::new(),
            },
            None,
            None,
            None,
        );
        assert!(
            app.agent_busy.is_some(),
            "mismatched kind must not clear busy"
        );
    }

    #[test]
    fn agent_confirm_modal_shows_route_and_draws_overlays() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.open_workspace(0);
        app.agent_checked.insert("pi".into());
        app.agent_models
            .insert("pi".into(), "mac/group/demo".into());
        press(&mut app, key(KeyCode::Char('a')));
        let confirm = app.agent_confirm.as_ref().expect("confirm");
        assert_eq!(confirm.idx, 0);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("Apply"), "{shown}");
        assert!(
            shown.contains("keep the existing remote gateway key"),
            "{shown}"
        );
        assert!(
            shown.contains("no proxy confirmed yet (rechecked before start"),
            "{shown}"
        );
        assert!(
            shown.contains("Pi") && shown.contains("mac/group/demo"),
            "{shown}"
        );
        assert!(!shown.contains("Claude Code →"), "{shown}");
        assert!(!shown.contains("Claude Code:"), "{shown}");
        press(&mut app, key(KeyCode::Esc));

        app.agent_busy = Some(AgentBusy {
            idx: 0,
            alias: "alpha".into(),
            kind: AgentJobKind::Apply,
            started: Instant::now(),
            step_started: Instant::now(),
            progress: "Applying agent configuration".into(),
            history: vec![
                "Ensuring Magpie tunnel".into(),
                "Reading remote agent state".into(),
            ],
            cancel: Arc::new(AtomicBool::new(false)),
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("apply  alpha"), "{shown}");
        assert!(shown.contains("Applying agent configuration"), "{shown}");
        assert!(shown.contains("Ctrl-X cancel"), "{shown}");
        assert!(shown.contains("Ctrl-C copy"), "{shown}");
        assert!(shown.contains("secrets stay in the worker only"), "{shown}");
    }

    #[test]
    fn net_draw_names_channel_in_magpie_confirm_and_busy() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let hosts = vec![net_host("alpha", proxy::LocalStatus::Missing)];
        let mut app = net_app(&roles, hosts);
        let backend = TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        // Row 1 is alpha's magpie row.
        press(&mut app, key(KeyCode::Char('j')));
        assert_eq!(app.net_selected, 1);
        press(&mut app, key(KeyCode::Char('i')));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("magpie · Install and enable Magpie tunnel"),
            "{text}"
        );
        assert!(text.contains(":34250"), "{text}");
        assert!(
            text.contains("never modified by this action") || text.contains("remote Magpie"),
            "{text}"
        );

        app.net_confirm = None;
        app.net_busy = Some(NetBusy {
            idx: 0,
            channel: NetChannel::Magpie,
            alias: "alpha".into(),
            action: NetAction::Ensure,
            started: Instant::now(),
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("magpie operation"), "{text}");
        assert!(text.contains("install/repair"), "{text}");
    }

    #[test]
    fn agent_key_menu_default_name_collision_is_blocked_but_lists_existing_keys() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();
        let mut app = agent_app(
            &roles,
            vec![agent_test_host("alpha", missing_provider_probe())],
        );
        app.open_workspace(0);
        press(&mut app, key(KeyCode::Char('k')));
        {
            let menu = app.agent_key_menu.as_mut().unwrap();
            menu.loading = false;
            menu.keys = vec![GatewayKey {
                id: "k1".into(),
                name: "alpha".into(),
                state: "enabled".into(),
                masked: "sk-…abcd".into(),
                access: "full".into(),
            }];
            menu.selected = 0;
        }
        press(&mut app, key(KeyCode::Enter));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::List);
            assert!(
                app.agent_key.is_none(),
                "must not ask to create a duplicate"
            );
            let err = menu.error.as_deref().unwrap();
            assert!(
                err.contains("gateway key 'alpha' already exists on this Mac"),
                "{err}"
            );
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(
            shown.contains("'alpha' already exists on this Mac"),
            "{shown}"
        );
        assert!(
            shown.contains("alpha  ·  id k1  ·  enabled"),
            "existing keys remain visible: {shown}"
        );
        // Choosing the existing key below proceeds to the secret prompt.
        app.agent_key_menu.as_mut().unwrap().selected = 2;
        press(&mut app, key(KeyCode::Enter));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::PasteSecret);
            assert_eq!(menu.existing_label, "existing key 'alpha'");
        }
        // A custom name is still available for someone who wants a new key.
        press(&mut app, key(KeyCode::Esc));
        app.agent_key_menu.as_mut().unwrap().selected = 1;
        press(&mut app, key(KeyCode::Enter));
        {
            let menu = app.agent_key_menu.as_ref().unwrap();
            assert_eq!(menu.stage, KeyMenuStage::CustomName);
            assert_eq!(menu.custom_input, "alpha");
        }
    }

    #[test]
    fn ctrl_c_copies_busy_page_ctrl_x_cancels_and_q_quits() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut app = agent_app(
            &roles,
            vec![agent_test_host("alpha", missing_provider_probe())],
        );
        let cancel = Arc::new(AtomicBool::new(false));
        app.agent_busy = Some(AgentBusy {
            idx: 0,
            alias: "alpha".into(),
            kind: AgentJobKind::Apply,
            started: Instant::now(),
            step_started: Instant::now() - Duration::from_secs(65),
            progress: "Applying agent configuration".into(),
            history: vec!["Ensuring Magpie tunnel".into()],
            cancel: cancel.clone(),
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        // Ctrl-C copies the busy modal and no longer cancels the job.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!press(&mut app, ctrl_c), "Ctrl-C must not quit mid-job");
        assert!(!cancel.load(Ordering::Relaxed));
        let (copy, _) = app.current_page_text();
        assert!(copy.contains("Applying agent configuration"), "{copy}");
        assert!(copy.contains("01:05"), "{copy}");
        assert!(copy.contains("secrets stay in the worker only"), "{copy}");
        assert!(!copy.contains("Ctrl-X cancel"), "{copy}");

        // Ctrl-X stops the remote command and shows the report.
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert!(!press(&mut app, ctrl_x));
        assert!(cancel.load(Ordering::Relaxed));
        let busy = app.agent_busy.as_ref().unwrap();
        assert!(busy.progress.contains("cancelling"), "{}", busy.progress);
        assert!(busy.step_started.elapsed() < Duration::from_secs(5));

        // q quits fully from the busy page without altering the operation.
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.agent_busy.is_some());
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("cancelling"), "{shown}");
        assert!(
            shown.contains("Ctrl-X cancel (stops the remote script)"),
            "{shown}"
        );
        assert!(shown.contains("Ctrl-C copy"), "{shown}");
        assert!(shown.contains("secrets stay in the worker only"), "{shown}");
        assert!(shown.contains("00:00"), "{shown}");
    }

    #[test]
    fn step_elapsed_formats_minutes_and_hours() {
        assert_eq!(format_step_elapsed(Duration::from_secs(0)), "00:00");
        assert_eq!(format_step_elapsed(Duration::from_secs(65)), "01:05");
        assert_eq!(format_step_elapsed(Duration::from_secs(3599)), "59:59");
        assert_eq!(format_step_elapsed(Duration::from_secs(3600)), "1:00:00");
        assert_eq!(format_step_elapsed(Duration::from_secs(7325)), "2:02:05");
    }

    #[test]
    fn ctrl_c_copies_the_smallest_visible_page() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![card_host("beta", 0)]);
        app.cfg.view = View::All;
        app.opts.ssh = "/bin/false".into();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(160, 80)).unwrap();
        let draw_frame = |app: &mut App, terminal: &mut ratatui::Terminal<TestBackend>| {
            terminal.draw(|f| draw(f, app)).unwrap();
        };
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        // Root view: the visible list is copied.
        draw_frame(&mut app, &mut terminal);
        let (root, _) = app.current_page_text();
        assert!(root.contains("beta"), "{root}");
        assert!(root.contains("remote-state"), "{root}");

        // Workspace tab: the active tab is copied, not the hidden host list.
        app.open_workspace_tab(0, WorkspaceTab::Overview);
        draw_frame(&mut app, &mut terminal);
        let (overview, _) = app.current_page_text();
        assert!(overview.contains("[overview]"), "{overview}");
        assert!(overview.contains("STATUS"), "{overview}");

        // Help overlay is the smallest page while open.
        press(&mut app, key(KeyCode::Char('?')));
        draw_frame(&mut app, &mut terminal);
        let (help, _) = app.current_page_text();
        assert!(help.contains("host workspace keys"), "{help}");
        assert!(help.contains("smallest visible page"), "{help}");
        assert!(!help.contains("▌ beta"), "{help}");
        assert!(!press(&mut app, ctrl_c));
        assert!(app.help_open);
        assert!(app.notice.is_some());
        press(&mut app, key(KeyCode::Esc));
        assert!(!app.help_open);
        assert!(app.workspace.is_some());

        // Esc backs out of the workspace to the root list.
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.workspace.is_none());
        assert!(press(&mut app, key(KeyCode::Char('q'))));
    }

    #[test]
    fn global_q_quits_and_esc_only_goes_back() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);

        // Root page: Esc has nowhere to go back to, so it quits like q.
        assert!(press(&mut app, key(KeyCode::Esc)));
        assert!(press(&mut app, key(KeyCode::Char('q'))));

        // Filter prompt still types q; Esc cancels the prompt.
        press(&mut app, key(KeyCode::Char('/')));
        press(&mut app, key(KeyCode::Char('q')));
        assert_eq!(app.filter_input.as_deref(), Some("q"));
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.filter_input.is_none());

        // Help: q quits fully without closing help; Esc closes help.
        press(&mut app, key(KeyCode::Char('?')));
        assert!(app.help_open);
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.help_open);
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(!app.help_open);

        // Workspace: q quits fully without closing it; Esc goes back to list.
        press(&mut app, key(KeyCode::Char('a')));
        assert!(app.workspace.is_some());
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.workspace.is_some());
        assert!(!press(&mut app, key(KeyCode::Esc)));
        assert!(app.workspace.is_none());
    }

    fn harness_probe_configured() -> harness_proxy::HarnessProxyProbe {
        use harness_proxy::{AgyWrapperState, HarnessProxyProbe, NO_PROXY_CANON};
        let url = "http://127.0.0.1:27890";
        let mut env = HashMap::new();
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            env.insert(k.to_string(), url.to_string());
        }
        for k in ["NO_PROXY", "no_proxy"] {
            env.insert(k.to_string(), NO_PROXY_CANON.to_string());
        }
        HarnessProxyProbe {
            ssh_error: None,
            proxy_env_present: true,
            proxy_env_port: Some(27890),
            codex_file: true,
            codex_home_custom: false,
            codex_http: Some(url.into()),
            codex_https: Some(url.into()),
            codex_no: Some(NO_PROXY_CANON.into()),
            codex_daemon_active: true,
            codex_bin: true,
            agy_wrapper: AgyWrapperState::Complete,
            agy_wrapper_valid: true,
            agy_conflict: None,
            agy_bin: true,
            claude_file: true,
            claude_error: None,
            claude_env: env,
            claude_bin: true,
        }
    }

    #[test]
    fn harness_proxy_panel_is_agent_tab_only_defaults_set_and_green_when_configured() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        // Keep the panel's background probe harmless if a test opens it.
        app.opts.ssh = "true".into();

        // `p` is not bound on the board or the overview; it only opens from
        // the workspace Agent tab.
        press(&mut app, key(KeyCode::Char('p')));
        assert!(app.harness_proxy_panel.is_none());
        press(&mut app, key(KeyCode::Enter));
        press(&mut app, key(KeyCode::Char('p')));
        assert!(app.harness_proxy_panel.is_none());
        press(&mut app, key(KeyCode::Char('a')));
        press(&mut app, key(KeyCode::Char('p')));
        {
            let panel = app.harness_proxy_panel.as_ref().expect("panel");
            assert_eq!(panel.idx, 0);
            assert_eq!(panel.alias, "alpha");
            assert!(panel.loading);
            assert!(panel.probe.is_none());
            assert_eq!(panel.selected, 0);
            assert!(panel.set.contains("codex"));
            assert!(panel.set.contains("agy"));
            assert!(!panel.set.contains("claude"));
            assert!(panel.remove.is_empty());
            assert!(panel.request_seq > 0);
        }
        assert!(app.modal_locked());
        assert!(press(&mut app, key(KeyCode::Char('q'))));
        assert!(app.workspace.is_some());

        let seq = app.harness_proxy_panel.as_ref().unwrap().request_seq;
        let probe = harness_probe_configured();
        // A stale probe result must not overwrite the panel.
        let mut stale = probe.clone();
        stale.proxy_env_port = Some(1111);
        apply_harness_proxy_probe(&mut app, 0, seq.wrapping_sub(1), stale);
        assert!(app.harness_proxy_panel.as_ref().unwrap().probe.is_none());
        apply_harness_proxy_probe(&mut app, 0, seq, probe.clone());
        {
            let panel = app.harness_proxy_panel.as_ref().unwrap();
            assert!(!panel.loading);
            assert_eq!(panel.probe.as_ref(), Some(&probe));
        }
        for id in harness_proxy::IDS {
            let st = harness_proxy::row_state(id, &probe, Some(27890), None);
            assert_eq!(st, harness_proxy::ProxyRowState::Configured, "{id}");
            let (_, tone, _) = harness_state_visual(&st);
            assert_eq!(tone, Tone::Green, "{id} configured must be green");
        }

        let mut terminal = ratatui::Terminal::new(TestBackend::new(130, 42)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("harness proxy · alpha"), "{shown}");
        assert!(shown.contains("http://127.0.0.1:27890"), "{shown}");
        assert!(shown.contains("remote ~/.config/proxy.env"), "{shown}");
        assert!(shown.contains("Claude Code"), "{shown}");
        assert!(shown.contains("configured"), "{shown}");
        assert!(shown.contains("[x] set"), "{shown}");

        // Moving to agy and pressing x switches it from set to remove.
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Char('x')));
        {
            let panel = app.harness_proxy_panel.as_ref().unwrap();
            assert!(!panel.set.contains("agy"));
            assert!(panel.remove.contains("agy"));
            assert!(panel.set.contains("codex"));
        }
        press(&mut app, key(KeyCode::Enter));
        {
            let c = app.harness_proxy_confirm.as_ref().expect("confirm");
            assert_eq!(c.set, vec!["codex"]);
            assert_eq!(c.remove, vec!["agy"]);
            assert_eq!(c.port, Some(27890));
            assert_eq!(c.port_source, "remote ~/.config/proxy.env");
            assert!(c.restart_codex_daemon);
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let confirm = buffer_text(terminal.backend().buffer());
        assert!(confirm.contains("configure / update"), "{confirm}");
        assert!(confirm.contains("HTTP_PROXY"), "{confirm}");
        assert!(confirm.contains("http://127.0.0.1:27890"), "{confirm}");
        assert!(confirm.contains("remove / revert"), "{confirm}");
        assert!(confirm.contains("~/.bashrc"), "{confirm}");
        assert!(
            confirm.contains("no tunnel health/reachability check before writing"),
            "{confirm}"
        );
        assert!(
            confirm.contains("codex app-server daemon restart"),
            "{confirm}"
        );
        assert!(confirm.contains(".bak-rs-"), "{confirm}");

        // Esc returns to the panel with selections intact.
        press(&mut app, key(KeyCode::Esc));
        assert!(app.harness_proxy_confirm.is_none());
        assert!(app.harness_proxy_panel.is_some());
        press(&mut app, key(KeyCode::Enter));
        press(&mut app, key(KeyCode::Enter));
        let job = app.pending_agent.as_ref().expect("pending harness job");
        assert_eq!(job.kind, AgentJobKind::HarnessProxy);
        let h = job.harness.as_ref().expect("harness payload");
        assert_eq!(h.set, vec!["codex"]);
        assert_eq!(h.remove, vec!["agy"]);
        assert_eq!(h.port, Some(27890));
        assert!(h.restart_codex_daemon);

        // Esc closes the panel and unlocks the workspace.
        press(&mut app, key(KeyCode::Esc));
        assert!(app.harness_proxy_panel.is_none());
        assert!(!app.modal_locked());
    }

    #[test]
    fn harness_proxy_panel_removal_needs_no_port_and_set_requires_a_port() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.opts.ssh = "true".into();
        app.open_workspace(0);
        press(&mut app, key(KeyCode::Char('p')));
        let seq = app.harness_proxy_panel.as_ref().unwrap().request_seq;
        let mut probe = harness_probe_configured();
        probe.proxy_env_present = false;
        probe.proxy_env_port = None;
        probe.codex_daemon_active = false;
        apply_harness_proxy_probe(&mut app, 0, seq, probe);

        // Default set (Codex/agy) with no port is stopped before confirm.
        press(&mut app, key(KeyCode::Enter));
        assert!(app.harness_proxy_confirm.is_none());
        assert!(app
            .notice
            .as_ref()
            .unwrap()
            .0
            .contains("no configured remote proxy port"));

        // Turn off the default set boxes and pick Codex for removal only.
        press(&mut app, key(KeyCode::Char(' ')));
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Char(' ')));
        press(&mut app, key(KeyCode::Up));
        press(&mut app, key(KeyCode::Char('x')));
        press(&mut app, key(KeyCode::Enter));
        {
            let c = app.harness_proxy_confirm.as_ref().expect("removal confirm");
            assert!(c.set.is_empty());
            assert_eq!(c.remove, vec!["codex"]);
            assert_eq!(c.port, None);
            assert_eq!(c.port_source, "none");
            assert!(!c.restart_codex_daemon);
        }
        let mut terminal = ratatui::Terminal::new(TestBackend::new(130, 42)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("none needed for removal"), "{shown}");
        assert!(shown.contains("remove / revert"), "{shown}");
        assert!(shown.contains("drop the managed marker block"), "{shown}");
        assert!(
            shown.contains("no active Codex app-server daemon detected"),
            "{shown}"
        );
        press(&mut app, key(KeyCode::Enter));
        let h = app
            .pending_agent
            .as_ref()
            .and_then(|j| j.harness.as_ref())
            .expect("removal job");
        assert!(h.set.is_empty());
        assert_eq!(h.remove, vec!["codex"]);
        assert_eq!(h.port, None);
    }

    #[test]
    fn harness_proxy_panel_uses_local_tunnel_port_fallback_without_health_gate() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        // A stopped local LaunchAgent still has a configured forward port; it
        // is a valid fallback and reachability is not consulted.
        let host = agent_test_host("alpha", full_agent_probe());
        let mut app = agent_app(&roles, vec![host]);
        app.hosts[0].proxy = Some(ProxyState::new(net_local(
            "alpha",
            proxy::LocalStatus::Stopped,
        )));
        app.opts.ssh = "true".into();
        app.open_workspace(0);
        press(&mut app, key(KeyCode::Char('p')));
        let seq = app.harness_proxy_panel.as_ref().unwrap().request_seq;
        let mut probe = harness_probe_configured();
        probe.proxy_env_present = false;
        probe.proxy_env_port = None;
        probe.codex_daemon_active = false;
        apply_harness_proxy_probe(&mut app, 0, seq, probe);
        press(&mut app, key(KeyCode::Enter));
        let c = app.harness_proxy_confirm.as_ref().expect("confirm");
        assert_eq!(c.port, Some(27890));
        assert_eq!(c.port_source, "local tunnel LaunchAgent fallback");
        assert!(!c.restart_codex_daemon);
    }

    #[test]
    fn apply_confirm_offers_proxy_for_newly_installed_agents_and_p_toggles() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut probe = full_agent_probe();
        probe
            .agents
            .iter_mut()
            .find(|r| r.id == "codex")
            .unwrap()
            .installed = false;
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", probe)]);
        app.open_workspace(0);
        // Core row order is claude, pi, codex, agy.
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Char(' ')));
        assert!(app.agent_checked.contains("codex"));
        press(&mut app, key(KeyCode::Char('a')));
        assert!(app.agent_confirm.as_ref().is_some_and(|c| c.install_proxy));

        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 44)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(
            shown.contains("harness proxy for newly installed agents"),
            "{shown}"
        );
        assert!(
            shown.contains("[x] also configure harness proxy after install: Codex"),
            "{shown}"
        );
        assert!(shown.contains("p toggle"), "{shown}");
        assert!(shown.contains("7. after successful install"), "{shown}");

        press(&mut app, key(KeyCode::Char('p')));
        assert!(app.agent_confirm.as_ref().is_some_and(|c| !c.install_proxy));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(
            shown.contains("[ ] also configure harness proxy after install: Codex"),
            "{shown}"
        );
        assert!(!shown.contains("7. after successful install"), "{shown}");

        press(&mut app, key(KeyCode::Char('p')));
        press(&mut app, key(KeyCode::Enter));
        let job = app.pending_agent.as_ref().expect("pending apply");
        assert_eq!(job.kind, AgentJobKind::Apply);
        assert!(job.install_proxy);
        assert!(job.harness.is_none());

        // Already-installed agents have no install-time proxy prompt.
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.open_workspace(0);
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Char(' ')));
        press(&mut app, key(KeyCode::Char('a')));
        assert!(app.agent_confirm.is_some());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 44)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(
            !shown.contains("harness proxy for newly installed agents"),
            "{shown}"
        );
        assert!(shown.contains("Enter apply  ·  Esc cancel"), "{shown}");
    }

    #[test]
    fn footer_notice_stays_visible_with_long_workspace_hints() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![card_host("alpha", 0)]);
        app.cfg.view = View::All;
        app.opts.ssh = "/bin/false".into();
        press(&mut app, key(KeyCode::Enter));
        assert!(app.workspace.is_some());
        app.notice = Some((
            "audit-notice: Magpie TUI closed".into(),
            Tone::Yellow,
            Instant::now(),
            Duration::from_secs(5),
        ));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 28)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("audit-notice: Magpie TUI closed"), "{text}");
        assert!(
            text.contains("g gpu"),
            "workspace hints still visible: {text}"
        );

        // A long notice clips cleanly at the configured width instead of
        // pushing the footer over the screen edge.
        app.notice = Some((
            "long-notice-".repeat(20),
            Tone::Red,
            Instant::now(),
            Duration::from_secs(5),
        ));
        app.width = 60;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("long-notice-"), "{text}");
        assert!(text.contains("g gpu"), "{text}");
    }

    #[test]
    fn workspace_swallows_unhandled_root_keys_and_scrolls_its_own_content() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![card_host("alpha", 0), card_host("beta", 0)]);
        app.cfg.view = View::All;
        app.opts.ssh = "/bin/false".into();
        press(&mut app, key(KeyCode::Enter));
        assert!(app.workspace.is_some());
        let (need, total, sort, selected) = (
            app.need_mib,
            app.total_mib,
            app.sort_free,
            app.host_selected,
        );
        for c in ['+', '-', '[', ']', 's', 'i', 'u'] {
            assert!(!press(&mut app, key(KeyCode::Char(c))));
        }
        assert_eq!(app.need_mib, need, "+ must not leak to the root list");
        assert_eq!(app.total_mib, total, "[] must not leak to the root list");
        assert_eq!(app.sort_free, sort, "s must not leak to the root list");
        assert_eq!(app.host_selected, selected);
        assert!(app.net_confirm.is_none());
        assert!(app.agent_confirm.is_none());
        assert!(app.agent_key_menu.is_none());
        assert!(app.tui_request.is_none());

        // Plain scrolling keys still move the workspace body.
        press(&mut app, key(KeyCode::Char('d')));
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Data);
        app.scroll = 0;
        press(&mut app, key(KeyCode::Char('j')));
        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.scroll, 2);
        press(&mut app, key(KeyCode::Char(' ')));
        assert_eq!(app.scroll, 12);
        press(&mut app, key(KeyCode::Up));
        assert_eq!(app.scroll, 11);
        press(&mut app, key(KeyCode::Char('g')));
        assert_eq!(app.scroll, 0);
        press(&mut app, key(KeyCode::Char('G')));
        assert_eq!(app.scroll, u16::MAX);
        press(&mut app, key(KeyCode::Home));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn workspace_net_channel_clamps_before_acting() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = net_app(&roles, vec![net_host("alpha", proxy::LocalStatus::Missing)]);
        app.cfg.view = View::Agent;
        app.open_workspace(0);
        press(&mut app, key(KeyCode::Char('4')));
        app.workspace.as_mut().unwrap().selected_channel = usize::MAX;
        press(&mut app, key(KeyCode::Enter));
        let confirm = app.net_confirm.as_ref().expect("action plan");
        assert_eq!(confirm.channel, *NetChannel::ALL.last().unwrap());
    }

    #[test]
    fn agent_requests_explain_missing_and_failed_probes() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![Host::new("alpha".into())]);
        app.open_workspace(0);
        press(&mut app, key(KeyCode::Char('a')));
        assert!(app.notice.as_ref().unwrap().0.contains("no agent data yet"));
        assert!(app.agent_key_menu.is_none());
        assert!(app.agent_confirm.is_none());
        press(&mut app, key(KeyCode::Char('t')));
        assert!(app.notice.as_ref().unwrap().0.contains("no agent data yet"));
        assert!(app.tui_request.is_none());
        press(&mut app, key(KeyCode::Char('u')));
        assert!(app.notice.as_ref().unwrap().0.contains("no agent data yet"));
        assert!(app.agent_update_confirm.is_none());

        let mut probe = full_agent_probe();
        probe.ssh_error = Some("ssh down".into());
        let mut app = agent_app(&roles, vec![agent_test_host("beta", probe)]);
        app.open_workspace(0);
        for c in ['a', 't', 'u'] {
            press(&mut app, key(KeyCode::Char(c)));
            let notice = &app.notice.as_ref().unwrap().0;
            assert!(
                notice.contains("agent probe failed: ssh down"),
                "{c}: {notice}"
            );
        }
        assert!(app.agent_key_menu.is_none());
        assert!(app.agent_confirm.is_none());
        assert!(app.tui_request.is_none());
        assert!(app.agent_update_confirm.is_none());
    }

    #[test]
    fn mouse_wheel_scrolls_the_visible_modal_or_root_list() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.agent_report = Some(AgentReport {
            retry_installs: Vec::new(),
            title: "Apply · alpha".into(),
            steps: (0..40)
                .map(|i| Step {
                    ok: true,
                    text: format!("step {i:02}"),
                })
                .collect(),
            manual: Vec::new(),
            notes: Vec::new(),
        });
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let max = app.modal_scroll_max.get();
        assert!(max > 0);

        let root_before = app.scroll;
        handle_mouse_scroll(&mut app, 3);
        assert_eq!(app.modal_scroll, 3);
        assert_eq!(
            app.scroll, root_before,
            "root list must not move under modal"
        );
        for _ in 0..100 {
            handle_mouse_scroll(&mut app, 3);
        }
        assert_eq!(app.modal_scroll, max);
        handle_mouse_scroll(&mut app, -3);
        assert_eq!(app.modal_scroll, max.saturating_sub(3));
        handle_mouse_scroll(&mut app, -10_000);
        assert_eq!(app.modal_scroll, 0);

        // No modal: the wheel scrolls the root list again.
        app.agent_report = None;
        app.scroll = 5;
        handle_mouse_scroll(&mut app, 3);
        assert_eq!(app.scroll, 8);
        handle_mouse_scroll(&mut app, -3);
        assert_eq!(app.scroll, 5);
        assert_eq!(app.modal_scroll, 0);
    }

    #[test]
    fn interactive_install_handoff_is_available_from_report_and_agent_tab() {
        use ratatui::backend::TestBackend;
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.open_workspace(0);
        assert_eq!(app.workspace.as_ref().unwrap().tab, WorkspaceTab::Agent);

        // Workspace Agent tab: `i` runs the selected core agent's tty installer.
        press(&mut app, key(KeyCode::Char('i')));
        let req = app
            .install_request
            .take()
            .expect("Claude interactive install");
        assert_eq!(req.alias, "alpha");
        assert_eq!(req.id, "claude");
        assert_eq!(req.title, "install Claude Code");
        assert!(
            req.script
                .contains("rs_install_from_url_tty https://claude.ai/install.sh bash"),
            "{}",
            req.script
        );
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Char('i')));
        let req = app.install_request.take().expect("Pi interactive install");
        assert_eq!(req.id, "pi");
        assert_eq!(req.title, "install Pi");
        assert!(
            req.script
                .contains("rs_install_from_url_tty https://pi.dev/install.sh sh"),
            "{}",
            req.script
        );
        press(&mut app, key(KeyCode::Down));
        press(&mut app, key(KeyCode::Down));
        assert_eq!(app.workspace.as_ref().unwrap().selected_agent, 3);
        press(&mut app, key(KeyCode::Char('i')));
        assert!(app.install_request.is_none());
        assert!(app
            .notice
            .as_ref()
            .unwrap()
            .0
            .contains("no automated interactive installer"));

        // Report modal: `i` retries the first failed installer from the report.
        app.agent_report = Some(AgentReport {
            title: "Apply · alpha".into(),
            steps: vec![Step {
                ok: false,
                text: "Install Pi: installer failed: No terminal detected".into(),
            }],
            manual: Vec::new(),
            notes: Vec::new(),
            retry_installs: vec![agent_ops::RetryInstall {
                id: "pi".into(),
                label: "Pi".into(),
                script: "echo interactive-retry".into(),
            }],
        });
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = buffer_text(terminal.backend().buffer());
        assert!(shown.contains("interactive installer available"), "{shown}");
        assert!(shown.contains("i run installer interactively"), "{shown}");
        assert!(!press(&mut app, key(KeyCode::Char('i'))));
        let req = app.install_request.take().expect("report retry request");
        assert_eq!(req.alias, "alpha");
        assert_eq!(req.id, "pi");
        assert_eq!(req.title, "install Pi");
        assert_eq!(req.script, "echo interactive-retry");
        assert!(app.agent_report.is_some(), "the report stays until closed");

        // No retry entries: `i` is a no-op with a helpful notice.
        app.agent_report.as_mut().unwrap().retry_installs.clear();
        press(&mut app, key(KeyCode::Char('i')));
        assert!(app.install_request.is_none());
        assert!(app
            .notice
            .as_ref()
            .unwrap()
            .0
            .contains("no failed installer"));

        // A host workspace is required for retry; without it, explain.
        app.agent_report.as_mut().unwrap().retry_installs = vec![agent_ops::RetryInstall {
            id: "pi".into(),
            label: "Pi".into(),
            script: "echo retry".into(),
        }];
        app.close_workspace();
        press(&mut app, key(KeyCode::Char('i')));
        assert!(app.install_request.is_none());
        assert!(app
            .notice
            .as_ref()
            .unwrap()
            .0
            .contains("open the host workspace"));
    }

    #[test]
    fn failed_install_retry_restores_checked_agents_and_models() {
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let mut app = agent_app(&roles, vec![agent_test_host("alpha", full_agent_probe())]);
        app.open_workspace(0);
        app.agent_checked.insert("pi".into());
        app.agent_checked.insert("claude".into());
        app.agent_models
            .insert("pi".into(), "mac/group/demo".into());
        app.apply_retry_selection = Some((app.agent_checked.clone(), app.agent_models.clone()));
        let report = AgentReport {
            title: "Apply · alpha".into(),
            steps: vec![Step {
                ok: false,
                text: "Install Pi: installer failed: No terminal detected".into(),
            }],
            manual: Vec::new(),
            notes: Vec::new(),
            retry_installs: vec![agent_ops::RetryInstall {
                id: "pi".into(),
                label: "Pi".into(),
                script: "echo".into(),
            }],
        };
        finish_agent_done(&mut app, 0, AgentJobKind::Apply, report, None, None, None);
        assert!(app.agent_checked.contains("pi"));
        assert!(app.agent_checked.contains("claude"));
        assert_eq!(
            app.agent_models.get("pi").map(String::as_str),
            Some("mac/group/demo")
        );
        assert!(app.apply_retry_selection.is_none());

        // A failure without an interactive retry still clears transient state.
        app.agent_checked.insert("pi".into());
        app.agent_models
            .insert("pi".into(), "mac/group/demo".into());
        app.apply_retry_selection = Some((app.agent_checked.clone(), app.agent_models.clone()));
        let report = AgentReport {
            title: "Apply · alpha".into(),
            steps: vec![Step {
                ok: false,
                text: "Provider mac: failed".into(),
            }],
            manual: Vec::new(),
            notes: Vec::new(),
            retry_installs: Vec::new(),
        };
        finish_agent_done(&mut app, 0, AgentJobKind::Apply, report, None, None, None);
        assert!(app.agent_checked.is_empty());
        assert!(app.agent_models.is_empty());
    }
}

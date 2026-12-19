#![forbid(unsafe_code)]

mod cli;
mod hosts;
mod json;
mod local;
mod model;
mod probe;
mod render;

use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use cli::{ColorMode, Config};
use local::LocalConfig;
use model::{Host, Roles, View};
use probe::{Outcome, SshOpts};
use render::{CardKey, StyledLine, Tone};

const NEED_STEP_MIB: i64 = 20 * 1024;
const STABLE_CYCLES: u32 = 3;

/// Target contrast between the selected-row fill and the terminal background.
/// A small luminance step is enough to see the row without drowning the
/// green/yellow/red status colours that sit on top of it.
const SELECTION_CONTRAST: f32 = 1.5;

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

/// Selection is a luminance step, not a new hue: blend the terminal background
/// toward its foreground until the row is just distinguishable. This works for
/// both dark and light themes and leaves status hues untouched.
fn selection_fill_rgb(bg: Rgb8, fg: Rgb8) -> Rgb8 {
    for step in 6..=30 {
        let fill = blend(bg, fg, step as f32 / 100.0);
        if contrast_ratio(bg, fill) >= SELECTION_CONTRAST {
            return fill;
        }
    }
    blend(bg, fg, 0.30)
}

/// Ask the terminal for its actual foreground/background. If the terminal does
/// not answer (old emulator, restricted TTY), the caller falls back to an
/// underline + marker instead of guessing a fixed background.
fn selection_fill() -> Option<Color> {
    let mut opts = terminal_colorsaurus::QueryOptions::default();
    opts.timeout = Duration::from_millis(400);
    let palette = terminal_colorsaurus::color_palette(opts).ok()?;
    let fill = selection_fill_rgb(
        palette.background.scale_to_8bit(),
        palette.foreground.scale_to_8bit(),
    );
    Some(Color::Rgb(fill.0, fill.1, fill.2))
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

fn main() {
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

    // Watch mode: shared ControlMaster sockets, cleaned up on exit.
    let ctrl = if cfg.watch && cfg.view != View::When {
        // Unix socket paths are capped near 104 bytes; TMPDIR on macOS is far
        // too long for ControlPath=%C, so use /tmp.
        let root = if cfg!(unix) {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = root.join(format!("rs-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        Some((dir.join("%C"), dir))
    } else {
        None
    };
    // Only collect what the active view renders. JSON always carries all
    // sections, so it asks for everything.
    let want_disk = cfg.json
        || !matches!(
            cfg.view,
            View::Gpu | View::Free | View::Reserve | View::When
        );
    let want_gpu = cfg.json || cfg.view != View::Data;
    let want_procs = cfg.json
        || (matches!(cfg.view, View::All | View::Gpu | View::Reserve) && (cfg.top || cfg.procs));
    let want_mem = cfg.json || cfg.show_ram;
    let opts = SshOpts {
        ssh: cfg.ssh.clone(),
        connect_timeout: cfg.connect_timeout,
        probe_timeout: cfg.probe_timeout,
        debug: cfg.debug,
        control_path: ctrl.as_ref().map(|(p, _)| p.clone()),
        gpu: want_gpu,
        procs: want_procs,
        mem: want_mem,
        reservations: cfg.local.reservations.clone(),
        // The planning view asks the backend about every generated window in
        // one session; the other views keep the single configured window.
        hpc_windows: if cfg.view == View::When {
            cfg.when_windows()
        } else {
            Vec::new()
        },
        hpc_extra: cfg.view != View::When,
    };

    let result = if cfg.json {
        let hosts = collect_once(&names, &opts, want_disk, &cfg.local);
        let hosts = filtered_hosts(&hosts, &cfg);
        println!("{}", json::render(&hosts, &roles));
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
    } else if cfg.watch && cfg.view != View::When {
        // `when` is a one-shot planning scan: refreshing dozens of future
        // windows every few seconds would hammer the backend for no benefit.
        run_watch(&cfg, &names, &roles, &opts).map(|_| 0)
    } else {
        let hosts = collect_once(&names, &opts, want_disk, &cfg.local);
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
    if o.online {
        host.online = true;
        host.error = None;
        host.info = o.info;
        host.gpus = o.gpus;
        host.procs = o.procs;
        host.hpc = o.hpc;
        host.sampled_at = Some(Instant::now());
        if o.disk_fetched {
            host.fs = o.fs;
        }
    } else if o.retryable && host.online {
        // The gateway refused one new connection (typically MaxStartups on a
        // busy shared login node). Keep the last good sample and let the stale
        // marker age it, instead of blanking a host that is still running.
        host.error = o.error;
    } else {
        host.mark_offline(o.error.unwrap_or_else(|| "unreachable".into()));
    }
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

/// Evaluate the same fit predicates the panel uses. Each requested constraint
/// must be satisfiable by at least one visible online host/card; multiple flags
/// are combined with AND (so you can require both a card fit and a pool fit).
fn check_verdict(cfg: &Config, hosts: &[Host]) -> Result<Verdict, String> {
    let online: Vec<&Host> = hosts
        .iter()
        .filter(|h| h.online && model::host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let mut ok = true;
    let mut parts: Vec<String> = Vec::new();

    if let Some(need) = cfg.need {
        let fit_hosts = online
            .iter()
            .filter(|h| {
                model::fit_groups(h, &need, cfg.max_util, cfg.same_model)
                    .iter()
                    .any(|g| model::group_fits(g, &need, cfg.max_util))
            })
            .count();
        ok &= fit_hosts > 0;
        if fit_hosts > 0 {
            parts.push(format!(
                "{} on {fit_hosts} host{}",
                model::need_label(&need),
                if fit_hosts == 1 { "" } else { "s" }
            ));
        } else {
            let best = online
                .iter()
                .flat_map(|h| h.gpus.iter())
                .filter_map(model::gpu_avail_mib)
                .max()
                .unwrap_or(0);
            parts.push(format!(
                "{} · best card {}",
                model::need_label(&need),
                model::size_mib(best)
            ));
        }
    }

    if cfg.total_mib > 0 {
        let fit_hosts = online
            .iter()
            .filter(|h| {
                model::total_plan(h, cfg.total_mib, cfg.max_util).available >= cfg.total_mib
            })
            .count();
        ok &= fit_hosts > 0;
        if fit_hosts > 0 {
            parts.push(format!(
                "total {} on {fit_hosts} host{}",
                model::size_mib(cfg.total_mib),
                if fit_hosts == 1 { "" } else { "s" }
            ));
        } else {
            let best = online
                .iter()
                .map(|h| model::total_plan(h, cfg.total_mib, cfg.max_util).available)
                .max()
                .unwrap_or(0);
            parts.push(format!(
                "total {} · best pool {}",
                model::size_mib(cfg.total_mib),
                model::size_mib(best)
            ));
        }
    }

    if cfg.min_free_mib > 0 {
        let cards = online
            .iter()
            .flat_map(|h| h.gpus.iter())
            .filter(|g| {
                !g.shared
                    && g.mem_total > 0
                    && cfg.max_util.is_none_or(|mu| g.util >= 0 && g.util <= mu)
                    && model::gpu_avail_mib(g).unwrap_or(0) >= cfg.min_free_mib
            })
            .count();
        ok &= cards > 0;
        parts.push(format!(
            "card ≥{} · {cards}",
            model::size_mib(cfg.min_free_mib)
        ));
    }

    if parts.is_empty() {
        return Err("--check needs --need, --total or --min-free".into());
    }
    // The first constraint decides the "fit" word; the rest are details.
    let prefix = if ok { "fit" } else { "no fit" };
    Ok(Verdict {
        fits: ok,
        text: format!("{prefix}  {}", parts.join(" · ")),
    })
}

fn title_line(cfg: &Config, hosts: &[Host], width: usize) -> StyledLine {
    let visible: Vec<&Host> = hosts
        .iter()
        .filter(|h| model::host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let online: Vec<&Host> = visible.iter().copied().filter(|h| h.online).collect();
    let mut line = StyledLine::new();
    line.push(render::Seg::new(&cfg.prog, Tone::Bold));
    line.push(render::Seg::new(
        format!("  {}", chrono::Local::now().format("%H:%M:%S")),
        Tone::Dim,
    ));
    line.push(render::Seg::new("  ·  ", Tone::Faint));
    let online_tone = if online.len() == visible.len() {
        Tone::Green
    } else {
        Tone::Yellow
    };
    line.push(render::Seg::new(
        format!("{}/{} online", online.len(), visible.len()),
        online_tone,
    ));
    let gpus: usize = online.iter().map(|h| h.gpus.len()).sum();
    if gpus > 0 {
        let idle = online
            .iter()
            .flat_map(|h| h.gpus.iter())
            .filter(|g| {
                model::headroom(g) == model::Headroom::Idle
                    && !(g.mem_total > 0
                        && !g.shared
                        && model::pct_of(g.mem_used.max(0), g.mem_total) >= 90)
            })
            .count();
        line.push(render::Seg::new("  ·  ", Tone::Faint));
        line.push(render::Seg::new(format!("{gpus} GPUs"), Tone::Dim));
        line.push(render::Seg::new(
            format!("  ·  {idle} idle"),
            if idle > 0 { Tone::Green } else { Tone::Dim },
        ));
    }
    let disk_alerts = online
        .iter()
        .filter(|h| h.fs.iter().any(|f| f.pct() >= 90))
        .count();
    if disk_alerts > 0 {
        line.push(render::Seg::new("  ·  ", Tone::Faint));
        line.push(render::Seg::new(
            format!(
                "disk≥90% on {disk_alerts} host{}",
                if disk_alerts == 1 { "" } else { "s" }
            ),
            Tone::Red,
        ));
    }
    if let Some(p) = cfg.filter.as_deref().filter(|p| !p.trim().is_empty()) {
        line.push(render::Seg::new(format!("  · filter \"{p}\""), Tone::Dim));
    }
    if !cfg.exclude.is_empty() {
        line.push(render::Seg::new(
            format!("  · hide \"{}\"", cfg.exclude.join(",")),
            Tone::Dim,
        ));
    }
    let optional_start = line.segs.len();
    if cfg.watch {
        let idle = cfg
            .interval
            .saturating_mul(3)
            .min(IDLE_INTERVAL_CAP_SECS)
            .max(cfg.interval);
        let cadence = if idle > cfg.interval {
            format!("  every {}s (idle {}s)", cfg.interval, idle)
        } else {
            format!("  every {}s", cfg.interval)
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
    if !cfg.quiet && matches!(cfg.view, View::All | View::Gpu | View::Free) && width >= 80 {
        let _ = writeln!(w, "\n{}", render::to_ansi(&render::color_legend(), color));
    }
}

// ------------------------------------------------------------------- watch --

enum Msg {
    Host(usize, Outcome),
}

struct App<'a> {
    cfg: Config,
    hosts: Vec<Host>,
    roles: &'a Roles,
    scroll: u16,
    sort_free: bool,
    width: usize,
    /// Per-card free-VRAM target, changed with + / - in 20G steps.
    need_mib: i64,
    /// Per-host total free-VRAM target, changed with ] / [ in 20G steps.
    total_mib: i64,
    /// Live `/` edit buffer; `Some` while the prompt is open.
    filter_input: Option<String>,
    /// Consecutive samples each card has met `need_mib`.
    samples: HashMap<CardKey, u32>,
    /// Cards that have met it for `STABLE_CYCLES` in a row.
    stable: HashSet<CardKey>,
    /// Theme-derived selected-row fill; `None` falls back to underline.
    highlight_bg: Option<Color>,
    notice: Option<(String, Tone, Instant)>,
}

fn run_watch(cfg: &Config, names: &[String], roles: &Roles, opts: &SshOpts) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let last_input = Arc::new(Mutex::new(Instant::now()));
    let force_refresh = Arc::new(AtomicBool::new(false));
    let collector = {
        let tx = tx.clone();
        let names: Vec<String> = names.to_vec();
        let opts = opts.clone();
        let cfg = cfg.clone();
        let stop = stop.clone();
        let last_input = last_input.clone();
        let force_refresh = force_refresh.clone();
        std::thread::spawn(move || {
            collector(&cfg, &names, &opts, tx, stop, last_input, force_refresh)
        })
    };

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        default_hook(info);
    }));

    // Query before entering raw mode; the crate restores the terminal itself.
    let highlight_bg = selection_fill();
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
    let mut app = App {
        cfg: cfg.clone(),
        hosts: names
            .iter()
            .map(|n| {
                let mut h = Host::new(n.clone());
                h.layout = cfg.local.layout_for(n).cloned();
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
        samples: HashMap::new(),
        stable: HashSet::new(),
        highlight_bg,
        notice: None,
    };

    let res = watch_loop(
        &mut terminal,
        &mut app,
        &rx,
        &stop,
        &last_input,
        &force_refresh,
    );

    stop.store(true, Ordering::Relaxed);
    // Let the scheduler stop spawning new probes before the caller closes the
    // ControlMaster sockets. In-flight probes are then cut by those closes.
    let _ = collector.join();
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    res.map_err(|e| e.to_string())
}

fn watch_loop(
    terminal: &mut ratatui::Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    rx: &Receiver<Msg>,
    stop: &Arc<AtomicBool>,
    last_input: &Arc<Mutex<Instant>>,
    force_refresh: &Arc<AtomicBool>,
) -> io::Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;

        while let Ok(Msg::Host(i, o)) = rx.try_recv() {
            if let Some(h) = app.hosts.get_mut(i) {
                apply(h, o);
                app.update_stability(i);
            }
        }

        if event::poll(Duration::from_millis(80))? {
            if let Ok(mut at) = last_input.lock() {
                *at = Instant::now();
            }
            match event::read()? {
                Event::Key(k) => {
                    if app.filter_input.is_none()
                        && k.modifiers.is_empty()
                        && k.code == KeyCode::Char('r')
                    {
                        force_refresh.store(true, Ordering::Relaxed);
                    }
                    if handle_key(app, k) {
                        stop.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollDown => app.scroll = app.scroll.saturating_add(3),
                    MouseEventKind::ScrollUp => app.scroll = app.scroll.saturating_sub(3),
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

fn handle_key(app: &mut App, k: KeyEvent) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if app.filter_input.is_some() {
        return handle_filter_key(app, k, ctrl);
    }
    match k.code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Char('/') if !ctrl => {
            app.filter_input = Some(app.cfg.filter.clone().unwrap_or_default());
        }
        KeyCode::Char('c') | KeyCode::Char('C') if ctrl => app.copy_panel_notice(),
        KeyCode::Char('+') | KeyCode::Char('=') => app.change_need(NEED_STEP_MIB),
        KeyCode::Char('-') | KeyCode::Char('_') => app.change_need(-NEED_STEP_MIB),
        KeyCode::Char(']') => app.change_total(NEED_STEP_MIB),
        KeyCode::Char('[') => app.change_total(-NEED_STEP_MIB),
        KeyCode::Down | KeyCode::Char('j') => app.scroll = app.scroll.saturating_add(1),
        KeyCode::Up | KeyCode::Char('k') => app.scroll = app.scroll.saturating_sub(1),
        KeyCode::PageDown | KeyCode::Char(' ') => app.scroll = app.scroll.saturating_add(10),
        KeyCode::PageUp => app.scroll = app.scroll.saturating_sub(10),
        KeyCode::Home | KeyCode::Char('g') => app.scroll = 0,
        KeyCode::End | KeyCode::Char('G') => app.scroll = u16::MAX,
        KeyCode::Char('s') if app.cfg.view != View::Free => app.sort_free = !app.sort_free,
        _ => {}
    }
    false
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

impl App<'_> {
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

    fn copy_panel_notice(&mut self) {
        let (text, lines) = self.panel_text();
        self.notice = Some(match set_clipboard(&text) {
            Ok(()) => (format!("copied {lines} lines"), Tone::Green, Instant::now()),
            Err(e) => (format!("copy failed: {e}"), Tone::Red, Instant::now()),
        });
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
        let filter_part = self
            .cfg
            .filter
            .as_deref()
            .map(|p| format!("  filter \"{p}\""))
            .unwrap_or_default();
        let mut out = format!(
            "remote-state  {}  {}/{} online{}{}{}\n\n",
            chrono::Local::now().format("%H:%M:%S"),
            online,
            visible.len(),
            need_part,
            total_part,
            filter_part
        );
        let body = render::build(
            self.cfg.view,
            &self.hosts,
            &self.cfg,
            self.roles,
            self.width,
            self.sort_free,
            &self.stable,
            self.total_mib,
        );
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

fn set_clipboard(text: &str) -> Result<(), String> {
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
    let base = Duration::from_secs(cfg.interval.max(1));
    let quiet = last_input
        .lock()
        .map(|t| t.elapsed() >= Duration::from_secs(IDLE_AFTER_SECS))
        .unwrap_or(false);
    if !quiet {
        return base;
    }
    let idle = cfg
        .interval
        .saturating_mul(3)
        .min(IDLE_INTERVAL_CAP_SECS)
        .max(cfg.interval);
    Duration::from_secs(idle)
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
fn collector(
    cfg: &Config,
    names: &[String],
    opts: &SshOpts,
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
    last_input: Arc<Mutex<Instant>>,
    force_refresh: Arc<AtomicBool>,
) {
    let n = names.len();
    let want_disk = !matches!(
        cfg.view,
        View::Gpu | View::Free | View::Reserve | View::When
    );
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
                if o.disk_fetched {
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

        // Start due probes, bounded concurrency, one in flight per host.
        for i in 0..n {
            if pending.len() >= MAX_CONCURRENT_PROBES {
                break;
            }
            if slots[i].in_flight || now < slots[i].next_at {
                continue;
            }
            let disk = want_disk
                && slots[i]
                    .disk_at
                    .map(|t| t.elapsed().as_secs() >= cfg.disk_interval)
                    .unwrap_or(true);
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
                    let _ = tx.send(Msg::Host(i, o.clone()));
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

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let width = app
        .cfg
        .width
        .map(|w| w as usize)
        .unwrap_or(area.width as usize);
    app.width = width;
    let show_legend = matches!(app.cfg.view, View::All | View::Gpu | View::Free) && width >= 80;
    let [title_area, body_area, foot_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(if show_legend { 2 } else { 1 }),
    ])
    .areas(area);

    let title = match app.filter_input.as_deref() {
        Some(input) => filter_title(app, input),
        None => title_line(&app.cfg, &app.hosts, width),
    };
    f.render_widget(Paragraph::new(tui_line(&title)), title_area);

    let body = render::build(
        app.cfg.view,
        &app.hosts,
        &app.cfg,
        app.roles,
        width,
        app.sort_free,
        &app.stable,
        app.total_mib,
    );
    let lines: Vec<Line> = body
        .iter()
        .map(|l| {
            let mut line = tui_line(l);
            if l.highlight {
                let used: usize = l.segs.iter().map(|s| s.width()).sum();
                if used < width {
                    line.spans.push(Span::raw(" ".repeat(width - used)));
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
    if app.scroll > max_scroll {
        app.scroll = max_scroll;
    }
    let para = Paragraph::new(lines).scroll((app.scroll, 0));
    f.render_widget(para, body_area);

    let mut foot = vec![tui_line(&footer(app))];
    if show_legend {
        foot.push(tui_line(&render::color_legend()));
    }
    f.render_widget(Paragraph::new(foot), foot_area);
}

fn footer(app: &App) -> StyledLine {
    let cfg = &app.cfg;
    let mut l = StyledLine::new();
    let order = if app.sort_free { "free" } else { "name" };
    let need = if app.need_mib <= 0 {
        "any".to_string()
    } else {
        model::size_mib(app.need_mib)
    };
    let card_need = format!("need {need} +/- (3x stable)");
    let total_need = if app.total_mib > 0 {
        format!("total {} [/]", model::size_mib(app.total_mib))
    } else {
        "total off [/]".to_string()
    };
    match cfg.view {
        View::All => {
            l.push(render::Seg::new(
                format!(
                    "every card · s sort: {order} · {card_need} · {total_need} · / filter · r refresh · ^C copy · ↑↓ · q quit"
                ),
                Tone::Dim,
            ));
        }
        View::Gpu => {
            l.push(render::Seg::new(
                format!(
                    "s sort: {order} · {card_need} · {total_need} · / filter · r refresh · ^C copy · ↑↓ scroll · q quit"
                ),
                Tone::Dim,
            ));
        }
        View::Data => {
            l.push(render::Seg::new(
                "shared = network filesystem · / filter · r refresh · ^C copy · ↑↓ scroll · q quit",
                Tone::Dim,
            ));
        }
        View::Reserve => {
            l.push(render::Seg::new(
                "bookable vs reserved · suggested commands are printed, never run · / filter · r refresh · ^C copy · ↑↓ · q quit",
                Tone::Dim,
            ));
        }
        View::When => {
            l.push(render::Seg::new(
                "earliest future window · --from/--step/--duration/--horizon · \
                 commands printed, never run · / filter · q quit",
                Tone::Dim,
            ));
        }
        View::Free => {
            let lead = if let Some(need) = cfg.need {
                if need.cards > 1 {
                    format!(
                        "need {} · FIT idle/warm · MEM busy · ",
                        model::need_label(&need)
                    )
                } else {
                    format!("need {} · idle first · ", model::need_label(&need))
                }
            } else {
                let min = if cfg.min_free_mib > 0 {
                    format!("min {} · ", model::size_mib(cfg.min_free_mib))
                } else {
                    String::new()
                };
                format!("idle first · then free VRAM · {min}")
            };
            let util = cfg
                .max_util
                .map(|m| format!("util≤{m}% · "))
                .unwrap_or_default();
            let total = if app.total_mib > 0 {
                format!("total {} [/] · ", model::size_mib(app.total_mib))
            } else {
                "total off [/] · ".to_string()
            };
            l.push(render::Seg::new(
                format!(
                    "{lead}{util}{total}{card_need} · / filter · r refresh · ^C copy · ↑↓ · q quit"
                ),
                Tone::Dim,
            ));
        }
    }
    // Narrow terminals: drop the less important hints rather than clipping
    // "q quit" and the copy key off the right edge.
    let full_w: usize = l.segs.iter().map(render::Seg::width).sum();
    if full_w > app.width {
        l = StyledLine::new();
        let text = if cfg.view == View::Data {
            "/ filter · r refresh · ^C copy · q quit".to_string()
        } else {
            let long =
                format!("need {need} +/- · {total_need} · / filter · r refresh · ^C · q quit");
            if long.chars().count() <= app.width {
                long
            } else {
                format!("need {need} · / · r · ^C · q quit")
            }
        };
        l.push(render::Seg::new(text, Tone::Dim));
    }
    if let Some((msg, tone, at)) = &app.notice {
        if at.elapsed() < Duration::from_secs(3) {
            l.push(render::Seg::new(format!("  · {msg}"), *tone));
        }
    }
    l
}

fn tui_line(l: &StyledLine) -> Line<'static> {
    let spans: Vec<Span<'static>> = l
        .segs
        .iter()
        .map(|s| Span::styled(s.text.clone(), style(s.tone)))
        .collect();
    Line::from(spans)
}

fn style(t: Tone) -> Style {
    match t {
        Tone::Plain => Style::default(),
        Tone::Dim => Style::default().fg(Color::DarkGray),
        Tone::Faint => Style::default().add_modifier(Modifier::DIM),
        Tone::Bold => Style::default().add_modifier(Modifier::BOLD),
        Tone::Accent => Style::default().fg(Color::Cyan),
        Tone::Green => Style::default().fg(Color::Green),
        Tone::Yellow => Style::default().fg(Color::Yellow),
        Tone::Red => Style::default().fg(Color::Red),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
            samples: HashMap::new(),
            stable: HashSet::new(),
            highlight_bg: None,
            notice: None,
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
            samples: HashMap::new(),
            stable: HashSet::new(),
            highlight_bg: None,
            notice: None,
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
    fn offline_backoff_doubles_and_caps() {
        let secs = |streak| offline_delay(30, streak).as_secs();
        assert_eq!(secs(1), 30);
        assert_eq!(secs(2), 60);
        assert_eq!(secs(3), 120);
        assert_eq!(secs(4), 240);
        assert_eq!(secs(5), 300);
        assert_eq!(secs(20), 300);
    }
}

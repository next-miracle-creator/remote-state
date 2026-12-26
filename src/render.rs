// Lay out every view once as styled segment lines. The TUI and the plain
// renderer only translate tones to ANSI / ratatui styles, so both stay in
// sync and width handling lives in one place.

use std::collections::HashSet;
use std::time::Duration;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::cli::Config;
use crate::magpie::{MagpieProbe, MagpieSettings, MagpieState, ProviderCheck};
use crate::model::{
    dedup_fs, fit, fit_groups, gpu_fits, gpu_free_mib, group_ready, headroom, host_visible,
    human_kb, mib_g, need_label, pad, pct_of, role_agg, short_model, size_mib, sorted_gpus,
    total_plan, Fs, Gpu, Headroom, Host, Need, Role, Roles, TotalPlan,
};
use crate::net::NetChannel;
use crate::proxy::{
    ForwardState, Health, Listener, LocalService, LocalStatus, ProxySettings, ProxyState, Reach,
};

/// Stable identity of a physical card across refreshes.
pub type CardKey = (String, i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    /// Secondary text: labels, units, host metadata.
    Dim,
    /// Structure only: rules, empty bar cells and separators. It should never
    /// carry text the reader needs.
    Faint,
    /// Primary numbers and identities.
    Bold,
    /// Structural chrome: column headers, rules and host gutters. Cyan keeps it
    /// distinct from the green/yellow/red status palette.
    Accent,
    Green,
    Yellow,
    Red,
}

#[derive(Clone, Debug)]
pub struct Seg {
    pub text: String,
    pub tone: Tone,
}

impl Seg {
    pub fn new(text: impl Into<String>, tone: Tone) -> Seg {
        Seg {
            text: text.into(),
            tone,
        }
    }
    pub fn plain(text: impl Into<String>) -> Seg {
        Seg::new(text, Tone::Plain)
    }
    pub fn width(&self) -> usize {
        self.text.width()
    }
}

#[derive(Clone, Debug, Default)]
pub struct StyledLine {
    pub segs: Vec<Seg>,
    /// Set on card rows whose free VRAM has met the interactive need for
    /// several consecutive samples.
    pub highlight: bool,
    /// Set on offline-host lines, which the clipboard copy leaves out.
    pub offline: bool,
    /// Alias of the host whose heading this line is, used to highlight the
    /// host selected in the `all`/`gpu` watch lists.
    pub host_marker: Option<String>,
}

impl StyledLine {
    pub fn new() -> StyledLine {
        StyledLine {
            segs: Vec::new(),
            highlight: false,
            offline: false,
            host_marker: None,
        }
    }
    pub fn push(&mut self, s: Seg) {
        self.segs.push(s);
    }
    pub fn push_raw(&mut self, text: impl Into<String>) {
        self.segs.push(Seg::plain(text));
    }
}

pub fn tone_color(t: Tone) -> Option<&'static str> {
    match t {
        Tone::Plain | Tone::Bold => None,
        // ANSI bright black follows the user's theme; SGR 2 is renderer-defined
        // and can fall below readable contrast in some terminals. Keep 2 for
        // structure only.
        Tone::Dim => Some("\x1b[90m"),
        Tone::Faint => Some("\x1b[2m"),
        Tone::Accent => Some("\x1b[36m"),
        Tone::Green => Some("\x1b[32m"),
        Tone::Yellow => Some("\x1b[33m"),
        Tone::Red => Some("\x1b[31m"),
    }
}

fn pct_tone(p: i64) -> Tone {
    if p >= 90 {
        Tone::Red
    } else if p >= 80 {
        Tone::Yellow
    } else {
        Tone::Plain
    }
}

/// Memory pressure has its own scale: green while there is room, yellow near
/// the edge, red when a new job would not fit. Keeping it distinct from the
/// activity colour lets a red util bar sit next to a green VRAM bar without
/// the row reading as "everything is on fire".
fn mem_tone(p: i64) -> Tone {
    if p < 0 {
        Tone::Dim
    } else if p >= 90 {
        Tone::Red
    } else if p >= 80 {
        Tone::Yellow
    } else {
        Tone::Green
    }
}

fn util_tone(u: i64) -> Tone {
    if u < 0 {
        Tone::Dim
    } else if u > 75 {
        Tone::Red
    } else if u >= 10 {
        Tone::Yellow
    } else {
        Tone::Green
    }
}

fn push_str_cell(line: &mut StyledLine, text: &str, width: usize) {
    line.push_raw(pad(&fit(text, width), width));
}

fn role_cell(roles: &Roles, role: Role, fs: &[crate::model::Fs]) -> Option<(String, i64)> {
    let agg = role_agg(fs, roles, role)?;
    Some((human_kb(agg.free), agg.worst_pct))
}

/// SYS / CODE / DATA totals, colour-coded by the fullest mount in each role.
fn disk_segs(h: &Host, roles: &Roles) -> Vec<Seg> {
    let fs = dedup_fs(&h.fs);
    let mut out = Vec::new();
    out.push(Seg::new("  │", Tone::Faint));
    for (role, label) in [
        (Role::System, "SYS"),
        (Role::Code, "CODE"),
        (Role::Data, "DATA"),
    ] {
        if let Some((text, pct)) = role_cell(roles, role, &fs) {
            // The amount stays body text; only the threshold percentage takes
            // the status colour, so disk summaries are not blocks of colour.
            out.push(Seg::new(format!("  {label} "), Tone::Dim));
            out.push(Seg::new(text, Tone::Plain));
            out.push(Seg::new(format!(" {pct}%"), pct_tone(pct)));
        }
    }
    out
}

/// Host line: identity, load, GPU availability and (when `disk`) disk totals.
/// If the disk totals would push the line past the terminal width, they move
/// to their own indented line instead of being clipped.
fn proxy_tone(h: Health) -> Tone {
    match h {
        Health::Ok => Tone::Green,
        Health::Fail => Tone::Red,
        Health::Warn => Tone::Yellow,
        Health::Unchecked | Health::Stopped | Health::Missing => Tone::Dim,
    }
}

fn forward_tone(state: ForwardState) -> Tone {
    match state {
        ForwardState::Normal => Tone::Green,
        ForwardState::Warning => Tone::Yellow,
        ForwardState::Abnormal => Tone::Red,
        ForwardState::Checking | ForwardState::None => Tone::Dim,
    }
}

fn host_heading(
    h: &Host,
    cfg: &Config,
    roles: &Roles,
    disk: bool,
    width: usize,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut title = StyledLine::new();
    // Availability annotations are appended after the identity line when they
    // fit and wrapped onto an indented line when they do not.
    let mut ann: Vec<Seg> = Vec::new();
    // A short coloured gutter makes each host block easy to find while
    // scrolling; it occupies the same two columns as the card indent.
    title.push(Seg::new("▌ ", Tone::Accent));
    title.push(Seg::new(h.label(), Tone::Bold));
    title.host_marker = Some(h.alias.clone());

    if h.gpus.is_empty() {
        title.push(Seg::new("  no NVIDIA GPU", Tone::Dim));
    } else if h.gpus.iter().any(|g| g.shared) {
        let n = h.gpus.len();
        title.push(Seg::new(
            if n == 1 {
                "  GPU shared".to_string()
            } else {
                format!("  GPU shared ×{n}")
            },
            Tone::Dim,
        ));
    } else {
        let n = h.gpus.len();
        // "idle" here means no compute load (util < 10%), the same meaning the
        // card rows and the job-fit ranking use. VRAM occupancy is separate.
        let free_cards = h
            .gpus
            .iter()
            .filter(|g| headroom(g) == Headroom::Idle && !nearly_full(g))
            .count();
        let max_free = h.gpus.iter().filter_map(gpu_free_mib).max();
        // The availability answer sits immediately after the alias, before
        // machine metadata: "which host has room?" is the primary question.
        // Only the idle tally takes status colour; the numbers remain the
        // primary signal for users who cannot rely on colour.
        if let Some(m) = max_free {
            // Label dim, capacity bold: the same primary/secondary split as
            // the card rows, and consistent with the free amount there.
            title.push(Seg::new("  max free ", Tone::Dim));
            title.push(Seg::new(mib_g(m), Tone::Bold));
            title.push(Seg::new(" · ", Tone::Faint));
        } else {
            title.push_raw("  ");
        }
        title.push(Seg::new(
            format!("{free_cards}/{n} idle"),
            if free_cards > 0 {
                Tone::Green
            } else {
                Tone::Yellow
            },
        ));
        if let Some(need) = cfg.need {
            let groups = fit_groups(h, &need, cfg.max_util, cfg.same_model);
            let best = groups.first();
            let enough = best.map(|g| g.cards.len()).unwrap_or(0);
            let idle = best.map(|g| idle_count(&g.cards)).unwrap_or(0);
            let ready = best
                .map(|g| group_ready(&g.cards, cfg.max_util))
                .unwrap_or(0);
            let model = best.map(|g| g.model.as_str()).unwrap_or("");
            let model_prefix = if model.is_empty() {
                String::new()
            } else {
                format!("{model} ")
            };
            if enough >= need.cards && ready >= need.cards {
                ann.push(Seg::new(
                    format!(" · FIT {}", need_with_model(&need, model)),
                    Tone::Green,
                ));
            } else if enough >= need.cards {
                let why = if need.cards > 1 {
                    format!("{ready}/{} idle/warm", need.cards)
                } else {
                    format!("{idle} idle")
                };
                ann.push(Seg::new(
                    format!(" · MEM {} · {why}", need_with_model(&need, model)),
                    Tone::Yellow,
                ));
            } else if enough > 0 {
                ann.push(Seg::new(
                    format!(
                        " · {model_prefix}{enough}/{} ≥{}",
                        need.cards,
                        size_mib(need.free_mib)
                    ),
                    Tone::Yellow,
                ));
            } else {
                ann.push(Seg::new(
                    format!(" · no card ≥{}", size_mib(need.free_mib)),
                    Tone::Dim,
                ));
            }
        } else if cfg.min_free_mib > 0 {
            let enough = h
                .gpus
                .iter()
                .filter(|g| {
                    !g.shared && g.mem_total > 0 && gpu_free_mib(g).unwrap_or(0) >= cfg.min_free_mib
                })
                .count();
            ann.push(Seg::new(
                format!(" · {enough}/{n} ≥{}", size_mib(cfg.min_free_mib)),
                if enough > 0 { Tone::Green } else { Tone::Dim },
            ));
        }
        if total_mib > 0 {
            let plan = total_plan(h, total_mib, cfg.max_util);
            let label = total_label(&plan, total_mib);
            if plan.available >= total_mib {
                ann.push(Seg::new(
                    format!(" · TOTAL {}: {label}", size_mib(total_mib)),
                    Tone::Green,
                ));
            } else if plan.allocated() > 0 {
                ann.push(Seg::new(
                    format!(
                        " · TOTAL {}: {label} short {}",
                        size_mib(total_mib),
                        size_mib(total_mib - plan.allocated())
                    ),
                    Tone::Yellow,
                ));
            } else {
                ann.push(Seg::new(
                    format!(" · TOTAL {}: no cards", size_mib(total_mib)),
                    Tone::Dim,
                ));
            }
        }
    }
    // Compact proxy answer sits after the GPU answer/fit and before machine
    // metadata: only whether forwarding is normal, not why. Full detail is
    if let Some(p) = &h.proxy {
        let state = p.forward_state(&cfg.local.proxy);
        ann.push(Seg::new(" · proxy ", Tone::Dim));
        ann.push(Seg::new(state.glyph(), forward_tone(state)));
    }
    if let Some(m) = &h.magpie {
        let state = m.forward_state(&cfg.local.magpie, &h.alias);
        ann.push(Seg::new(" · magpie ", Tone::Dim));
        ann.push(Seg::new(state.glyph(), forward_tone(state)));
    }
    // PERIPHERAL: machine identity and load. These explain the answer but do
    // not answer it, so they follow the GPU summary, stay dim, and join the
    // wrapped annotation stream instead of pushing the host line past the
    // terminal edge.
    if let Some(i) = &h.info {
        ann.push(Seg::new(format!(" · {}", fit(&i.hostname, 36)), Tone::Dim));
        if i.nproc > 0 {
            ann.push(Seg::new(format!("  {}c", i.nproc), Tone::Dim));
        }
        if i.load[0] >= 0.0 {
            ann.push(Seg::new(format!("  load {:.2}", i.load[0]), Tone::Dim));
        }
        if h.probe_ms >= 1000 {
            ann.push(Seg::new(
                format!("  probe {:.1}s", h.probe_ms as f64 / 1000.0),
                Tone::Dim,
            ));
        }
        if cfg.show_ram {
            if let Some((u, t, p)) = h.ram() {
                ann.push(Seg::new(format!("  RAM {u}/{t}G {p}%"), Tone::Dim));
            }
        }
    }

    // A slow host keeps showing its previous sample while a probe is in
    // flight. Say so rather than presenting it as current, but only in watch
    // mode, where samples have a cadence.
    if cfg.watch {
        if let Some(at) = h.sampled_at {
            let grace =
                Duration::from_secs(cfg.probe_interval_secs().saturating_mul(3).clamp(10, 300));
            if at.elapsed() > grace {
                ann.push(Seg::new(
                    format!(" · stale {}s", at.elapsed().as_secs()),
                    Tone::Yellow,
                ));
            }
        }
    }

    let segs_width = |segs: &[Seg]| -> usize { segs.iter().map(Seg::width).sum() };
    let mut lines = Vec::new();
    let mut cur = title;
    let mut cur_w = segs_width(&cur.segs);

    if !ann.is_empty() {
        let ann_w = segs_width(&ann);
        if cur_w + ann_w <= width {
            cur.segs.extend(ann);
            cur_w += ann_w;
        } else {
            lines.push(cur);
            let mut l = StyledLine::new();
            l.push_raw("  ");
            let mut w = 2;
            for seg in ann {
                let mut seg = seg;
                if w > 2 && w + seg.width() > width {
                    lines.push(l);
                    l = StyledLine::new();
                    l.push_raw("  ");
                    w = 2;
                }
                if w == 2 {
                    seg.text = seg.text.trim_start_matches(" · ").to_string();
                }
                w += seg.width();
                l.push(seg);
            }
            cur = l;
            cur_w = w;
        }
    }

    if disk {
        let ds = disk_segs(h, roles);
        if !ds.is_empty() {
            let ds_w = segs_width(&ds);
            if cur_w + ds_w <= width {
                cur.segs.extend(ds);
            } else {
                lines.push(cur);
                let mut l = StyledLine::new();
                l.segs.extend(ds);
                cur = l;
            }
        }
    }
    lines.push(cur);
    // A dim rule gives the eye a stable anchor between dense host blocks.
    if width >= 40 {
        let n = width.min(120).saturating_sub(2);
        let mut rule = StyledLine::new();
        rule.push_raw("  ");
        rule.push(Seg::new("─".repeat(n), Tone::Faint));
        lines.push(rule);
    }
    lines
}

/// Column widths shared by the card header and every card row. Keeping them in
/// one place is what makes the table line up across models and states.
#[derive(Clone, Copy)]
struct CardCols {
    wide: bool,
    compact: bool,
    bar_w: usize,
    model_w: usize,
}

fn card_cols(width: usize) -> CardCols {
    let wide = width >= 92;
    let bar_w = if width < 78 {
        6
    } else if width < 100 {
        8
    } else {
        10
    };
    let fixed = if wide {
        // indent + GPU cell + model gap + FREE + two bar/percent groups
        // + TEMP/PWR
        44 + bar_w * 2
    } else {
        50 + bar_w * 2
    };
    CardCols {
        wide,
        compact: width < 70,
        bar_w,
        model_w: width.saturating_sub(fixed).clamp(8, 20),
    }
}

fn right(text: &str, width: usize) -> String {
    let n = width.saturating_sub(text.width());
    format!("{}{}", " ".repeat(n), text)
}

fn pct_text(v: i64) -> String {
    if v >= 0 {
        format!("{v}%")
    } else {
        "—".into()
    }
}

/// Filled cells carry the status colour; empty cells stay dim so a mostly empty
/// bar does not read as a block of red/yellow.
fn push_bar(l: &mut StyledLine, pct: i64, width: usize, tone: Tone) {
    let filled = ((pct.clamp(0, 100) as usize * width + 50) / 100).min(width);
    if filled > 0 {
        l.push(Seg::new("█".repeat(filled), tone));
    }
    if filled < width {
        l.push(Seg::new("░".repeat(width - filled), Tone::Faint));
    }
}

fn temp_tone(t: i64) -> Tone {
    if t < 0 {
        Tone::Dim
    } else if t >= 85 {
        Tone::Red
    } else if t >= 75 {
        Tone::Yellow
    } else {
        Tone::Dim
    }
}

/// Header for the per-host card table. Only printed where `card_line` uses the
/// wide, label-free layout; narrow terminals keep the old inline labels.
fn card_header(width: usize) -> StyledLine {
    let c = card_cols(width);
    let mut l = StyledLine::new();
    l.push(Seg::new(format!("  {:<5} ", "GPU"), Tone::Accent));
    l.push(Seg::new(
        format!("{:<w$} ", "MODEL", w = c.model_w),
        Tone::Accent,
    ));
    // Capacity first: FREE is the answer to "can this card take my job?",
    // so it sits next to the card identity. Utilization, memory pressure and
    // thermal data follow as context.
    l.push(Seg::new(format!("{:>9}  ", "FREE"), Tone::Accent));
    l.push(Seg::new(
        format!("{:<w$}", "UTIL", w = c.bar_w + 7),
        Tone::Accent,
    ));
    l.push(Seg::new(
        format!("{:<w$}", "VRAM", w = c.bar_w + 7),
        Tone::Accent,
    ));
    l.push(Seg::new(format!("{:>4} ", "TEMP"), Tone::Accent));
    l.push(Seg::new(format!("{:>5}", "PWR"), Tone::Accent));
    l
}

/// One full row per card: utilization and VRAM bars plus the remaining VRAM.
/// Every card gets its own row so mixed servers are not reduced to one peak.
fn card_line(g: &Gpu, width: usize) -> StyledLine {
    let c = card_cols(width);
    let mem_pct = if g.mem_total > 0 {
        pct_of(g.mem_used.max(0), g.mem_total)
    } else {
        -1
    };
    let free = (g.mem_total - g.mem_used.max(0)).max(0);

    let mut l = StyledLine::new();
    l.push_raw(format!("  GPU{:<2} ", g.index));
    l.push_raw(pad(&fit(&short_model(&g.name), c.model_w), c.model_w));
    l.push_raw(" ");

    if c.wide {
        // PRIMARY: free capacity. It is the only bold figure in the row.
        let free_text = if g.mem_total > 0 {
            format!("{}/{}", mib_g(free), mib_g(g.mem_total))
        } else {
            "—".into()
        };
        l.push(Seg::new(right(&free_text, 9), Tone::Bold));
        l.push_raw("  ");

        // CONTEXT: activity. Dim labels and status colour make the bars quick
        // to compare without competing with the capacity number.
        push_bar(
            &mut l,
            if g.util >= 0 { g.util } else { 0 },
            c.bar_w,
            util_tone(g.util),
        );
        l.push_raw(" ");
        l.push(Seg::new(right(&pct_text(g.util), 4), util_tone(g.util)));
        l.push_raw("  ");

        // CONTEXT: memory pressure.
        if g.shared {
            l.push(Seg::new(pad("shared", c.bar_w), Tone::Dim));
            l.push_raw(" ");
            l.push(Seg::new(right("RAM", 4), Tone::Dim));
        } else if g.mem_total > 0 {
            push_bar(&mut l, mem_pct, c.bar_w, mem_tone(mem_pct));
            l.push_raw(" ");
            l.push(Seg::new(right(&pct_text(mem_pct), 4), mem_tone(mem_pct)));
        } else {
            l.push(Seg::new(pad("", c.bar_w), Tone::Dim));
            l.push_raw(" ");
            l.push(Seg::new(right("—", 4), Tone::Dim));
        }
        l.push_raw("  ");

        // PERIPHERAL: thermal and power context.
        l.push(Seg::new(
            right(
                &if g.temp >= 0 {
                    format!("{}C", g.temp)
                } else {
                    "—".into()
                },
                4,
            ),
            temp_tone(g.temp),
        ));
        l.push_raw(" ");
        l.push(Seg::new(
            right(
                &if g.power >= 0.0 && g.power.abs() > f64::EPSILON {
                    format!("{:.0}W", g.power)
                } else {
                    "—".into()
                },
                5,
            ),
            Tone::Dim,
        ));
        return l;
    }

    // Narrow fallback keeps the inline labels because there is no room for a
    // separate header row.
    l.push(Seg::new("util ", Tone::Dim));
    push_bar(
        &mut l,
        if g.util >= 0 { g.util } else { 0 },
        c.bar_w,
        util_tone(g.util),
    );
    l.push_raw(" ");
    l.push(Seg::new(right(&pct_text(g.util), 4), util_tone(g.util)));
    l.push_raw("  ");
    l.push(Seg::new("vram ", Tone::Dim));
    if g.shared {
        l.push(Seg::new(pad("shared", c.bar_w), Tone::Dim));
        l.push_raw(" ");
        l.push(Seg::new(pad("system RAM", 13), Tone::Dim));
    } else if g.mem_total > 0 {
        push_bar(&mut l, mem_pct, c.bar_w, mem_tone(mem_pct));
        l.push_raw(" ");
        let value = format!("{}/{}", mib_g(free), mib_g(g.mem_total));
        l.push(Seg::new("free ", Tone::Dim));
        l.push(Seg::new(value.clone(), Tone::Bold));
        l.push_raw(" ".repeat(13usize.saturating_sub(5 + value.width())));
    } else {
        l.push(Seg::new(pad("", c.bar_w), Tone::Dim));
        l.push_raw(" ");
        l.push_raw(pad("—", 13));
    }
    if !c.compact {
        l.push_raw(" ");
        l.push(Seg::new(
            right(
                &if g.temp >= 0 {
                    format!("{}C", g.temp)
                } else {
                    "—".into()
                },
                4,
            ),
            temp_tone(g.temp),
        ));
        l.push_raw(" ");
        l.push_raw(if g.power >= 0.0 && g.power.abs() > f64::EPSILON {
            format!("{:.0}W", g.power)
        } else {
            "—".into()
        });
    }
    l
}

/// The process owner is secondary information: keep the category word dim and
/// the name at body weight. Bold is used for the card's primary capacity
/// figure, so a container name cannot outrank the answer ("can this card take
/// my job?").
fn push_owner(l: &mut StyledLine, owner: &str) {
    if let Some((kind, name)) = owner.split_once(' ') {
        if !kind.is_empty() && !name.is_empty() {
            l.push(Seg::new(format!("{kind} "), Tone::Dim));
            l.push(Seg::new(name, Tone::Plain));
            return;
        }
    }
    l.push(Seg::new(
        owner,
        if owner == "unknown" || owner == "?" {
            Tone::Dim
        } else {
            Tone::Plain
        },
    ));
}

/// A selected/stable card gets a shape cue as well as the background fill, so
/// the row is identifiable without relying on colour. The marker replaces the
/// existing two-column indent, keeping every column aligned.
pub(crate) fn set_highlight(l: &mut StyledLine, on: bool) {
    l.highlight = on;
    if !on {
        return;
    }
    let prefix = if l.segs.first().is_some_and(|s| s.text.starts_with("  ")) {
        Some(2)
    } else if l.segs.first().is_some_and(|s| s.text.starts_with("▌ ")) {
        Some("▌ ".len())
    } else {
        None
    };
    if let Some(n) = prefix {
        if let Some(first) = l.segs.first_mut() {
            first.text.drain(..n);
        }
        l.segs.retain(|s| !s.text.is_empty());
        l.segs.insert(0, Seg::new("▸ ", Tone::Accent));
    }
}

/// Largest meaningful compute process on one card, shown under its row. A
/// container name is the useful owner; the Unix user is often root inside a
/// container, so it is only a fallback for host processes. Tiny entries such
/// as Xorg are ignored so an idle card does not look occupied.
fn top_proc_line(h: &Host, gpu: i64, width: usize) -> Option<StyledLine> {
    let card = h.gpus.iter().find(|g| g.index == gpu)?;
    let floor = (card.mem_total.max(0) / 100).max(256);
    let procs: Vec<&crate::model::Proc> = h
        .procs
        .iter()
        .filter(|p| p.gpu == gpu && p.mem >= floor)
        .collect();
    let top = procs.iter().copied().max_by_key(|p| p.mem)?;

    let mut l = StyledLine::new();
    l.push(Seg::new("        top ", Tone::Dim));
    l.push(Seg::new(format!("{} ", mib_g(top.mem)), Tone::Plain));
    let more = if procs.len() > 1 {
        format!("  ·  +{} more", procs.len() - 1)
    } else {
        String::new()
    };
    let tail = format!("  ·  pid {}{}", top.pid, more);
    let room = width.saturating_sub(12 + 7 + tail.width()).max(8);
    push_owner(&mut l, &fit(&top.owner_label(), room));
    l.push(Seg::new(tail, Tone::Dim));
    Some(l)
}

/// Remaining VRAM as a percentage, or None for shared-memory / unknown cards.
fn mem_free_pct(g: &Gpu) -> Option<i64> {
    if g.shared || g.mem_total <= 0 {
        return None;
    }
    Some(100 - pct_of(g.mem_used.max(0), g.mem_total))
}

/// A card with almost no VRAM left cannot take a job even when the GPU itself
/// is execute-idle. The `full` state makes that contradiction explicit instead
/// of showing a reassuring green `idle` next to a red memory bar.
fn nearly_full(g: &Gpu) -> bool {
    mem_free_pct(g).is_some_and(|p| p <= 10)
}

fn card_state(g: &Gpu, report_full: bool) -> (&'static str, Tone) {
    if report_full && nearly_full(g) {
        ("full", Tone::Red)
    } else {
        let hr = headroom(g);
        (headroom_text(hr), headroom_tone(hr))
    }
}

fn headroom_tone(h: Headroom) -> Tone {
    match h {
        Headroom::Idle => Tone::Green,
        Headroom::Warm => Tone::Yellow,
        Headroom::Busy => Tone::Red,
        Headroom::Unknown => Tone::Dim,
    }
}

fn headroom_text(h: Headroom) -> &'static str {
    match h {
        Headroom::Idle => "idle",
        Headroom::Warm => "warm",
        Headroom::Busy => "busy",
        Headroom::Unknown => "—",
    }
}

fn idle_count(cards: &[&Gpu]) -> usize {
    cards
        .iter()
        .filter(|g| headroom(g) == Headroom::Idle)
        .count()
}

/// One card row for the free/fit views. `host` is Some in the cross-host
/// ranking and None inside a per-host multi-card section. Utilization state
/// replaces temperature here: idle/warm/busy is more useful than degrees when
/// deciding whether a card can take a job.
fn fit_card_line(
    h: Option<&Host>,
    g: &Gpu,
    width: usize,
    host_w: usize,
    report_full: bool,
) -> StyledLine {
    let bar_w = if width < 90 {
        6
    } else if width < 110 {
        8
    } else {
        10
    };
    let with_host = h.is_some();
    let prefix_w = 2 + if with_host { host_w + 1 } else { 0 };
    let wide = width >= 92;
    let model_w = width
        .saturating_sub(prefix_w + if wide { 36 } else { 50 } + bar_w * 2)
        .clamp(8, 20);
    let mem_pct = if g.mem_total > 0 {
        pct_of(g.mem_used.max(0), g.mem_total)
    } else {
        -1
    };
    // The free/fit views answer "can this card take a job", so they show the
    // same figure they rank by: available VRAM,
    // hardware-free VRAM everywhere else.
    let hw_free = (g.mem_total - g.mem_used.max(0)).max(0);
    let free = gpu_free_mib(g).unwrap_or(hw_free);

    let mut l = StyledLine::new();
    l.push_raw("  ");
    if let Some(h) = h {
        l.push(Seg::new(pad(&fit(&h.label(), host_w), host_w), Tone::Bold));
        l.push_raw(" ");
    }
    l.push_raw(format!("GPU{:<2} ", g.index));
    l.push_raw(pad(&fit(&short_model(&g.name), model_w), model_w));
    l.push_raw(" ");

    if wide {
        l.push(Seg::new(
            right(&format!("{}/{}", mib_g(free), mib_g(g.mem_total)), 9),
            Tone::Bold,
        ));
        l.push_raw("  ");
        push_bar(&mut l, mem_pct.max(0), bar_w, mem_tone(mem_pct));
        l.push_raw(" ");
        l.push(Seg::new(right(&pct_text(mem_pct), 4), mem_tone(mem_pct)));
        l.push_raw("  ");
        push_bar(
            &mut l,
            if g.util >= 0 { g.util } else { 0 },
            bar_w,
            util_tone(g.util),
        );
        l.push_raw(" ");
        l.push(Seg::new(right(&pct_text(g.util), 4), util_tone(g.util)));
        l.push_raw("  ");
        let (state, tone) = card_state(g, report_full);
        l.push(Seg::new(pad(state, 5), tone));
    } else {
        l.push(Seg::new(
            pad(&format!("free {}/{}", mib_g(free), mib_g(g.mem_total)), 13),
            mem_tone(mem_pct),
        ));
        l.push_raw("  ");
        l.push(Seg::new("vram ", Tone::Dim));
        push_bar(&mut l, mem_pct.max(0), bar_w, mem_tone(mem_pct));
        l.push_raw(" ");
        l.push(Seg::new(right(&pct_text(mem_pct), 4), mem_tone(mem_pct)));
        l.push_raw("  ");
        l.push(Seg::new("util ", Tone::Dim));
        push_bar(
            &mut l,
            if g.util >= 0 { g.util } else { 0 },
            bar_w,
            util_tone(g.util),
        );
        l.push_raw(" ");
        l.push(Seg::new(right(&pct_text(g.util), 4), util_tone(g.util)));
        l.push_raw("  ");
        let (state, tone) = card_state(g, report_full);
        l.push(Seg::new(pad(state, 4), tone));
    }
    l
}

fn fit_header(width: usize, host_w: usize, with_host: bool) -> Option<StyledLine> {
    if width < 92 {
        return None;
    }
    let bar_w = if width < 110 { 8 } else { 10 };
    let prefix_w = 2 + if with_host { host_w + 1 } else { 0 };
    let model_w = width.saturating_sub(prefix_w + 36 + bar_w * 2).clamp(8, 20);
    let mut l = StyledLine::new();
    l.push_raw("  ");
    if with_host {
        l.push(Seg::new(pad("HOST", host_w), Tone::Accent));
        l.push_raw(" ");
    }
    l.push(Seg::new(format!("{:<5} ", "GPU"), Tone::Accent));
    l.push(Seg::new(
        format!("{:<w$} ", "MODEL", w = model_w),
        Tone::Accent,
    ));
    l.push(Seg::new(format!("{:>9}  ", "FREE"), Tone::Accent));
    l.push(Seg::new(
        format!("{:<w$}", "VRAM", w = bar_w + 7),
        Tone::Accent,
    ));
    l.push(Seg::new(
        format!("{:<w$}", "UTIL", w = bar_w + 7),
        Tone::Accent,
    ));
    l.push(Seg::new("STATE", Tone::Accent));
    Some(l)
}

fn need_with_model(need: &Need, model: &str) -> String {
    let label = need_label(need);
    if model.is_empty() {
        label
    } else {
        format!("{model} {label}")
    }
}

/// `2×40G`, `4×20G`, or `30+30+20G` for a mixed split. Free VRAM is rarely a
/// whole number of GiB, so when a part is not, show one decimal for all parts;
/// the last part absorbs the rounding so the split still adds up to the target.
fn total_label(plan: &TotalPlan, total_mib: i64) -> String {
    if plan.parts.is_empty() {
        return "no cards".into();
    }
    let mut tenths: Vec<i64> = plan
        .parts
        .iter()
        .map(|(_, mib)| (mib * 10 + 512) / 1024)
        .collect();
    if plan.available >= total_mib && tenths.len() > 1 {
        let target = (total_mib * 10 + 512) / 1024;
        let head: i64 = tenths[..tenths.len() - 1].iter().sum();
        let last = tenths.len() - 1;
        tenths[last] = (target - head).max(0);
    }
    let whole = tenths.iter().all(|t| t % 10 == 0);
    let nums: Vec<String> = tenths
        .iter()
        .map(|t| {
            if whole || t % 10 == 0 {
                format!("{}", t / 10)
            } else {
                format!("{}.{}", t / 10, t % 10)
            }
        })
        .collect();
    if nums.len() > 1 && nums.iter().all(|n| *n == nums[0]) {
        return format!("{}×{}G", nums.len(), nums[0]);
    }
    format!("{}G", nums.join("+"))
}

fn offline_lines(hosts: &[Host], cfg: &Config, width: usize, lines: &mut Vec<StyledLine>) {
    for h in hosts.iter().filter(|h| {
        h.tried && !h.online && offline_enabled(cfg) && host_visible(h, &cfg.filter, &cfg.exclude)
    }) {
        lines.push(offline_line(h, width));
    }
}

fn best_free_card<'a>(hosts: &'a [Host], cfg: &Config) -> Option<(&'a Host, &'a Gpu, i64)> {
    let mut best: Option<(&Host, &Gpu, i64)> = None;
    for h in hosts
        .iter()
        .filter(|h| h.online && host_visible(h, &cfg.filter, &cfg.exclude))
    {
        for g in &h.gpus {
            if g.shared || g.mem_total <= 0 {
                continue;
            }
            let free = (g.mem_total - g.mem_used.max(0)).max(0);
            if best.map(|(_, _, b)| free > b).unwrap_or(true) {
                best = Some((h, g, free));
            }
        }
    }
    best
}

/// No `--need`: rank every discrete card by readiness, then by free VRAM.
/// Idle cards come first because a busy card with more free memory still
/// cannot take a job without contending for compute.
fn build_free_ranking(
    hosts: &[Host],
    cfg: &Config,
    width: usize,
    stable: &HashSet<CardKey>,
) -> Vec<StyledLine> {
    let min = cfg.min_free_mib.max(0);
    let mut rows: Vec<(usize, &Host, &Gpu, i64)> = Vec::new();
    for (hi, h) in hosts.iter().enumerate() {
        if !h.online || !host_visible(h, &cfg.filter, &cfg.exclude) {
            continue;
        }
        for g in &h.gpus {
            // Jetson's "VRAM" is system RAM; it cannot be compared with a
            // discrete card's free VRAM, so the ranking stays discrete-only.
            if g.shared || g.mem_total <= 0 {
                continue;
            }
            if let Some(mu) = cfg.max_util {
                if g.util < 0 || g.util > mu {
                    continue;
                }
            }
            let free = gpu_free_mib(g).unwrap_or(0);
            if free >= min {
                rows.push((hi, h, g, free));
            }
        }
    }
    rows.sort_by(|a, b| {
        // Execute-idle cards with almost no VRAM left are not useful candidates;
        // keep them below cards that can actually take a job.
        nearly_full(a.2)
            .cmp(&nearly_full(b.2))
            .then_with(|| headroom(a.2).cmp(&headroom(b.2)))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.2.index.cmp(&b.2.index))
    });

    let mut lines = Vec::new();
    let mut hdr = StyledLine::new();
    hdr.push(Seg::new("free cards", Tone::Bold));
    if min > 0 {
        hdr.push(Seg::new(format!("  ≥ {}", size_mib(min)), Tone::Dim));
    }
    if let Some(mu) = cfg.max_util {
        hdr.push(Seg::new(format!("  · util≤{mu}%"), Tone::Dim));
    }
    let hosts_with = hosts
        .iter()
        .filter(|h| {
            h.online
                && h.gpus.iter().any(|g| {
                    !g.shared
                        && g.mem_total > 0
                        && cfg.max_util.is_none_or(|mu| g.util >= 0 && g.util <= mu)
                        && gpu_free_mib(g).unwrap_or(0) >= min
                })
        })
        .count();
    hdr.push(Seg::new(
        format!(
            "  {} card{} on {} host{}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
            hosts_with,
            if hosts_with == 1 { "" } else { "s" }
        ),
        Tone::Dim,
    ));
    hdr.push(Seg::new("  · idle first", Tone::Dim));
    let idle = rows
        .iter()
        .filter(|r| headroom(r.2) == Headroom::Idle && !nearly_full(r.2))
        .count();
    let pool: i64 = rows.iter().map(|r| r.3).sum();
    hdr.push(Seg::new(
        format!("  · {idle} idle · {} pool", mib_g(pool)),
        Tone::Dim,
    ));
    lines.push(hdr);

    if rows.is_empty() {
        lines.push(StyledLine {
            segs: vec![Seg::new(
                if min > 0 {
                    format!("  no card has {} of free VRAM", size_mib(min))
                } else {
                    "  no discrete GPU reports free VRAM".into()
                },
                Tone::Dim,
            )],
            ..StyledLine::new()
        });
    } else {
        let host_w = rows
            .iter()
            .map(|(_, h, _, _)| h.label().width())
            .max()
            .unwrap_or(4)
            .clamp(4, 12);
        if let Some(header) = fit_header(width, host_w, true) {
            lines.push(header);
        }
        for (_, h, g, _) in rows {
            let mut l = fit_card_line(Some(h), g, width, host_w, true);
            set_highlight(&mut l, stable.contains(&(h.alias.clone(), g.index)));
            lines.push(l);
        }
    }

    offline_lines(hosts, cfg, width, &mut lines);
    lines
}

/// With `--need`: one card. Rank fitting cards by readiness (idle first), then
/// by free VRAM. A busy card with more VRAM still appears, but below idle cards.
fn build_fit_one(
    hosts: &[Host],
    cfg: &Config,
    need: &Need,
    width: usize,
    stable: &HashSet<CardKey>,
) -> Vec<StyledLine> {
    let mut rows: Vec<(usize, &Host, &Gpu, i64)> = Vec::new();
    for (hi, h) in hosts.iter().enumerate() {
        if !h.online || !host_visible(h, &cfg.filter, &cfg.exclude) {
            continue;
        }
        for g in &h.gpus {
            if let Some(free) = gpu_fits(g, need, cfg.max_util) {
                rows.push((hi, h, g, free));
            }
        }
    }
    rows.sort_by(|a, b| {
        headroom(a.2)
            .cmp(&headroom(b.2))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.2.index.cmp(&b.2.index))
    });

    let idle = rows
        .iter()
        .filter(|(_, _, g, _)| headroom(g) == Headroom::Idle)
        .count();
    let mut hdr = StyledLine::new();
    hdr.push(Seg::new(format!("need {}", need_label(need)), Tone::Bold));
    if rows.is_empty() {
        hdr.push(Seg::new("  no card fits", Tone::Red));
        if let Some((_, _, free)) = best_free_card(hosts, cfg) {
            hdr.push(Seg::new(
                format!("  · best free {}", mib_g(free)),
                Tone::Dim,
            ));
        }
    } else {
        hdr.push(Seg::new(
            format!(
                "  {} candidate{} · {idle} idle",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" }
            ),
            Tone::Dim,
        ));
        let max_free = rows.iter().map(|r| r.3).max().unwrap_or(0);
        hdr.push(Seg::new(
            format!("  · max free {}", mib_g(max_free)),
            Tone::Dim,
        ));
    }
    if let Some(mu) = cfg.max_util {
        hdr.push(Seg::new(format!("  · util≤{mu}%"), Tone::Dim));
    }

    let mut lines = vec![hdr];
    if rows.is_empty() {
        lines.push(StyledLine {
            segs: vec![Seg::new(
                format!(
                    "  no card has {} free{}",
                    size_mib(need.free_mib),
                    cfg.max_util
                        .map(|mu| format!(" with util ≤ {mu}%"))
                        .unwrap_or_default()
                ),
                Tone::Dim,
            )],
            ..StyledLine::new()
        });
    } else {
        let host_w = rows
            .iter()
            .map(|(_, h, _, _)| h.label().width())
            .max()
            .unwrap_or(4)
            .clamp(4, 12);
        if let Some(header) = fit_header(width, host_w, true) {
            lines.push(header);
        }
        for (_, h, g, _) in rows {
            let mut l = fit_card_line(Some(h), g, width, host_w, false);
            set_highlight(&mut l, stable.contains(&(h.alias.clone(), g.index)));
            lines.push(l);
        }
    }
    offline_lines(hosts, cfg, width, &mut lines);
    lines
}

/// With a multi-card `--need`: group qualifying cards by host (and by model
/// unless --any-model), then show hosts that could hold the job. FIT means one
/// group has enough cards and enough of them are idle-or-warm (or an explicit
/// --max-util accepts them); MEM means the VRAM fits but the cards are busy.
fn build_fit_many(
    hosts: &[Host],
    cfg: &Config,
    need: &Need,
    width: usize,
    stable: &HashSet<CardKey>,
) -> Vec<StyledLine> {
    struct Candidate<'a> {
        host_i: usize,
        host: &'a Host,
        model: String,
        cards: Vec<&'a Gpu>,
        ready: usize,
        max_free: i64,
        fits_mem: bool,
        fits: bool,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    for (hi, h) in hosts.iter().enumerate() {
        if !h.online || !host_visible(h, &cfg.filter, &cfg.exclude) {
            continue;
        }
        let groups = fit_groups(h, need, cfg.max_util, cfg.same_model);
        if let Some(best) = groups.into_iter().next() {
            if best.cards.is_empty() {
                continue;
            }
            let max_free = best
                .cards
                .iter()
                .map(|g| (g.mem_total - g.mem_used.max(0)).max(0))
                .max()
                .unwrap_or(0);
            let ready = group_ready(&best.cards, cfg.max_util);
            let fits_mem = best.cards.len() >= need.cards;
            candidates.push(Candidate {
                host_i: hi,
                host: h,
                model: best.model,
                fits: fits_mem && ready >= need.cards,
                fits_mem,
                ready,
                cards: best.cards,
                max_free,
            });
        }
    }
    candidates.sort_by(|a, b| {
        b.fits
            .cmp(&a.fits)
            .then_with(|| b.fits_mem.cmp(&a.fits_mem))
            .then_with(|| b.cards.len().cmp(&a.cards.len()))
            .then_with(|| b.max_free.cmp(&a.max_free))
            .then_with(|| a.host_i.cmp(&b.host_i))
    });

    let fit_hosts = candidates.iter().filter(|c| c.fits).count();
    let mut hdr = StyledLine::new();
    hdr.push(Seg::new(format!("need {}", need_label(need)), Tone::Bold));
    hdr.push(Seg::new(
        format!(
            "  {fit_hosts} host{} fit",
            if fit_hosts == 1 { "" } else { "s" }
        ),
        if fit_hosts > 0 {
            Tone::Green
        } else {
            Tone::Red
        },
    ));
    hdr.push(Seg::new(
        format!("  · {} with candidates", candidates.len()),
        Tone::Dim,
    ));
    if cfg.same_model {
        hdr.push(Seg::new("  · same model", Tone::Dim));
    } else {
        hdr.push(Seg::new("  · any model", Tone::Dim));
    }
    if let Some(mu) = cfg.max_util {
        hdr.push(Seg::new(format!("  · util≤{mu}%"), Tone::Dim));
    }

    let mut lines = vec![hdr];
    if candidates.is_empty() {
        lines.push(StyledLine {
            segs: vec![Seg::new(
                format!(
                    "  no host has {} cards with ≥{} free{}",
                    need.cards,
                    size_mib(need.free_mib),
                    cfg.max_util
                        .map(|mu| format!(" and util ≤ {mu}%"))
                        .unwrap_or_default()
                ),
                Tone::Dim,
            )],
            ..StyledLine::new()
        });
    } else {
        if let Some(header) = fit_header(width, 0, false) {
            lines.push(header);
        }
        for c in &candidates {
            let mut l = StyledLine::new();
            l.push(Seg::new(c.host.label(), Tone::Bold));
            if c.fits {
                l.push(Seg::new(
                    format!("  FIT {}", need_with_model(need, &c.model)),
                    Tone::Green,
                ));
            } else if c.fits_mem {
                l.push(Seg::new(
                    format!(
                        "  MEM {} · {}/{} idle/warm",
                        need_with_model(need, &c.model),
                        c.ready,
                        need.cards
                    ),
                    Tone::Yellow,
                ));
            } else {
                l.push(Seg::new(
                    format!(
                        "  {}{}/{} ≥{}",
                        if c.model.is_empty() {
                            String::new()
                        } else {
                            format!("{} ", c.model)
                        },
                        c.cards.len(),
                        need.cards,
                        size_mib(need.free_mib)
                    ),
                    Tone::Yellow,
                ));
            }
            l.push(Seg::new(
                format!("  · max {}", mib_g(c.max_free)),
                Tone::Dim,
            ));
            lines.push(l);
            // When a host has more candidates than the job needs, show the
            // best N (the group is already idle-first, then free) so the list
            // is the actual card selection rather than an open-ended pool.
            let shown = c.cards.len().min(need.cards);
            for g in c.cards.iter().take(shown) {
                let mut l = fit_card_line(None, g, width, 0, false);
                set_highlight(&mut l, stable.contains(&(c.host.alias.clone(), g.index)));
                lines.push(l);
            }
            if c.cards.len() > shown {
                lines.push(StyledLine {
                    segs: vec![Seg::new(
                        format!(
                            "  +{} more candidate{}",
                            c.cards.len() - shown,
                            if c.cards.len() - shown == 1 { "" } else { "s" }
                        ),
                        Tone::Dim,
                    )],
                    ..StyledLine::new()
                });
            }
            lines.push(StyledLine::new());
        }
    }
    offline_lines(hosts, cfg, width, &mut lines);
    lines
}

/// A per-host availability block for a total VRAM requirement. It answers
/// "can this one server pool its free cards to cover 80G, and how would that
/// split?" before the individual-card ranking below.
fn total_section(hosts: &[Host], cfg: &Config, total_mib: i64) -> Vec<StyledLine> {
    if total_mib <= 0 {
        return Vec::new();
    }
    struct Row<'a> {
        host_i: usize,
        host: &'a Host,
        plan: TotalPlan,
        fits: bool,
    }
    let mut rows: Vec<Row> = hosts
        .iter()
        .enumerate()
        .filter(|(_, h)| h.online && host_visible(h, &cfg.filter, &cfg.exclude))
        .map(|(i, h)| {
            let plan = total_plan(h, total_mib, cfg.max_util);
            Row {
                host_i: i,
                host: h,
                fits: plan.available >= total_mib,
                plan,
            }
        })
        .collect();
    if rows.is_empty() {
        return Vec::new();
    }
    rows.sort_by(|a, b| {
        b.fits
            .cmp(&a.fits)
            .then_with(|| {
                if a.fits && b.fits {
                    a.plan.parts.len().cmp(&b.plan.parts.len())
                } else {
                    b.plan.available.cmp(&a.plan.available)
                }
            })
            .then_with(|| b.plan.available.cmp(&a.plan.available))
            .then_with(|| a.host_i.cmp(&b.host_i))
    });

    let fit_n = rows.iter().filter(|r| r.fits).count();
    let mut hdr = StyledLine::new();
    hdr.push(Seg::new(
        format!("TOTAL {}", size_mib(total_mib)),
        Tone::Bold,
    ));
    hdr.push(Seg::new(
        format!("  {fit_n}/{} hosts fit", rows.len()),
        if fit_n > 0 { Tone::Green } else { Tone::Red },
    ));
    hdr.push(Seg::new("  · split idle/warm first", Tone::Dim));

    let host_w = rows
        .iter()
        .map(|r| r.host.label().width())
        .max()
        .unwrap_or(4)
        .clamp(4, 14);
    let mut lines = vec![hdr];
    for r in rows {
        let mut l = StyledLine::new();
        l.push(Seg::new(
            pad(&fit(&r.host.label(), host_w), host_w),
            Tone::Bold,
        ));
        l.push_raw(" ");
        if r.plan.parts.is_empty() {
            l.push(Seg::new("no cards", Tone::Dim));
        } else if r.fits {
            l.push(Seg::new(total_label(&r.plan, total_mib), Tone::Green));
        } else {
            l.push(Seg::new(
                format!(
                    "{} short {}",
                    total_label(&r.plan, total_mib),
                    size_mib(total_mib - r.plan.allocated())
                ),
                Tone::Yellow,
            ));
        }
        lines.push(l);
    }
    lines
}

/// The "which card can take a job now?" view. Without --need it is a pure
/// free-VRAM ranking; with --need it becomes a fit ranking, and multi-card
/// requirements are grouped per host. A total requirement adds a host-pool
/// section above the ranking.
pub fn build_free(
    hosts: &[Host],
    cfg: &Config,
    width: usize,
    stable: &HashSet<CardKey>,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = total_section(hosts, cfg, total_mib);
    if !lines.is_empty() {
        lines.push(StyledLine::new());
    }
    lines.extend(match cfg.need {
        Some(need) if need.cards <= 1 => build_fit_one(hosts, cfg, &need, width, stable),
        Some(need) => build_fit_many(hosts, cfg, &need, width, stable),
        None => build_free_ranking(hosts, cfg, width, stable),
    });
    lines
}

/// The mount that contains `path`, preferring the longest match so a dataset
/// below `/ssd` reports the space of the `/ssd` filesystem.
fn fs_for_path<'a>(fs: &'a [Fs], path: &str) -> Option<&'a Fs> {
    let p = if path == "/" {
        "/"
    } else {
        path.trim_end_matches('/')
    };
    fs.iter()
        .filter(|f| {
            let m = if f.mount == "/" {
                "/"
            } else {
                f.mount.trim_end_matches('/')
            };
            if m == "/" {
                p.starts_with('/')
            } else {
                p == m || p.strip_prefix(m).is_some_and(|r| r.starts_with('/'))
            }
        })
        .max_by_key(|f| f.mount.len())
}

/// The `paths` block under a host. Configured layouts always show their paths
/// with free space; hosts without one fall back to naming the fullest CODE and
/// DATA mount when it is at least 80% full. Tight mounts not already covered
/// by a configured path are still reported, so a layout never hides a problem.
fn paths_lines(h: &Host, roles: &Roles, width: usize) -> Vec<StyledLine> {
    let fs = dedup_fs(&h.fs);
    let mut groups: Vec<Vec<Seg>> = Vec::new();
    let mut covered: Vec<String> = Vec::new();

    if let Some(layout) = &h.layout {
        for (label, path) in &layout.paths {
            // Category dim, value readable: the configured label is the
            // handle, but the path is the concrete thing being reported.
            let mut segs = vec![
                Seg::new(format!("{label} "), Tone::Dim),
                Seg::new(format!("{path} "), Tone::Plain),
            ];
            match fs_for_path(&fs, path) {
                Some(f) => {
                    covered.push(f.mount.clone());
                    segs.push(Seg::new(format!("{} free", human_kb(f.avail)), Tone::Plain));
                    segs.push(Seg::new(format!(" {}%", f.pct()), pct_tone(f.pct())));
                }
                None => segs.push(Seg::new("not mounted", Tone::Dim)),
            }
            groups.push(segs);
        }
    }

    for (role, label) in [(Role::Code, "CODE"), (Role::Data, "DATA")] {
        let worst = fs
            .iter()
            .filter(|f| roles.classify_fs(f) == role)
            .max_by(|a, b| a.pct().cmp(&b.pct()).then_with(|| b.avail.cmp(&a.avail)));
        let Some(f) = worst else { continue };
        let pct = f.pct();
        if pct < 80 || covered.iter().any(|m| m == &f.mount) {
            continue;
        }
        let tone = pct_tone(pct);
        groups.push(vec![
            Seg::new(format!("{label} "), Tone::Dim),
            Seg::new(format!("{} ", f.mount), Tone::Plain),
            Seg::new(format!("{} free", human_kb(f.avail)), Tone::Plain),
            Seg::new(format!(" {pct}%"), tone),
        ]);
    }

    if groups.is_empty() {
        return Vec::new();
    }

    let name = h.layout.as_ref().map(|l| l.name.as_str()).unwrap_or("");
    let first = if name.is_empty() {
        "  paths  ".to_string()
    } else {
        format!("  paths  {name}  ")
    };
    let cont = " ".repeat(9);
    let mut out = Vec::new();
    let mut line = StyledLine::new();
    line.push(Seg::new(first.clone(), Tone::Dim));
    let mut used = first.width();
    let mut empty = true;
    for group in groups {
        let group_w: usize = group.iter().map(Seg::width).sum();
        let sep = if empty { 0 } else { 5 }; // "  ·  "
        if !empty && used + sep + group_w > width {
            out.push(line);
            line = StyledLine::new();
            line.push(Seg::new(cont.clone(), Tone::Dim));
            used = cont.width();
            empty = true;
        }
        if !empty {
            line.push(Seg::new("  ·  ", Tone::Faint));
            used += sep;
        }
        for seg in group {
            used += seg.width();
            line.push(seg);
        }
        empty = false;
    }
    out.push(line);
    out
}

/// In the data view the table already lists every mount, so only the
/// configured labels are added, without repeating free-space numbers.
fn layout_labels_line(h: &Host) -> Option<StyledLine> {
    let layout = h.layout.as_ref()?;
    let mut l = StyledLine::new();
    l.push(Seg::new("  ", Tone::Dim));
    if !layout.name.is_empty() {
        l.push(Seg::new(format!("{}  ", layout.name), Tone::Bold));
    }
    for (i, (label, path)) in layout.paths.iter().enumerate() {
        if i > 0 {
            l.push(Seg::new("  ·  ", Tone::Faint));
        }
        l.push(Seg::new(format!("{label} "), Tone::Dim));
        l.push(Seg::new(path.as_str(), Tone::Plain));
    }
    Some(l)
}

fn offline_enabled(cfg: &Config) -> bool {
    cfg.show_all
        || cfg.watch
        || cfg.explicit_hosts
        || cfg.filter.is_some()
        || !cfg.exclude.is_empty()
}

fn offline_line(h: &Host, width: usize) -> StyledLine {
    let err = h.error.clone().unwrap_or_else(|| "unreachable".into());
    let mut l = StyledLine::new();
    l.offline = true;
    l.host_marker = Some(h.alias.clone());
    l.push(Seg::new("offline ", Tone::Yellow));
    l.push(Seg::new(h.label(), Tone::Plain));
    if !err.is_empty() {
        l.push(Seg::new(
            format!("  {}", fit(&err, width.saturating_sub(20))),
            Tone::Dim,
        ));
    }
    l
}

struct SharedRow {
    mount: String,
    fstype: String,
    size: i64,
    avail: i64,
    pct: i64,
    hosts: usize,
}

/// One row per distinct network filesystem, not per host: /nas0 is mounted on
/// many machines but is the same shared resource, so summing it into each
/// host's local DATA would both duplicate and hide its real free space.
fn shared_rows(online: &[&Host], roles: &Roles) -> Vec<SharedRow> {
    let mut rows: Vec<(String, SharedRow)> = Vec::new();
    for h in online {
        for f in dedup_fs(&h.fs) {
            if roles.classify_fs(&f) != Role::Shared {
                continue;
            }
            let key = if f.source.is_empty() {
                f.mount.clone()
            } else {
                f.source.clone()
            };
            match rows.iter_mut().find(|(k, _)| *k == key) {
                Some((_, row)) => {
                    row.avail = row.avail.min(f.avail.max(0));
                    row.size = row.size.max(f.size);
                    row.pct = row.pct.max(f.pct());
                    row.hosts += 1;
                }
                None => rows.push((
                    key,
                    SharedRow {
                        mount: f.mount.clone(),
                        fstype: f.fstype.clone(),
                        size: f.size,
                        avail: f.avail.max(0),
                        pct: f.pct(),
                        hosts: 1,
                    },
                )),
            }
        }
    }
    let mut out: Vec<SharedRow> = rows.into_iter().map(|(_, r)| r).collect();
    out.sort_by(|a, b| b.pct.cmp(&a.pct).then(a.avail.cmp(&b.avail)));
    out
}

/// Render the `all` view body: shared storage, then every host with every GPU
/// card and its SYS/CODE/DATA totals. This is the full picture; `gpu` and
/// `data` are the same information restricted to one section, not a different
/// level of detail.
pub fn build_all(
    hosts: &[Host],
    cfg: &Config,
    roles: &Roles,
    width: usize,
    sort_free: bool,
    stable: &HashSet<CardKey>,
    total_mib: i64,
) -> Vec<StyledLine> {
    let online: Vec<&Host> = hosts
        .iter()
        .filter(|h| h.online && host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let offline: Vec<&Host> = hosts
        .iter()
        .filter(|h| {
            h.tried
                && !h.online
                && offline_enabled(cfg)
                && host_visible(h, &cfg.filter, &cfg.exclude)
        })
        .collect();

    let mut lines = Vec::new();
    let shared = shared_rows(&online, roles);
    for s in &shared {
        let tone = pct_tone(s.pct);
        let mut l = StyledLine::new();
        l.push(Seg::new("shared  ", Tone::Dim));
        l.push(Seg::new(format!("{}  ", s.mount), Tone::Plain));
        l.push(Seg::new(format!("{}  ", s.fstype), Tone::Dim));
        l.push(Seg::new(
            format!("{} free / {}", human_kb(s.avail), human_kb(s.size)),
            Tone::Plain,
        ));
        l.push(Seg::new(format!("  {}%", s.pct), tone));
        if s.hosts > 1 {
            l.push(Seg::new(format!("  · {} hosts", s.hosts), Tone::Dim));
        }
        lines.push(l);
    }
    if !shared.is_empty() {
        lines.push(StyledLine::new());
    }

    for h in online {
        lines.extend(host_heading(h, cfg, roles, true, width, total_mib));
        lines.extend(paths_lines(h, roles, width));
        if card_cols(width).wide {
            lines.push(card_header(width));
        }
        for g in sorted_gpus(&h.gpus, sort_free) {
            let mut l = card_line(g, width);
            set_highlight(&mut l, stable.contains(&(h.alias.clone(), g.index)));
            lines.push(l);
            if cfg.top {
                if let Some(t) = top_proc_line(h, g.index, width) {
                    lines.push(t);
                }
            }
        }
        lines.push(StyledLine::new());
    }

    for h in offline {
        lines.push(offline_line(h, width));
    }
    lines
}

fn ordered<'a>(hosts: &'a [Host], cfg: &Config) -> Vec<&'a Host> {
    let mut v: Vec<&Host> = hosts
        .iter()
        .filter(|h| h.online && host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    v.extend(hosts.iter().filter(|h| {
        h.tried && !h.online && offline_enabled(cfg) && host_visible(h, &cfg.filter, &cfg.exclude)
    }));
    v
}

pub fn build_gpu(
    hosts: &[Host],
    cfg: &Config,
    roles: &Roles,
    width: usize,
    sort_free: bool,
    stable: &HashSet<CardKey>,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    for h in ordered(hosts, cfg) {
        if !h.online {
            lines.push(offline_line(h, width));
            continue;
        }
        lines.extend(host_heading(h, cfg, roles, false, width, total_mib));
        if card_cols(width).wide {
            lines.push(card_header(width));
        }
        for g in sorted_gpus(&h.gpus, sort_free) {
            let mut l = card_line(g, width);
            set_highlight(&mut l, stable.contains(&(h.alias.clone(), g.index)));
            lines.push(l);
            if cfg.top {
                if let Some(t) = top_proc_line(h, g.index, width) {
                    lines.push(t);
                }
            }
        }

        if cfg.procs && !h.procs.is_empty() {
            for p in &h.procs {
                let mut l = StyledLine::new();
                l.push_raw(format!("    {:<8} ", p.pid));
                l.push_raw(pad(&fit(&p.owner(), 14), 14));
                l.push_raw(" ");
                l.push_raw(pad(&if p.mem >= 0 { mib_g(p.mem) } else { "-".into() }, 7));
                l.push_raw(" ");
                let room = width.saturating_sub(35).max(10);
                l.push(Seg::new(fit(&p.cmd, room), Tone::Dim));
                lines.push(l);
            }
        }
        lines.push(StyledLine::new());
    }
    lines
}

pub fn build_data(hosts: &[Host], cfg: &Config, roles: &Roles, width: usize) -> Vec<StyledLine> {
    let host_w = 14.min(
        hosts
            .iter()
            .map(|h| h.label().width().max(4))
            .max()
            .unwrap_or(4),
    );
    let role_w = 6;
    let mount_w = 20.min(width.saturating_sub(host_w + role_w + 40)).max(8);
    let mut lines = Vec::new();
    let mut hdr = StyledLine::new();
    push_str_cell(&mut hdr, "HOST", host_w);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "ROLE", role_w);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "MOUNT", mount_w);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "TYPE", 8);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "SIZE", 7);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "USED", 7);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "FREE", 7);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "USE", 4);
    hdr.segs.iter_mut().for_each(|s| s.tone = Tone::Accent);
    lines.push(hdr);

    for h in hosts {
        if !host_visible(h, &cfg.filter, &cfg.exclude) {
            continue;
        }
        if !h.online {
            if h.tried && offline_enabled(cfg) {
                let mut l = StyledLine::new();
                l.offline = true;
                l.push(Seg::new("offline ", Tone::Yellow));
                l.push(Seg::new(&h.alias, Tone::Plain));
                if let Some(e) = &h.error {
                    l.push(Seg::new(
                        format!("  {}", fit(e, width.saturating_sub(20))),
                        Tone::Dim,
                    ));
                }
                lines.push(l);
            }
            continue;
        }
        let mut rows: Vec<(Role, i64, Fs)> = dedup_fs(&h.fs)
            .into_iter()
            .map(|f| (roles.classify_fs(&f), f.pct(), f))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        for (role, pct, f) in rows {
            let mut l = StyledLine::new();
            push_str_cell(&mut l, &h.label(), host_w);
            l.push_raw(" ");
            push_str_cell(&mut l, role.as_str(), role_w);
            l.push_raw(" ");
            push_str_cell(&mut l, &f.mount, mount_w);
            l.push_raw(" ");
            push_str_cell(&mut l, &f.fstype, 8);
            l.push_raw(" ");
            push_str_cell(&mut l, &human_kb(f.size), 7);
            l.push_raw(" ");
            push_str_cell(&mut l, &human_kb(f.used), 7);
            l.push_raw(" ");
            push_str_cell(&mut l, &human_kb(f.avail), 7);
            l.push_raw(" ");
            l.push(Seg::new(pad(&format!("{pct}%"), 4), pct_tone(pct)));
            lines.push(l);
        }
        if let Some(l) = layout_labels_line(h) {
            lines.push(l);
        }
    }
    lines
}

/// Final width safety for workspace lines whose content comes from several
/// sections and may carry long hostnames, paths or model names.
pub fn clip_to_width(line: &mut StyledLine, max_width: usize) {
    if max_width == 0 {
        line.segs.clear();
        return;
    }
    let total: usize = line.segs.iter().map(Seg::width).sum();
    if total <= max_width {
        return;
    }
    let target = max_width.saturating_sub(1);
    let mut out: Vec<Seg> = Vec::new();
    let mut used = 0usize;
    for seg in line.segs.drain(..) {
        let sw = seg.width();
        if used + sw <= target {
            used += sw;
            out.push(seg);
            continue;
        }
        let avail = target.saturating_sub(used);
        let mut text = String::new();
        let mut w = 0usize;
        for ch in seg.text.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if w + cw > avail {
                break;
            }
            text.push(ch);
            w += cw;
        }
        if !text.is_empty() || out.is_empty() {
            text.push('…');
            out.push(Seg::new(text, seg.tone));
        }
        break;
    }
    if !out.last().is_some_and(|s| s.text.ends_with('…')) {
        if let Some(last) = out.last_mut() {
            last.text.push('…');
        } else {
            out.push(Seg::new("…", Tone::Dim));
        }
    }
    line.segs = out;
}

/// Offline status for a single host inside its workspace, using the same
/// convention as the multi-host views.
pub fn workspace_offline_line(h: &Host, width: usize) -> StyledLine {
    offline_line(h, width)
}

/// Filesystem table for one host inside the workspace. The workspace header
/// already carries the host identity, so the HOST column is omitted.
pub fn build_workspace_data(h: &Host, roles: &Roles, width: usize) -> Vec<StyledLine> {
    let role_w = 6;
    let fixed = role_w + 6 + 8 + 7 + 7 + 7 + 4;
    let mount_w = 24.min(width.saturating_sub(fixed)).max(8);
    let mut lines = Vec::new();
    let fs = dedup_fs(&h.fs);
    if fs.is_empty() {
        let mut l = StyledLine::new();
        l.push(Seg::new("  no filesystem data yet", Tone::Dim));
        lines.push(l);
        return lines;
    }
    let mut hdr = StyledLine::new();
    push_str_cell(&mut hdr, "ROLE", role_w);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "MOUNT", mount_w);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "TYPE", 8);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "SIZE", 7);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "USED", 7);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "FREE", 7);
    hdr.push_raw(" ");
    push_str_cell(&mut hdr, "USE", 4);
    hdr.segs.iter_mut().for_each(|s| s.tone = Tone::Accent);
    lines.push(hdr);

    let mut rows: Vec<(Role, i64, Fs)> = fs
        .into_iter()
        .map(|f| (roles.classify_fs(&f), f.pct(), f))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    for (role, pct, f) in rows {
        let mut l = StyledLine::new();
        push_str_cell(&mut l, role.as_str(), role_w);
        l.push_raw(" ");
        push_str_cell(&mut l, &f.mount, mount_w);
        l.push_raw(" ");
        push_str_cell(&mut l, &f.fstype, 8);
        l.push_raw(" ");
        push_str_cell(&mut l, &human_kb(f.size), 7);
        l.push_raw(" ");
        push_str_cell(&mut l, &human_kb(f.used), 7);
        l.push_raw(" ");
        push_str_cell(&mut l, &human_kb(f.avail), 7);
        l.push_raw(" ");
        l.push(Seg::new(pad(&format!("{pct}%"), 4), pct_tone(pct)));
        lines.push(l);
    }
    if let Some(l) = layout_labels_line(h) {
        lines.push(l);
    }
    for l in &mut lines {
        clip_to_width(l, width);
    }
    lines
}

/// GPU cards for one host inside the workspace. The workspace header is the
/// host identity; this section only carries the card table and process rows.
pub fn build_workspace_gpu(
    h: &Host,
    cfg: &Config,
    width: usize,
    sort_free: bool,
    stable: &HashSet<CardKey>,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    if h.gpus.is_empty() {
        let mut l = StyledLine::new();
        l.push(Seg::new("  no NVIDIA GPU", Tone::Dim));
        lines.push(l);
    } else {
        if card_cols(width).wide {
            lines.push(card_header(width));
        }
        for g in sorted_gpus(&h.gpus, sort_free) {
            let mut l = card_line(g, width);
            set_highlight(&mut l, stable.contains(&(h.alias.clone(), g.index)));
            lines.push(l);
            if cfg.top {
                if let Some(t) = top_proc_line(h, g.index, width) {
                    lines.push(t);
                }
            }
        }
    }
    if cfg.procs && !h.procs.is_empty() {
        for p in &h.procs {
            let mut l = StyledLine::new();
            l.push_raw(format!("    {:<8} ", p.pid));
            l.push_raw(pad(&fit(&p.owner(), 14), 14));
            l.push_raw(" ");
            l.push_raw(pad(&if p.mem >= 0 { mib_g(p.mem) } else { "-".into() }, 7));
            l.push_raw(" ");
            let room = width.saturating_sub(35).max(10);
            l.push(Seg::new(fit(&p.cmd, room), Tone::Dim));
            lines.push(l);
        }
    }
    for l in &mut lines {
        clip_to_width(l, width);
    }
    lines
}

fn fmt_uptime(secs: i64) -> String {
    if secs <= 0 {
        return "—".into();
    }
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else {
        format!("{m}m")
    }
}

fn workspace_system_line(h: &Host, cfg: &Config) -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("  system   ", Tone::Dim));
    let Some(i) = &h.info else {
        l.push(Seg::new("no system info", Tone::Dim));
        return l;
    };
    l.push(Seg::new(fit(&i.hostname, 36), Tone::Plain));
    if i.nproc > 0 {
        l.push(Seg::new(format!("  {}c", i.nproc), Tone::Dim));
    }
    if i.load[0] >= 0.0 {
        l.push(Seg::new(format!("  load {:.2}", i.load[0]), Tone::Dim));
    }
    if i.uptime > 0 {
        l.push(Seg::new(
            format!("  up {}", fmt_uptime(i.uptime)),
            Tone::Dim,
        ));
    }
    if cfg.show_ram {
        if let Some((u, t, p)) = h.ram() {
            l.push(Seg::new(format!("  RAM {u}/{t}G {p}%"), Tone::Dim));
        }
    }
    l
}

pub fn workspace_gpu_summary_line(h: &Host, cfg: &Config, total_mib: i64) -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("  gpu      ", Tone::Dim));
    if h.gpus.is_empty() {
        l.push(Seg::new("no NVIDIA GPU", Tone::Dim));
        return l;
    }
    if h.gpus.iter().any(|g| g.shared) {
        let n = h.gpus.len();
        l.push(Seg::new(
            if n == 1 {
                "GPU shared".to_string()
            } else {
                format!("GPU shared ×{n}")
            },
            Tone::Dim,
        ));
        return l;
    }
    let n = h.gpus.len();
    let free_cards = h
        .gpus
        .iter()
        .filter(|g| headroom(g) == Headroom::Idle && !nearly_full(g))
        .count();
    let max_free = h.gpus.iter().filter_map(gpu_free_mib).max();
    if let Some(m) = max_free {
        l.push(Seg::new("max free ", Tone::Dim));
        l.push(Seg::new(mib_g(m), Tone::Bold));
        l.push(Seg::new(" · ", Tone::Faint));
    }
    l.push(Seg::new(
        format!("{free_cards}/{n} idle"),
        if free_cards > 0 {
            Tone::Green
        } else {
            Tone::Yellow
        },
    ));
    if let Some(need) = cfg.need {
        let groups = fit_groups(h, &need, cfg.max_util, cfg.same_model);
        let best = groups.first();
        let enough = best.map(|g| g.cards.len()).unwrap_or(0);
        let idle = best.map(|g| idle_count(&g.cards)).unwrap_or(0);
        let ready = best
            .map(|g| group_ready(&g.cards, cfg.max_util))
            .unwrap_or(0);
        let model = best.map(|g| g.model.as_str()).unwrap_or("");
        let model_prefix = if model.is_empty() {
            String::new()
        } else {
            format!("{model} ")
        };
        if enough >= need.cards && ready >= need.cards {
            l.push(Seg::new(
                format!(" · FIT {}", need_with_model(&need, model)),
                Tone::Green,
            ));
        } else if enough >= need.cards {
            let why = if need.cards > 1 {
                format!("{ready}/{} idle/warm", need.cards)
            } else {
                format!("{idle} idle")
            };
            l.push(Seg::new(
                format!(" · MEM {} · {why}", need_with_model(&need, model)),
                Tone::Yellow,
            ));
        } else if enough > 0 {
            l.push(Seg::new(
                format!(
                    " · {model_prefix}{enough}/{} ≥{}",
                    need.cards,
                    size_mib(need.free_mib)
                ),
                Tone::Yellow,
            ));
        } else {
            l.push(Seg::new(
                format!(" · no card ≥{}", size_mib(need.free_mib)),
                Tone::Dim,
            ));
        }
    } else if cfg.min_free_mib > 0 {
        let enough = h
            .gpus
            .iter()
            .filter(|g| {
                !g.shared && g.mem_total > 0 && gpu_free_mib(g).unwrap_or(0) >= cfg.min_free_mib
            })
            .count();
        l.push(Seg::new(
            format!(" · {enough}/{n} ≥{}", size_mib(cfg.min_free_mib)),
            if enough > 0 { Tone::Green } else { Tone::Dim },
        ));
    }
    if total_mib > 0 {
        let plan = total_plan(h, total_mib, cfg.max_util);
        let label = total_label(&plan, total_mib);
        if plan.available >= total_mib {
            l.push(Seg::new(
                format!(" · TOTAL {}: {label}", size_mib(total_mib)),
                Tone::Green,
            ));
        } else if plan.allocated() > 0 {
            l.push(Seg::new(
                format!(
                    " · TOTAL {}: {label} short {}",
                    size_mib(total_mib),
                    size_mib(total_mib - plan.allocated())
                ),
                Tone::Yellow,
            ));
        } else {
            l.push(Seg::new(
                format!(" · TOTAL {}: no cards", size_mib(total_mib)),
                Tone::Dim,
            ));
        }
    }
    l
}

fn workspace_disk_lines(h: &Host, roles: &Roles, width: usize) -> Vec<StyledLine> {
    let paths = paths_lines(h, roles, width);
    if !paths.is_empty() {
        return paths;
    }
    let mut l = StyledLine::new();
    l.push(Seg::new("  disk     ", Tone::Dim));
    let fs = dedup_fs(&h.fs);
    if fs.is_empty() {
        l.push(Seg::new("no filesystem data yet", Tone::Dim));
        return vec![l];
    }
    let mut first = true;
    for (role, label) in [
        (Role::System, "SYS"),
        (Role::Code, "CODE"),
        (Role::Data, "DATA"),
    ] {
        if let Some((text, pct)) = role_cell(roles, role, &fs) {
            if !first {
                l.push(Seg::new("   ·   ", Tone::Faint));
            }
            l.push(Seg::new(format!("{label} "), Tone::Dim));
            l.push(Seg::new(text, Tone::Plain));
            l.push(Seg::new(format!(" {pct}%"), pct_tone(pct)));
            first = false;
        }
    }
    if first {
        l.push(Seg::new("no local filesystem summary", Tone::Dim));
    }
    vec![l]
}

fn workspace_net_line(h: &Host, cfg: &Config) -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("  net      ", Tone::Dim));
    for (i, channel) in NetChannel::ALL.iter().enumerate() {
        if i > 0 {
            l.push(Seg::new("   ·   ", Tone::Faint));
        }
        let health = net_channel_health(h, *channel, cfg);
        let spec = net_row_spec(h, *channel, cfg);
        l.push(Seg::new(channel.label(), Tone::Plain));
        l.push(Seg::new(" ", Tone::Plain));
        l.push(Seg::new(health.glyph(), proxy_tone(health)));
        l.push(Seg::new(format!(" {}", spec.service.0), spec.service.1));
    }
    l
}

/// Host overview: system identity, GPU availability, storage paths and the two
/// net channels. The agent summary is appended by `agent_ui` because it uses
/// the agent probe layout helpers.
pub fn workspace_overview_lines(
    h: &Host,
    cfg: &Config,
    roles: &Roles,
    width: usize,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = vec![
        workspace_system_line(h, cfg),
        workspace_gpu_summary_line(h, cfg, total_mib),
    ];
    lines.extend(workspace_disk_lines(h, roles, width));
    lines.push(workspace_net_line(h, cfg));
    for l in &mut lines {
        clip_to_width(l, width);
    }
    lines
}

// ------------------------------------------------------------- net view ----

fn net_cell(l: &mut StyledLine, text: &str, width: usize, tone: Tone) {
    l.push(Seg::new(pad(&fit(text, width), width), tone));
}

fn net_service_cell(local: Option<&LocalService>) -> (String, Tone) {
    match local.map(|l| l.status).unwrap_or(LocalStatus::Missing) {
        LocalStatus::Running => ("running".into(), Tone::Green),
        LocalStatus::Stopped => ("stopped".into(), Tone::Yellow),
        LocalStatus::Missing => ("none".into(), Tone::Dim),
    }
}

fn net_tunnel_cell(l: &mut StyledLine, local: Option<&LocalService>, width: usize) {
    let Some(f) = local.and_then(|l| l.forward.as_ref()) else {
        net_cell(l, "–", width, Tone::Dim);
        return;
    };
    let port = f.port.to_string();
    let rest = format!("→{}", f.upstream);
    let full = format!("{port}{rest}");
    if full.width() <= width {
        let port_w = port.width();
        let rest = fit(&rest, width.saturating_sub(port_w));
        let rest_w = rest.width();
        l.push(Seg::new(port, Tone::Bold));
        l.push(Seg::new(rest, Tone::Dim));
        l.push_raw(" ".repeat(width.saturating_sub(port_w + rest_w)));
    } else {
        l.push(Seg::new(pad(&fit(&full, width), width), Tone::Dim));
    }
}

fn net_env_cell(state: Option<&ProxyState>) -> (String, Tone) {
    let Some(st) = state else {
        return ("–".into(), Tone::Dim);
    };
    let Some(probe) = &st.remote.last else {
        return ("–".into(), Tone::Dim);
    };
    if probe.ssh_error.is_some() {
        return ("–".into(), Tone::Dim);
    }
    if !probe.env_present {
        return ("missing".into(), Tone::Yellow);
    }
    match probe.env_port {
        Some(port) => match st.local.port() {
            Some(tunnel) if port != tunnel => (format!(":{port}≠"), Tone::Yellow),
            _ => (format!(":{port}"), Tone::Plain),
        },
        None => ("no port".into(), Tone::Yellow),
    }
}

fn net_magpie_config_cell(state: Option<&MagpieState>) -> (String, Tone) {
    let Some(st) = state else {
        return ("–".into(), Tone::Dim);
    };
    let Some(probe) = &st.remote.last else {
        return ("–".into(), Tone::Dim);
    };
    if probe.ssh_error.is_some() {
        return ("–".into(), Tone::Dim);
    }
    if !probe.installed {
        return ("not installed".into(), Tone::Yellow);
    }
    if !probe.running {
        return ("stopped".into(), Tone::Yellow);
    }
    let version = probe
        .version
        .clone()
        .unwrap_or_else(|| "running".to_string());
    match &probe.provider {
        ProviderCheck::Points => (version, Tone::Green),
        ProviderCheck::Unknown => (version, Tone::Plain),
        ProviderCheck::Missing => ("no mac provider".into(), Tone::Yellow),
        ProviderCheck::Mismatch(_) => (format!("{version} ≠"), Tone::Yellow),
    }
}

fn net_magpie_provider_cell(probe: &MagpieProbe) -> (String, Tone) {
    match &probe.provider {
        ProviderCheck::Points => ("mac → tunnel".into(), Tone::Green),
        ProviderCheck::Unknown => ("mac unknown".into(), Tone::Dim),
        ProviderCheck::Missing => ("mac missing".into(), Tone::Yellow),
        ProviderCheck::Mismatch(detail) => (format!("mac → {detail}"), Tone::Yellow),
    }
}

fn net_listen_from(listeners: Vec<&Listener>) -> (String, Tone) {
    if listeners.is_empty() {
        return ("none".into(), Tone::Yellow);
    }
    if let Some(exposed) = listeners
        .iter()
        .find(|l| !crate::proxy::is_loopback(&l.addr))
    {
        return (format!("{}:{}", exposed.addr, exposed.port), Tone::Yellow);
    }
    let first = listeners[0];
    (format!("{}:{}", first.addr, first.port), Tone::Plain)
}

fn net_listen_cell(state: Option<&ProxyState>) -> (String, Tone) {
    let Some(st) = state else {
        return ("–".into(), Tone::Dim);
    };
    let Some(probe) = &st.remote.last else {
        return ("–".into(), Tone::Dim);
    };
    if probe.ssh_error.is_some() {
        return ("–".into(), Tone::Dim);
    }
    net_listen_from(st.relevant_listeners())
}

fn net_magpie_listen_cell(
    state: Option<&MagpieState>,
    settings: &MagpieSettings,
    alias: &str,
) -> (String, Tone) {
    let Some(st) = state else {
        return ("–".into(), Tone::Dim);
    };
    let Some(probe) = &st.remote.last else {
        return ("–".into(), Tone::Dim);
    };
    if probe.ssh_error.is_some() {
        return ("–".into(), Tone::Dim);
    }
    net_listen_from(st.relevant_listeners(settings, alias))
}

fn net_reach_cell(state: Option<&ProxyState>) -> (String, Tone) {
    let Some(st) = state else {
        return ("–".into(), Tone::Dim);
    };
    if st.remote.checking {
        return ("checking…".into(), Tone::Dim);
    }
    let Some(probe) = &st.remote.last else {
        return if st.local.status == LocalStatus::Missing {
            ("–".into(), Tone::Dim)
        } else {
            ("unchecked".into(), Tone::Dim)
        };
    };
    if probe.ssh_error.is_some() {
        return ("ssh failed".into(), Tone::Red);
    }
    match &probe.reach {
        Reach::Unchecked => ("unchecked".into(), Tone::Dim),
        Reach::Ok { code, latency_ms } => (format!("ok {code} {latency_ms}ms"), Tone::Green),
        Reach::Timeout => ("timeout".into(), Tone::Red),
        Reach::Failed(detail) => (detail.clone(), Tone::Red),
    }
}

fn net_magpie_reach_cell(state: Option<&MagpieState>) -> (String, Tone) {
    let Some(st) = state else {
        return ("–".into(), Tone::Dim);
    };
    if st.remote.checking {
        return ("checking…".into(), Tone::Dim);
    }
    let Some(probe) = &st.remote.last else {
        return if st.local.status == LocalStatus::Missing {
            ("–".into(), Tone::Dim)
        } else {
            ("unchecked".into(), Tone::Dim)
        };
    };
    if probe.ssh_error.is_some() {
        return ("ssh failed".into(), Tone::Red);
    }
    match &probe.reach {
        Reach::Unchecked => ("unchecked".into(), Tone::Dim),
        Reach::Ok { code, latency_ms } => (format!("ok {code} {latency_ms}ms"), Tone::Green),
        Reach::Timeout => ("timeout".into(), Tone::Red),
        Reach::Failed(detail) => (detail.clone(), Tone::Red),
    }
}

fn net_notes(
    state: &ProxyState,
    settings: &ProxySettings,
    width: usize,
    lines: &mut Vec<StyledLine>,
) {
    if let Some(probe) = &state.remote.last {
        if let Some(err) = &probe.ssh_error {
            lines.extend(wrap_note("  ssh ", "      ", err, width, Tone::Red));
        }
    }
    let warnings = state.warnings(settings);
    if !warnings.is_empty() {
        lines.extend(wrap_note(
            "  ! ",
            "    ",
            &warnings.join(" · "),
            width,
            Tone::Yellow,
        ));
    }
    if state.local.status != LocalStatus::Running {
        if let Some(err) = &state.local.last_error {
            lines.extend(wrap_note(
                "  ! ",
                "    ",
                &format!("last launch error: {err}"),
                width,
                Tone::Yellow,
            ));
        }
    }
}

fn net_magpie_notes(
    state: &MagpieState,
    settings: &MagpieSettings,
    alias: &str,
    width: usize,
    lines: &mut Vec<StyledLine>,
) {
    if let Some(probe) = &state.remote.last {
        if let Some(err) = &probe.ssh_error {
            lines.extend(wrap_note("  ssh ", "      ", err, width, Tone::Red));
        }
    }
    let warnings = state.warnings(settings, alias);
    if !warnings.is_empty() {
        lines.extend(wrap_note(
            "  ! ",
            "    ",
            &warnings.join(" · "),
            width,
            Tone::Yellow,
        ));
    }
    if state.local.status != LocalStatus::Running {
        if let Some(err) = &state.local.last_error {
            lines.extend(wrap_note(
                "  ! ",
                "    ",
                &format!("last launch error: {err}"),
                width,
                Tone::Yellow,
            ));
        }
    }
}

pub fn net_local_gateways_line(cfg: &Config) -> StyledLine {
    let g = &cfg.net_gateways;
    let mut l = StyledLine::new();
    l.push(Seg::new("local  ", Tone::Dim));
    l.push(Seg::new("proxy ", Tone::Dim));
    l.push(Seg::new(&cfg.local.proxy.upstream, Tone::Plain));
    l.push(Seg::new(" ", Tone::Faint));
    if !g.checked {
        l.push(Seg::new("…", Tone::Dim));
    } else if g.proxy.ok {
        l.push(Seg::new("✓", Tone::Green));
    } else {
        l.push(Seg::new("✗", Tone::Red));
        if !g.proxy.detail.is_empty() {
            l.push(Seg::new(format!(" ({})", g.proxy.detail), Tone::Dim));
        }
    }
    l.push(Seg::new("   ·   ", Tone::Faint));
    l.push(Seg::new("magpie ", Tone::Dim));
    l.push(Seg::new(&cfg.local.magpie.upstream, Tone::Plain));
    l.push(Seg::new(" ", Tone::Faint));
    if !g.checked {
        l.push(Seg::new("…", Tone::Dim));
    } else if g.magpie.ok {
        l.push(Seg::new("✓", Tone::Green));
        if !g.magpie.detail.is_empty() {
            l.push(Seg::new(format!(" {}", g.magpie.detail), Tone::Dim));
        }
    } else {
        l.push(Seg::new("✗", Tone::Red));
        if !g.magpie.detail.is_empty() {
            l.push(Seg::new(format!(" ({})", g.magpie.detail), Tone::Dim));
        }
    }
    l
}

/// Detailed net table: local LaunchAgent state, tunnel forward, remote
/// proxy.env or remote Magpie readiness, listener bind, end-to-end result and
/// check time for both independent channels (proxy and magpie). This is read
/// at startup and refreshed only on `r`, not polled.
pub struct NetView {
    pub lines: Vec<StyledLine>,
    /// Line range of the selected `(host, channel)` row/block, if any.
    pub selected: Option<(usize, usize)>,
}

pub fn build_net(hosts: &[Host], cfg: &Config, width: usize) -> Vec<StyledLine> {
    build_net_view(hosts, cfg, width, None).lines
}

struct NetRowSpec<'a> {
    health: Health,
    has_service: bool,
    service: (String, Tone),
    tunnel_local: Option<&'a LocalService>,
    remote: (String, Tone),
    listen: (String, Tone),
    reach: (String, Tone),
    checked: &'a str,
}

fn wrap_note(prefix: &str, cont: &str, body: &str, width: usize, tone: Tone) -> Vec<StyledLine> {
    let mut out = Vec::new();
    let mut l = StyledLine::new();
    l.push(Seg::new(prefix, Tone::Dim));
    let mut used = prefix.width();
    let mut first_word = true;
    for word in body.split_whitespace() {
        let w = word.width();
        if !first_word && used + 1 + w > width && used > prefix.width() {
            out.push(l);
            l = StyledLine::new();
            l.push(Seg::new(cont, Tone::Dim));
            used = cont.width();
            first_word = true;
        }
        if !first_word {
            l.push_raw(" ");
            used += 1;
        }
        l.push(Seg::new(word, tone));
        used += w;
        first_word = false;
    }
    out.push(l);
    out
}

fn net_row_spec<'a>(h: &'a Host, channel: NetChannel, cfg: &Config) -> NetRowSpec<'a> {
    match channel {
        NetChannel::Proxy => {
            let state = h.proxy.as_ref();
            let local = state.map(|s| &s.local);
            let checked = state
                .and_then(|s| s.remote.checked_at.as_deref())
                .unwrap_or("–");
            NetRowSpec {
                health: state
                    .map(|s| s.health(&cfg.local.proxy))
                    .unwrap_or(Health::Missing),
                has_service: local.is_some_and(|l| l.status != LocalStatus::Missing),
                service: net_service_cell(local),
                tunnel_local: local,
                remote: net_env_cell(state),
                listen: net_listen_cell(state),
                reach: net_reach_cell(state),
                checked,
            }
        }
        NetChannel::Magpie => {
            let state = h.magpie.as_ref();
            let local = state.map(|s| &s.local);
            let checked = state
                .and_then(|s| s.remote.checked_at.as_deref())
                .unwrap_or("–");
            NetRowSpec {
                health: state
                    .map(|s| s.health(&cfg.local.magpie, &h.alias))
                    .unwrap_or(Health::Missing),
                has_service: local.is_some_and(|l| l.status != LocalStatus::Missing),
                service: net_service_cell(local),
                tunnel_local: local,
                remote: net_magpie_config_cell(state),
                listen: net_magpie_listen_cell(state, &cfg.local.magpie, &h.alias),
                reach: net_magpie_reach_cell(state),
                checked,
            }
        }
    }
}

fn net_channel_health(h: &Host, channel: NetChannel, cfg: &Config) -> Health {
    match channel {
        NetChannel::Proxy => h
            .proxy
            .as_ref()
            .map(|s| s.health(&cfg.local.proxy))
            .unwrap_or(Health::Missing),
        NetChannel::Magpie => h
            .magpie
            .as_ref()
            .map(|s| s.health(&cfg.local.magpie, &h.alias))
            .unwrap_or(Health::Missing),
    }
}

/// Host heading shared by the wide and narrow net layouts. The alias appears
/// once per host block; the two channel cards beneath it carry the prominent
/// `proxy` / `magpie` titles instead of repeating the host name on every row.
fn net_host_heading(h: &Host) -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("▌ ", Tone::Accent));
    l.push(Seg::new(h.label(), Tone::Bold));
    l
}

/// Fixed-width channel cell for the wide net table: bold channel name plus the
/// coloured detailed-health glyph.
fn net_channel_cell(l: &mut StyledLine, channel: NetChannel, health: Health, width: usize) {
    let label = channel.label();
    let glyph = health.glyph();
    let used = label.width() + 1 + glyph.width();
    l.push(Seg::new(label, Tone::Bold));
    l.push(Seg::new(" ", Tone::Plain));
    l.push(Seg::new(glyph, proxy_tone(health)));
    l.push_raw(" ".repeat(width.saturating_sub(used)));
}

/// Wrap detail fields for a narrow channel card, keeping a four-space gutter
/// and separator dots between fields. The first segment starts with two
/// spaces so selection replaces them with the `▸ ` marker without shifting.
fn wrap_net_fields(fields: Vec<Vec<Seg>>, width: usize) -> Vec<StyledLine> {
    const INDENT: &str = "    ";
    const SEP: &str = "  ·  ";
    let mut out = Vec::new();
    let mut cur = StyledLine::new();
    cur.push_raw(INDENT);
    let mut cur_w = INDENT.width();
    for field in fields {
        let fw: usize = field.iter().map(Seg::width).sum();
        let sep_w = if cur_w > INDENT.width() {
            SEP.width()
        } else {
            0
        };
        if cur_w > INDENT.width() && cur_w + sep_w + fw > width {
            out.push(cur);
            cur = StyledLine::new();
            cur.push_raw(INDENT);
            cur_w = INDENT.width();
        }
        if cur_w > INDENT.width() {
            cur.push(Seg::new(SEP, Tone::Faint));
            cur_w += SEP.width();
        }
        for seg in field {
            cur_w += seg.width();
            cur.push(seg);
        }
    }
    if cur_w > INDENT.width() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// Detailed net view with an optional selected channel card. Each visible host
/// has one heading and two cards underneath (proxy then magpie); selection is
/// still indexed over visible host × channel rows.
pub fn build_net_view(
    hosts: &[Host],
    cfg: &Config,
    width: usize,
    selected: Option<usize>,
) -> NetView {
    build_net_view_inner(hosts, cfg, width, selected, true, true)
}

/// Net section for a host workspace: the workspace header already names the
/// host, so the per-host heading is omitted while the local gateway baseline
/// and all channel actions stay intact.
pub fn build_workspace_net(
    h: &Host,
    cfg: &Config,
    width: usize,
    selected: Option<usize>,
) -> NetView {
    build_net_view_inner(std::slice::from_ref(h), cfg, width, selected, false, true)
}

fn build_net_view_inner(
    hosts: &[Host],
    cfg: &Config,
    width: usize,
    selected: Option<usize>,
    show_identity: bool,
    show_local: bool,
) -> NetView {
    let proxy_settings = &cfg.local.proxy;
    let magpie_settings = &cfg.local.magpie;
    let visible: Vec<&Host> = hosts
        .iter()
        .filter(|h| host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    let total_rows = visible.len() * NetChannel::ALL.len();
    let selected = selected.filter(|i| *i < total_rows);
    let mut lines = Vec::new();
    let mut selected_span = None;
    const CHANNEL_W: usize = 10;
    const SERVICE_W: usize = 7;
    const TUNNEL_W: usize = 21;
    const REMOTE_W: usize = 16;
    const LISTEN_W: usize = 16;
    const REACH_W: usize = 19;
    const CHECKED_W: usize = 8;
    const GUTTER: usize = 2;
    let needed = GUTTER
        + CHANNEL_W
        + 1
        + SERVICE_W
        + 1
        + TUNNEL_W
        + 1
        + REMOTE_W
        + 1
        + LISTEN_W
        + 1
        + REACH_W
        + 1
        + CHECKED_W;

    if show_local && !visible.is_empty() {
        lines.push(net_local_gateways_line(cfg));
    }

    if width >= needed && !visible.is_empty() {
        let mut hdr = StyledLine::new();
        hdr.push_raw(" ".repeat(GUTTER));
        let cols = [
            ("CHANNEL", CHANNEL_W),
            ("SERVICE", SERVICE_W),
            ("TUNNEL", TUNNEL_W),
            ("REMOTE", REMOTE_W),
            ("LISTEN", LISTEN_W),
            ("REACH", REACH_W),
            ("CHECKED", CHECKED_W),
        ];
        for (i, (text, w)) in cols.iter().enumerate() {
            if i > 0 {
                hdr.push_raw(" ");
            }
            net_cell(&mut hdr, text, *w, Tone::Accent);
        }
        lines.push(hdr);

        for (vi, h) in visible.iter().enumerate() {
            if vi > 0 {
                lines.push(StyledLine::new());
            }
            if show_identity {
                lines.push(net_host_heading(h));
            }
            for channel in NetChannel::ALL {
                let row_idx = vi * NetChannel::ALL.len() + channel.index();
                let start = lines.len();
                let spec = net_row_spec(h, channel, cfg);
                let mut row = StyledLine::new();
                row.push_raw(" ".repeat(GUTTER));
                net_channel_cell(&mut row, channel, spec.health, CHANNEL_W);
                row.push_raw(" ");
                net_cell(&mut row, &spec.service.0, SERVICE_W, spec.service.1);
                if spec.has_service {
                    row.push_raw(" ");
                    net_tunnel_cell(&mut row, spec.tunnel_local, TUNNEL_W);
                    row.push_raw(" ");
                    net_cell(&mut row, &spec.remote.0, REMOTE_W, spec.remote.1);
                    row.push_raw(" ");
                    net_cell(&mut row, &spec.listen.0, LISTEN_W, spec.listen.1);
                    row.push_raw(" ");
                    net_cell(&mut row, &spec.reach.0, REACH_W, spec.reach.1);
                    row.push_raw(" ");
                    net_cell(&mut row, spec.checked, CHECKED_W, Tone::Dim);
                }
                lines.push(row);
                match channel {
                    NetChannel::Proxy => {
                        if let Some(st) = h.proxy.as_ref() {
                            net_notes(st, proxy_settings, width, &mut lines);
                        }
                    }
                    NetChannel::Magpie => {
                        if let Some(st) = h.magpie.as_ref() {
                            net_magpie_notes(st, magpie_settings, &h.alias, width, &mut lines);
                        }
                    }
                }
                if selected == Some(row_idx) {
                    for line in &mut lines[start..] {
                        if !line.segs.is_empty() {
                            set_highlight(line, true);
                        }
                    }
                    selected_span = Some((start, lines.len()));
                }
            }
        }
    } else if !visible.is_empty() {
        for (vi, h) in visible.iter().enumerate() {
            if vi > 0 {
                lines.push(StyledLine::new());
            }
            if show_identity {
                lines.push(net_host_heading(h));
            }
            for channel in NetChannel::ALL {
                let row_idx = vi * NetChannel::ALL.len() + channel.index();
                let start = lines.len();
                let health = net_channel_health(h, channel, cfg);
                let (svc, svc_tone, pid) = match channel {
                    NetChannel::Proxy => {
                        let local = h.proxy.as_ref().map(|s| &s.local);
                        let (svc, tone) = net_service_cell(local);
                        (svc, tone, local.and_then(|l| l.pid))
                    }
                    NetChannel::Magpie => {
                        let local = h.magpie.as_ref().map(|s| &s.local);
                        let (svc, tone) = net_service_cell(local);
                        (svc, tone, local.and_then(|l| l.pid))
                    }
                };
                let mut title = StyledLine::new();
                title.push_raw("  ");
                title.push(Seg::new(channel.label(), Tone::Bold));
                title.push(Seg::new(" ", Tone::Plain));
                title.push(Seg::new(health.glyph(), proxy_tone(health)));
                title.push(Seg::new("  ", Tone::Plain));
                title.push(Seg::new(svc, svc_tone));
                if let Some(pid) = pid {
                    title.push(Seg::new(format!("  pid {pid}"), Tone::Dim));
                }
                lines.push(title);

                match channel {
                    NetChannel::Proxy => {
                        if let Some(st) = h.proxy.as_ref() {
                            let local = &st.local;
                            if local.status != LocalStatus::Missing || local.parse_error.is_some() {
                                if let Some(f) = &local.forward {
                                    let mut l = StyledLine::new();
                                    l.push_raw("    ");
                                    l.push(Seg::new("tunnel ", Tone::Dim));
                                    l.push(Seg::new(f.port.to_string(), Tone::Bold));
                                    l.push(Seg::new(format!("→{}", f.upstream), Tone::Dim));
                                    lines.push(l);
                                }
                            }
                            if local.status != LocalStatus::Missing
                                && (st.remote.last.is_some() || st.remote.checking)
                            {
                                let (env, env_tone) = net_env_cell(Some(st));
                                let (listen, listen_tone) = net_listen_cell(Some(st));
                                let (reach, reach_tone) = net_reach_cell(Some(st));
                                let mut fields: Vec<Vec<Seg>> = vec![
                                    vec![Seg::new("env ", Tone::Dim), Seg::new(env, env_tone)],
                                    vec![
                                        Seg::new("listen ", Tone::Dim),
                                        Seg::new(listen, listen_tone),
                                    ],
                                    vec![
                                        Seg::new("reach ", Tone::Dim),
                                        Seg::new(reach, reach_tone),
                                    ],
                                ];
                                if let Some(at) = &st.remote.checked_at {
                                    fields.push(vec![
                                        Seg::new("checked ", Tone::Dim),
                                        Seg::new(at.clone(), Tone::Dim),
                                    ]);
                                }
                                lines.extend(wrap_net_fields(fields, width));
                            }
                            net_notes(st, proxy_settings, width, &mut lines);
                        }
                    }
                    NetChannel::Magpie => {
                        if let Some(st) = h.magpie.as_ref() {
                            let local = &st.local;
                            if local.status != LocalStatus::Missing || local.parse_error.is_some() {
                                if let Some(f) = &local.forward {
                                    let mut l = StyledLine::new();
                                    l.push_raw("    ");
                                    l.push(Seg::new("tunnel ", Tone::Dim));
                                    l.push(Seg::new(f.port.to_string(), Tone::Bold));
                                    l.push(Seg::new(format!("→{}", f.upstream), Tone::Dim));
                                    lines.push(l);
                                }
                            }
                            if local.status != LocalStatus::Missing
                                && (st.remote.last.is_some() || st.remote.checking)
                            {
                                let (cfg_cell, cfg_tone) = net_magpie_config_cell(Some(st));
                                let mut fields: Vec<Vec<Seg>> = vec![vec![
                                    Seg::new("remote ", Tone::Dim),
                                    Seg::new(cfg_cell, cfg_tone),
                                ]];
                                if let Some(probe) = &st.remote.last {
                                    if probe.ssh_error.is_none() {
                                        let (prov, prov_tone) = net_magpie_provider_cell(probe);
                                        fields.push(vec![
                                            Seg::new("provider ", Tone::Dim),
                                            Seg::new(prov, prov_tone),
                                        ]);
                                    }
                                }
                                let (listen, listen_tone) =
                                    net_magpie_listen_cell(Some(st), magpie_settings, &h.alias);
                                fields.push(vec![
                                    Seg::new("listen ", Tone::Dim),
                                    Seg::new(listen, listen_tone),
                                ]);
                                let (reach, reach_tone) = net_magpie_reach_cell(Some(st));
                                fields.push(vec![
                                    Seg::new("reach ", Tone::Dim),
                                    Seg::new(reach, reach_tone),
                                ]);
                                if let Some(at) = &st.remote.checked_at {
                                    fields.push(vec![
                                        Seg::new("checked ", Tone::Dim),
                                        Seg::new(at.clone(), Tone::Dim),
                                    ]);
                                }
                                lines.extend(wrap_net_fields(fields, width));
                            }
                            net_magpie_notes(st, magpie_settings, &h.alias, width, &mut lines);
                        }
                    }
                }
                if selected == Some(row_idx) {
                    for line in &mut lines[start..] {
                        if !line.segs.is_empty() {
                            set_highlight(line, true);
                        }
                    }
                    selected_span = Some((start, lines.len()));
                }
            }
        }
    } else if cfg.filter.is_some() || !cfg.exclude.is_empty() {
        let what = match (&cfg.filter, cfg.exclude.is_empty()) {
            (Some(p), _) => format!("no host matches \"{p}\""),
            (None, false) => "every host is excluded".to_string(),
            (None, true) => String::new(),
        };
        if !what.is_empty() {
            lines.push(StyledLine {
                segs: vec![Seg::new(what, Tone::Dim)],
                ..StyledLine::new()
            });
        }
    }
    NetView {
        lines,
        selected: selected_span,
    }
}

// All views share one render entry point; the context is explicit rather than
// hidden in a struct because every caller already has these values.
#[allow(clippy::too_many_arguments)]
pub fn build(
    view: crate::model::View,
    hosts: &[Host],
    cfg: &Config,
    roles: &Roles,
    width: usize,
    sort_free: bool,
    stable: &HashSet<CardKey>,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = match view {
        crate::model::View::All => {
            build_all(hosts, cfg, roles, width, sort_free, stable, total_mib)
        }
        crate::model::View::Gpu => {
            build_gpu(hosts, cfg, roles, width, sort_free, stable, total_mib)
        }
        crate::model::View::Data => build_data(hosts, cfg, roles, width),
        crate::model::View::Free => build_free(hosts, cfg, width, stable, total_mib),
        crate::model::View::Net => build_net(hosts, cfg, width),
        crate::model::View::Agent => crate::agent_ui::build_agent(hosts, cfg, width),
    };
    // A filter that hides everything would otherwise render as an empty
    // screen with no explanation.
    let filtered = cfg.filter.is_some() || !cfg.exclude.is_empty();
    let any_visible = hosts.iter().any(|h| {
        host_visible(h, &cfg.filter, &cfg.exclude)
            && (matches!(view, crate::model::View::Net | crate::model::View::Agent)
                || h.online
                || (h.tried && offline_enabled(cfg)))
    });
    if !matches!(view, crate::model::View::Net | crate::model::View::Agent)
        && filtered
        && !any_visible
    {
        let what = match (&cfg.filter, cfg.exclude.is_empty()) {
            (Some(p), _) => format!("no host matches \"{p}\""),
            (None, false) => "every host is excluded".to_string(),
            (None, true) => String::new(),
        };
        if !what.is_empty() {
            lines.push(StyledLine {
                segs: vec![Seg::new(what, Tone::Dim)],
                ..StyledLine::new()
            });
        }
    }
    lines
}

/// Compact explanation of the two bar colour scales, shown as a second footer
/// line (and after one-shot output) instead of a STATE column on every row.
pub fn color_legend() -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("legend  ", Tone::Dim));
    l.push(Seg::new("util busy", Tone::Dim));
    l.push(Seg::new(" <10%", Tone::Green));
    l.push(Seg::new(" 10-75%", Tone::Yellow));
    l.push(Seg::new(" >75%", Tone::Red));
    l.push(Seg::new("   ·   ", Tone::Faint));
    l.push(Seg::new("vram used", Tone::Dim));
    l.push(Seg::new(" <80%", Tone::Green));
    l.push(Seg::new(" 80-90%", Tone::Yellow));
    l.push(Seg::new(" >90%", Tone::Red));
    l
}

/// Meaning of the detailed `net` statuses (shared by both channels).
pub fn proxy_legend() -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("legend  ", Tone::Dim));
    l.push(Seg::new("✓", Tone::Green));
    l.push(Seg::new(" usable  ", Tone::Dim));
    l.push(Seg::new("!", Tone::Yellow));
    l.push(Seg::new(" warning / partial  ", Tone::Dim));
    l.push(Seg::new("✗", Tone::Red));
    l.push(Seg::new(" failed  ", Tone::Dim));
    l.push(Seg::new("?", Tone::Dim));
    l.push(Seg::new(" unchecked  ", Tone::Dim));
    l.push(Seg::new("off", Tone::Dim));
    l.push(Seg::new(" stopped  ", Tone::Dim));
    l.push(Seg::new("–", Tone::Dim));
    l.push(Seg::new(" no service", Tone::Dim));
    l
}

pub fn to_ansi(line: &StyledLine, color: bool) -> String {
    let mut out = String::new();
    for s in &line.segs {
        if color {
            if let Some(c) = tone_color(s.tone) {
                out.push_str(c);
                out.push_str(&s.text);
                out.push_str("\x1b[0m");
                continue;
            }
            if s.tone == Tone::Bold {
                out.push_str("\x1b[1m");
                out.push_str(&s.text);
                out.push_str("\x1b[0m");
                continue;
            }
        }
        out.push_str(&s.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Config;
    use crate::proxy::{LocalService, LocalStatus, Reach};

    fn text(l: &StyledLine) -> String {
        l.segs.iter().map(|s| s.text.as_str()).collect()
    }

    fn host(alias: &str, free_mib: &[i64]) -> Host {
        let mut h = Host::new(alias.into());
        h.online = true;
        h.tried = true;
        h.gpus = free_mib
            .iter()
            .enumerate()
            .map(|(i, free)| Gpu {
                index: i as i64,
                name: "NVIDIA A100-SXM4-80GB".into(),
                mem_total: 81920,
                mem_used: 81920 - free,
                ..Default::default()
            })
            .collect();
        h
    }

    #[test]
    fn stable_card_marker_is_a_shape_cue_without_moving_columns() {
        let h = host("h", &[40960]);
        let mut line = card_line(&h.gpus[0], 140);
        let before = text(&line);
        set_highlight(&mut line, true);
        let after = text(&line);
        assert!(line.highlight);
        assert!(after.starts_with("▸ "), "{after}");
        assert_eq!(before.width(), after.width(), "{before:?} {after:?}");
        assert_eq!(&before[2..], &after["▸ ".len()..]);
    }

    #[test]
    fn top_proc_line_names_the_container_on_each_card() {
        let mut h = host("h", &[40960, 40960]);
        h.procs = vec![
            crate::model::Proc {
                pid: 101,
                user: "root".into(),
                mem: 30_000,
                cmd: "python".into(),
                gpu: 0,
                container_id: "f8a0d5bc53bd474dc0d68eaf3813e9829396653ec02afb9609a1b21c6e695be2"
                    .into(),
                container: "train-a".into(),
            },
            crate::model::Proc {
                pid: 102,
                user: "root".into(),
                mem: 1_000,
                cmd: "python".into(),
                gpu: 0,
                container_id: "-".into(),
                container: "-".into(),
            },
            crate::model::Proc {
                pid: 103,
                user: "alice".into(),
                mem: 20_000,
                cmd: "serve".into(),
                gpu: 1,
                container_id: "-".into(),
                container: "-".into(),
            },
            crate::model::Proc {
                pid: 104,
                user: "root".into(),
                mem: 4, // Xorg, below the meaningful-share floor
                cmd: "Xorg".into(),
                gpu: 1,
                container_id: "-".into(),
                container: "-".into(),
            },
        ];
        let line0 = top_proc_line(&h, 0, 140).expect("card 0 owner");
        let card0 = text(&line0);
        assert!(card0.contains("container train-a"), "{card0}");
        assert!(
            card0.contains("pid 101") && card0.contains("+1 more"),
            "{card0}"
        );
        // Owner is secondary: body weight, with only the kind word dim.
        assert!(
            line0
                .segs
                .iter()
                .any(|s| s.text == "train-a" && s.tone == Tone::Plain),
            "{line0:?}"
        );
        assert!(
            line0
                .segs
                .iter()
                .any(|s| s.text == "container " && s.tone == Tone::Dim),
            "{line0:?}"
        );
        let card1 = text(&top_proc_line(&h, 1, 140).expect("card 1 owner"));
        assert!(
            card1.contains("user alice") && card1.contains("pid 103"),
            "{card1}"
        );
        assert!(!card1.contains("Xorg"), "{card1}");
        assert!(top_proc_line(&h, 2, 140).is_none());
    }

    #[test]
    fn free_view_ranks_and_filters() {
        let hosts = vec![host("a", &[10240, 40960]), host("b", &[30720])];
        let mut cfg = Config::default();
        let lines = build_free(&hosts, &cfg, 140, &HashSet::new(), 0);
        let rows: Vec<String> = lines.iter().map(text).collect();
        // Row 0 is the summary, row 1 the column header.
        assert!(rows[2].contains("  a ") && rows[2].contains("40G/80G"));
        assert!(rows[3].contains("  b ") && rows[3].contains("30G/80G"));
        assert!(rows[4].contains("  a ") && rows[4].contains("10G/80G"));

        cfg.min_free_mib = 20480;
        let lines = build_free(&hosts, &cfg, 140, &HashSet::new(), 0);
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(rows[0].contains("2 cards on 2 hosts"));
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn free_view_puts_idle_before_busy_with_more_vram() {
        let mut busy = host("busy", &[61440]);
        busy.gpus[0].util = 95;
        let mut idle = host("idle", &[47104]);
        idle.gpus[0].util = 0;

        let cfg = Config::default();
        let lines = build_free(&[busy, idle], &cfg, 140, &HashSet::new(), 0);
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(rows[2].contains("  idle") && rows[2].contains("idle"));
        assert!(rows[3].contains("  busy") && rows[3].contains("busy"));
    }

    #[test]
    fn full_cards_are_not_called_idle_and_rank_below_usable_ones() {
        // Compute-idle but almost no VRAM: must not read as a usable idle card.
        let mut full = host("full", &[4096]);
        full.gpus[0].util = 0;
        let mut roomy = host("roomy", &[40960]);
        roomy.gpus[0].util = 95;

        let cfg = Config::default();
        let lines = build_free(&[full, roomy], &cfg, 140, &HashSet::new(), 0);
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(
            rows[2].contains("  roomy") && rows[2].contains("busy"),
            "{rows:?}"
        );
        assert!(
            rows[3].contains("  full") && rows[3].contains("full"),
            "{rows:?}"
        );
        assert!(!rows[3].contains("idle"), "{rows:?}");

        let mut card = host("x", &[4096]);
        card.gpus[0].util = 0;
        // The all/gpu table keeps its rows word-free; STATE lives only in the
        // free ranking, and colour meaning is explained in the footer legend.
        let line = text(&card_line(&card.gpus[0], 140));
        assert!(!line.contains("full"), "{line}");
        assert!(!line.contains("idle"), "{line}");
    }

    #[test]
    fn fit_many_marks_fit_and_memory_only_hosts() {
        let idle = host("idlehost", &[40960, 40960, 40960, 40960]);
        let mut warm = host("warmhost", &[40960, 40960, 40960, 40960]);
        let mut busy = host("busyhost", &[40960, 40960, 40960, 40960]);
        for g in &mut warm.gpus {
            g.util = 50;
        }
        for g in &mut busy.gpus {
            g.util = 95;
        }

        let cfg = Config {
            need: Some(Need {
                cards: 4,
                free_mib: 20480,
            }),
            ..Default::default()
        };
        let lines = build_free(&[busy, warm, idle], &cfg, 140, &HashSet::new(), 0);
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(rows[0].contains("2 hosts fit"), "{:?}", rows[0]);
        let fit = |name: &str| {
            rows.iter()
                .position(|r| r.contains(name) && r.contains("FIT A100 80G 4×20G"))
                .unwrap_or_else(|| panic!("{name} is FIT"))
        };
        let mem = rows
            .iter()
            .position(|r| {
                r.contains("busyhost") && r.contains("MEM A100 80G 4×20G · 0/4 idle/warm")
            })
            .expect("busy host is memory-only");
        // Warm cards are usable; only saturated cards force MEM.
        assert!(fit("idlehost") < mem);
        assert!(fit("warmhost") < mem);
    }

    #[test]
    fn total_labels_describe_the_split() {
        let two = total_plan(&host("h", &[40960, 40960, 40960]), 81920, None);
        assert_eq!(total_label(&two, 81920), "2×40G");

        let four = total_plan(&host("h", &[20480, 20480, 20480, 20480]), 81920, None);
        assert_eq!(total_label(&four, 81920), "4×20G");

        let mixed = total_plan(&host("h", &[30720, 30720, 20480]), 81920, None);
        assert_eq!(total_label(&mixed, 81920), "30+30+20G");

        // Fractional free VRAM: one decimal, and the parts still add up.
        let frac = total_plan(&host("h", &[50000, 31920]), 81920, None);
        assert_eq!(total_label(&frac, 81920), "48.8+31.2G");
    }

    #[test]
    fn long_host_heading_wraps_instead_of_clipping() {
        let mut h = host(
            "gpu-a",
            &[50000, 50000, 50000, 50000, 30000, 30000, 20000, 20000],
        );
        h.info = Some(crate::model::HostInfo {
            hostname: "node-a-R5350-G6-a-very-long-hostname-extra".into(),
            nproc: 384,
            load: [113.9, 100.0, 90.0],
            ..Default::default()
        });
        h.fs = vec![
            crate::model::Fs {
                mount: "/".into(),
                size: 1_000_000,
                used: 790_000,
                avail: 210_000,
                ..Default::default()
            },
            crate::model::Fs {
                mount: "/codes".into(),
                size: 1_000_000,
                used: 940_000,
                avail: 60_000,
                ..Default::default()
            },
            crate::model::Fs {
                mount: "/data0".into(),
                size: 4_000_000,
                used: 3_760_000,
                avail: 240_000,
                ..Default::default()
            },
        ];
        let cfg = Config {
            need: Some(Need {
                cards: 4,
                free_mib: 20480,
            }),
            ..Default::default()
        };
        let roles = crate::model::Roles::load(std::path::Path::new("/nonexistent"));
        let lines = host_heading(&h, &cfg, &roles, true, 120, 80 * 1024);
        assert!(lines.len() >= 2, "overflowing annotations wrap");
        for l in &lines {
            let w: usize = l.segs.iter().map(Seg::width).sum();
            assert!(w <= 120, "line exceeds width: {} ({:?})", w, text(l));
        }
        let all: String = lines.iter().map(text).collect::<Vec<_>>().join(" ");
        assert!(all.contains("TOTAL 80G"), "{all}");
        assert!(all.contains("SYS"), "{all}");
        assert!(!all.contains("extra"), "long hostname is truncated: {all}");
    }

    #[test]
    fn filter_hides_hosts_and_explains_an_empty_result() {
        let mut cfg = Config {
            filter: Some("idle".into()),
            ..Default::default()
        };
        let hosts = vec![host("idle-a", &[40960]), host("busy-b", &[40960])];
        let rows: Vec<String> = build_free(&hosts, &cfg, 140, &HashSet::new(), 0)
            .iter()
            .map(text)
            .collect();
        assert!(rows.iter().any(|r| r.contains("idle-a")));
        assert!(!rows.iter().any(|r| r.contains("busy-b")));

        cfg.filter = Some("zzz".into());
        let rows: Vec<String> = build(
            crate::model::View::Free,
            &hosts,
            &cfg,
            &crate::model::Roles::load(std::path::Path::new("/nonexistent")),
            140,
            false,
            &HashSet::new(),
            0,
        )
        .iter()
        .map(text)
        .collect();
        assert!(rows.iter().any(|r| r.contains("no host matches \"zzz\"")));
    }

    #[test]
    fn tight_mounts_names_the_fullest_path_per_role() {
        let mut h = host("h", &[40960]);
        h.fs = vec![
            crate::model::Fs {
                mount: "/codes".into(),
                size: 1_000_000,
                used: 940_000,
                avail: 60_000,
                ..Default::default()
            },
            crate::model::Fs {
                mount: "/data0".into(),
                size: 4_000_000,
                used: 2_000_000,
                avail: 2_000_000,
                ..Default::default()
            },
        ];
        let roles = crate::model::Roles::load(std::path::Path::new("/nonexistent"));
        let lines: Vec<String> = paths_lines(&h, &roles, 120).iter().map(text).collect();
        let line = lines.join("\n");
        assert!(line.contains("CODE /codes"), "{line}");
        assert!(line.contains("94%"), "{line}");
        assert!(!line.contains("DATA"), "DATA is only 50% full: {line}");
    }

    #[test]
    fn configured_layout_labels_paths_and_resolves_subpaths() {
        let mut h = host("h", &[40960]);
        h.fs = vec![
            crate::model::Fs {
                mount: "/codes".into(),
                size: 1_000_000,
                used: 940_000,
                avail: 60_000,
                ..Default::default()
            },
            crate::model::Fs {
                mount: "/ssd".into(),
                size: 4_000_000,
                used: 3_000_000,
                avail: 1_000_000,
                ..Default::default()
            },
        ];
        h.layout = Some(crate::local::HostLayout {
            host: "h".into(),
            name: "A100".into(),
            paths: vec![
                ("personal".into(), "/codes".into()),
                ("datasets".into(), "/ssd/train".into()),
                ("gone".into(), "/missing".into()),
            ],
        });
        let roles = crate::model::Roles::load(std::path::Path::new("/nonexistent"));
        let lines: Vec<String> = paths_lines(&h, &roles, 120).iter().map(text).collect();
        let line = lines.join("\n");
        assert!(line.contains("paths  A100"), "{line}");
        assert!(
            line.contains("personal /codes") && line.contains("94%"),
            "{line}"
        );
        assert!(
            line.contains("datasets /ssd/train") && line.contains("75%"),
            "{line}"
        );
        assert!(
            line.contains("gone /missing") && line.contains("not mounted"),
            "{line}"
        );
        // /codes is tight but already covered by the configured layout.
        assert!(!line.contains("CODE /codes"), "{line}");

        let wrapped: Vec<String> = paths_lines(&h, &roles, 50).iter().map(text).collect();
        assert!(wrapped.len() > 1, "paths should wrap: {wrapped:?}");
    }

    #[test]
    fn total_section_shows_fit_and_shortfall() {
        let big = host("big", &[40960, 40960]);
        let small = host("small", &[20480, 20480]);
        let cfg = Config::default();
        let rows: Vec<String> = total_section(&[small, big], &cfg, 81920)
            .iter()
            .map(text)
            .collect();
        assert!(rows[0].contains("TOTAL 80G") && rows[0].contains("1/2 hosts fit"));
        // The fit host sorts first and shows the concrete split.
        assert!(rows[1].starts_with("big") && rows[1].contains("2×40G"));
        assert!(!rows[1].contains("short"));
        assert!(rows[2].starts_with("small") && rows[2].contains("2×20G short 40G"));
    }

    fn proxy_local(alias: &str, status: LocalStatus) -> LocalService {
        use crate::proxy::Forward;
        LocalService {
            status,
            label: format!("local.remote-state.proxy.{alias}"),
            plist: None,
            pid: (status == LocalStatus::Running).then_some(42),
            program: None,
            forward: (status != LocalStatus::Missing).then(|| Forward {
                raw: "127.0.0.1:27894:127.0.0.1:7897".into(),
                bind: "127.0.0.1".into(),
                port: 27894,
                upstream: "127.0.0.1:7897".into(),
            }),
            stdout: None,
            stderr: None,
            parse_error: None,
            last_error: None,
        }
    }

    fn proxy_ok(alias: &str) -> ProxyState {
        use crate::proxy::{Listener, RemoteProbe};
        let mut st = ProxyState::new(proxy_local(alias, LocalStatus::Running));
        st.remote.last = Some(RemoteProbe {
            ssh_error: None,
            env_present: true,
            env_port: Some(27894),
            listeners: vec![Listener {
                port: 27894,
                addr: "127.0.0.1".into(),
            }],
            reach: Reach::Ok {
                code: 204,
                latency_ms: 14,
            },
        });
        st.remote.checked_at = Some("12:00:00".into());
        st
    }

    fn proxy_badge(line: &StyledLine) -> Option<(String, Tone)> {
        let i = line.segs.iter().position(|s| s.text == " · proxy ")?;
        line.segs.get(i + 1).map(|s| (s.text.clone(), s.tone))
    }

    #[test]
    fn compact_proxy_badge_shows_only_normal_or_not() {
        let cfg = Config::default();
        let roles = Roles::load(std::path::Path::new("/nonexistent"));
        let build = |state: Option<ProxyState>| {
            let mut h = host("alpha", &[40960]);
            h.info = Some(crate::model::HostInfo {
                hostname: "alpha.example".into(),
                nproc: 8,
                load: [0.1, 0.0, 0.0],
                ..Default::default()
            });
            h.proxy = state;
            let line = host_heading(&h, &cfg, &roles, false, 200, 0)
                .into_iter()
                .next()
                .unwrap();
            let shown = text(&line);
            assert!(
                shown.find("idle").unwrap() < shown.find("proxy").unwrap(),
                "{shown}"
            );
            assert!(
                shown.find("proxy").unwrap() < shown.find("alpha.example").unwrap(),
                "{shown}"
            );
            proxy_badge(&line).unwrap()
        };

        assert_eq!(build(Some(proxy_ok("alpha"))), ("✓".into(), Tone::Green));
        let mut timeout = proxy_ok("alpha");
        timeout.remote.last.as_mut().unwrap().reach = Reach::Timeout;
        assert_eq!(build(Some(timeout)), ("✗".into(), Tone::Red));
        // A configuration warning is a yellow partial state, not a hard fail.
        let mut exposed = proxy_ok("alpha");
        exposed.remote.last.as_mut().unwrap().listeners[0].addr = "0.0.0.0".into();
        assert_eq!(build(Some(exposed)), ("!".into(), Tone::Yellow));
        assert_eq!(
            build(Some(ProxyState::new(proxy_local(
                "alpha",
                LocalStatus::Running
            )))),
            ("…".into(), Tone::Dim)
        );
        assert_eq!(
            build(Some(ProxyState::new(proxy_local(
                "alpha",
                LocalStatus::Stopped
            )))),
            ("–".into(), Tone::Dim)
        );
        assert_eq!(
            build(Some(ProxyState::new(proxy_local(
                "alpha",
                LocalStatus::Missing
            )))),
            ("–".into(), Tone::Dim)
        );
    }

    #[test]
    fn net_view_treats_stopped_launchagent_with_working_tunnel_as_usable() {
        let cfg = Config::default();
        let mut h = host("old-tunnel", &[40960]);
        let mut st = proxy_ok("old-tunnel");
        st.local.status = LocalStatus::Stopped;
        st.local.pid = None;
        st.local.last_error = Some("remote port forwarding failed for listen port 27894".into());
        assert_eq!(st.health(&cfg.local.proxy), crate::proxy::Health::Ok);
        h.proxy = Some(st);

        let wide: String = build_net(&[h.clone()], &cfg, 140)
            .iter()
            .map(text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            wide.lines().any(|l| l.starts_with("▌ old-tunnel")),
            "{wide}"
        );
        assert!(
            wide.lines().any(|l| {
                l.contains("proxy ✓") && l.contains("stopped") && l.contains("ok 204 14ms")
            }),
            "{wide}"
        );
        assert!(
            wide.contains("! last launch error: remote port forwarding failed"),
            "{wide}"
        );

        let narrow: String = build_net(&[h], &cfg, 60)
            .iter()
            .map(text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(narrow.contains("proxy ✓  stopped"), "{narrow}");
        assert!(narrow.contains("reach ok 204 14ms"), "{narrow}");
        assert!(narrow.contains("checked 12:00:00"), "{narrow}");
    }

    #[test]
    fn net_view_shows_full_diagnostics_and_warnings() {
        use crate::proxy::{Listener, ProxyState};
        let cfg = Config::default();

        let mut ok = host("ok-host", &[40960]);
        ok.proxy = Some(proxy_ok("ok-host"));
        let mut warn = host("warn-host", &[40960]);
        let mut exposed = proxy_ok("warn-host");
        exposed.remote.last.as_mut().unwrap().listeners = vec![Listener {
            port: 27894,
            addr: "0.0.0.0".into(),
        }];
        warn.proxy = Some(exposed);
        let mut fail = host("fail-host", &[40960]);
        let mut timeout = proxy_ok("fail-host");
        timeout.remote.last.as_mut().unwrap().reach = Reach::Timeout;
        fail.proxy = Some(timeout);
        let mut stopped = host("stopped-host", &[40960]);
        stopped.proxy = Some(ProxyState::new(proxy_local(
            "stopped-host",
            LocalStatus::Stopped,
        )));
        let mut none = host("none-host", &[40960]);
        none.proxy = Some(ProxyState::new(proxy_local(
            "none-host",
            LocalStatus::Missing,
        )));

        let hosts = [ok, warn, fail, stopped, none];
        let lines = build_net(&hosts, &cfg, 140);
        let rows: Vec<String> = lines.iter().map(text).collect();
        let joined = rows.join("\n");
        assert!(
            joined.contains("CHANNEL") && joined.contains("SERVICE") && joined.contains("REACH"),
            "{joined}"
        );
        for alias in [
            "ok-host",
            "warn-host",
            "fail-host",
            "stopped-host",
            "none-host",
        ] {
            assert_eq!(
                rows.iter().filter(|l| l.contains(alias)).count(),
                1,
                "{alias} should appear once as its host heading:
{joined}"
            );
        }
        assert!(joined.contains("27894→127.0.0.1:7897"), "{joined}");
        assert!(
            joined.contains("ok 204 14ms") && joined.contains("12:00:00"),
            "{joined}"
        );
        assert!(joined.contains("0.0.0.0:27894"), "{joined}");
        assert!(
            joined.contains("! listener exposed on 0.0.0.0:27894"),
            "{joined}"
        );
        assert!(joined.contains("timeout"), "{joined}");
        assert!(joined.contains("stopped"), "{joined}");
        assert!(joined.contains("none"), "{joined}");

        // Narrow terminals fall back to a readable per-host block.
        let narrow: Vec<String> = build_net(&hosts, &cfg, 60).iter().map(text).collect();
        let narrow = narrow.join("\n");
        assert!(
            narrow.contains("proxy ✓") && narrow.contains("proxy ✗"),
            "{narrow}"
        );
        assert!(narrow.contains("proxy !"), "{narrow}");
        assert!(narrow.contains("proxy off"), "{narrow}");
        assert!(narrow.contains("proxy –"), "{narrow}");
        assert!(narrow.contains("proxy ✓  running  pid 42"), "{narrow}");
        assert!(narrow.contains("tunnel 27894→127.0.0.1:7897"), "{narrow}");
        assert!(narrow.contains("env :27894"), "{narrow}");
        assert!(narrow.contains("listen 127.0.0.1:27894"), "{narrow}");
        assert!(narrow.contains("reach ok 204 14ms"), "{narrow}");
        assert!(narrow.contains("checked 12:00:00"), "{narrow}");
    }

    #[test]
    fn net_filter_does_not_treat_unprobed_hosts_as_hidden() {
        let cfg = Config {
            filter: Some("offline".into()),
            ..Config::default()
        };
        let mut h = Host::new("offline-host".into());
        h.proxy = Some(ProxyState::new(proxy_local(
            "offline-host",
            LocalStatus::Missing,
        )));
        let lines = build(
            crate::model::View::Net,
            &[h],
            &cfg,
            &Roles::load(std::path::Path::new("/nonexistent")),
            140,
            false,
            &HashSet::new(),
            0,
        );
        let joined: String = lines.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("offline-host"), "{joined}");
        assert!(!joined.contains("no host matches"), "{joined}");
    }

    #[test]
    fn net_selection_marks_the_whole_host_block() {
        let cfg = Config::default();
        let mut a = host("alpha", &[40960]);
        let mut st = proxy_ok("alpha");
        st.remote.last.as_mut().unwrap().listeners = vec![crate::proxy::Listener {
            port: 27894,
            addr: "0.0.0.0".into(),
        }];
        a.proxy = Some(st);
        let mut b = host("beta", &[40960]);
        b.proxy = Some(ProxyState::new(proxy_local("beta", LocalStatus::Missing)));

        let view = build_net_view(&[a.clone(), b.clone()], &cfg, 140, Some(0));
        let (start, end) = view.selected.unwrap();
        assert!(end > start + 1, "expected row plus warning note");
        for line in &view.lines[start..end] {
            assert!(line.highlight, "{:?}", text(line));
            assert!(text(line).starts_with("▸ "), "{:?}", text(line));
        }
        assert!(view.lines[0].segs.iter().any(|s| s.text.contains("local")));
        let header = view
            .lines
            .iter()
            .find(|l| l.segs.iter().any(|s| s.text.contains("CHANNEL")))
            .expect("table header");
        assert!(!header.highlight);
        let heading = view
            .lines
            .iter()
            .find(|l| text(l).starts_with("▌ alpha"))
            .expect("host heading");
        assert!(
            !heading.highlight,
            "selection is the channel card, not the host heading"
        );

        let narrow = build_net_view(&[a, b], &cfg, 60, Some(2));
        let (start, end) = narrow.selected.unwrap();
        assert!(end > start);
        for line in &narrow.lines[start..end] {
            assert!(line.highlight, "{:?}", text(line));
            assert!(text(line).starts_with("▸ "), "{:?}", text(line));
        }
    }

    fn magpie_local(alias: &str, status: LocalStatus) -> LocalService {
        use crate::proxy::Forward;
        LocalService {
            status,
            label: format!("local.remote-state.magpie.{alias}"),
            plist: None,
            pid: (status == LocalStatus::Running).then_some(43),
            program: None,
            forward: (status != LocalStatus::Missing).then(|| Forward {
                raw: "127.0.0.1:34250:127.0.0.1:3425".into(),
                bind: "127.0.0.1".into(),
                port: 34250,
                upstream: "127.0.0.1:3425".into(),
            }),
            stdout: None,
            stderr: None,
            parse_error: None,
            last_error: None,
        }
    }

    fn magpie_probe() -> MagpieProbe {
        MagpieProbe {
            ssh_error: None,
            listeners: vec![Listener {
                port: 34250,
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

    fn magpie_ok(alias: &str) -> MagpieState {
        let mut st = MagpieState::new(magpie_local(alias, LocalStatus::Running));
        st.remote.last = Some(magpie_probe());
        st.remote.checked_at = Some("12:00:00".into());
        st
    }

    fn magpie_badge(line: &StyledLine) -> Option<(String, Tone)> {
        let i = line.segs.iter().position(|s| s.text == " · magpie ")?;
        line.segs.get(i + 1).map(|s| (s.text.clone(), s.tone))
    }

    #[test]
    fn compact_magpie_badge_uses_shared_glyph_semantics() {
        let cfg = Config::default();
        let roles = Roles::load(std::path::Path::new("/nonexistent"));
        let build = |state: Option<MagpieState>| {
            let mut h = host("alpha", &[40960]);
            h.info = Some(crate::model::HostInfo {
                hostname: "alpha.example".into(),
                nproc: 8,
                load: [0.1, 0.0, 0.0],
                ..Default::default()
            });
            h.proxy = Some(proxy_ok("alpha"));
            h.magpie = state;
            let line = host_heading(&h, &cfg, &roles, false, 200, 0)
                .into_iter()
                .next()
                .unwrap();
            let shown = text(&line);
            assert!(
                shown.find("proxy").unwrap() < shown.find("magpie").unwrap(),
                "{shown}"
            );
            assert!(
                shown.find("magpie").unwrap() < shown.find("alpha.example").unwrap(),
                "{shown}"
            );
            (magpie_badge(&line).unwrap(), proxy_badge(&line).unwrap())
        };

        let (m, p) = build(Some(magpie_ok("alpha")));
        assert_eq!(m, ("✓".into(), Tone::Green));
        assert_eq!(p, ("✓".into(), Tone::Green));

        // Tunnel reachable but remote Magpie not ready -> yellow partial.
        let mut not_ready = magpie_ok("alpha");
        not_ready.remote.last.as_mut().unwrap().running = false;
        let (m, _) = build(Some(not_ready));
        assert_eq!(m, ("!".into(), Tone::Yellow));

        // Tunnel reach failed -> red.
        let mut failed = magpie_ok("alpha");
        failed.remote.last.as_mut().unwrap().reach = Reach::Timeout;
        let (m, _) = build(Some(failed));
        assert_eq!(m, ("✗".into(), Tone::Red));

        // No installed service -> dim dash.
        let (m, _) = build(Some(MagpieState::new(magpie_local(
            "alpha",
            LocalStatus::Missing,
        ))));
        assert_eq!(m, ("–".into(), Tone::Dim));

        // No magpie state at all -> no badge.
        let mut h = host("alpha", &[40960]);
        h.proxy = Some(proxy_ok("alpha"));
        let line = host_heading(&h, &cfg, &roles, false, 200, 0)
            .into_iter()
            .next()
            .unwrap();
        assert!(magpie_badge(&line).is_none());
    }

    #[test]
    fn net_view_shows_local_gateways_both_channels_and_magpie_readiness() {
        let cfg = Config {
            net_gateways: crate::magpie::LocalGateways {
                checked: true,
                proxy: crate::magpie::LocalGatewayCheck {
                    ok: true,
                    detail: String::new(),
                },
                magpie: crate::magpie::LocalGatewayCheck {
                    ok: true,
                    detail: "0.1.6776".into(),
                },
            },
            ..Config::default()
        };
        let mut h = host("alpha", &[40960]);
        h.proxy = Some(proxy_ok("alpha"));
        h.magpie = Some(magpie_ok("alpha"));

        let wide: Vec<String> = build_net(&[h.clone()], &cfg, 140)
            .iter()
            .map(text)
            .collect();
        let joined = wide.join("\n");
        assert!(
            wide[0].contains("local  proxy 127.0.0.1:7897 ✓")
                && wide[0].contains("magpie 127.0.0.1:3425 ✓ 0.1.6776"),
            "{joined}"
        );
        assert!(
            wide.iter()
                .any(|l| l.contains("CHANNEL") && l.contains("SERVICE") && l.contains("REMOTE")),
            "{joined}"
        );
        assert_eq!(
            wide.iter().filter(|l| l.contains("alpha")).count(),
            1,
            "host name should appear once as the heading:
{joined}"
        );
        assert!(
            wide.iter().any(|l| { l.starts_with("▌ alpha") }),
            "{joined}"
        );
        assert!(
            wide.iter()
                .any(|l| { l.contains("proxy ✓") && l.contains("27894→127.0.0.1:7897") }),
            "{joined}"
        );
        assert!(
            wide.iter().any(|l| {
                l.contains("magpie ✓")
                    && l.contains("34250→127.0.0.1:3425")
                    && l.contains("0.1.6776")
                    && l.contains("ok 200 6ms")
            }),
            "{joined}"
        );

        let narrow: Vec<String> = build_net(&[h.clone()], &cfg, 60).iter().map(text).collect();
        let narrow = narrow.join("\n");
        assert!(narrow.contains("proxy ✓"), "{narrow}");
        assert!(narrow.contains("magpie ✓"), "{narrow}");
        assert!(narrow.contains("tunnel 34250→127.0.0.1:3425"), "{narrow}");
        assert!(narrow.contains("provider mac → tunnel"), "{narrow}");
        assert!(narrow.contains("reach ok 200 6ms"), "{narrow}");

        // Warning case: tunnel reachable, remote Magpie not running.
        let mut partial = magpie_ok("alpha");
        partial.remote.last.as_mut().unwrap().running = false;
        h.magpie = Some(partial);
        let lines: Vec<String> = build_net(&[h.clone()], &cfg, 140)
            .iter()
            .map(text)
            .collect();
        let joined = lines.join("\n");
        assert!(joined.contains("stopped"), "{joined}");
        assert!(
            joined.contains("! remote magpie is not running"),
            "{joined}"
        );

        // Selection row 1 is the magpie row of the first host.
        let view = build_net_view(&[h], &cfg, 140, Some(1));
        let (start, end) = view.selected.unwrap();
        assert!(end > start);
        assert!(view.lines[start].highlight);
        assert!(text(&view.lines[start]).starts_with("▸ "));
        assert!(text(&view.lines[start]).contains("magpie"));
        for line in &view.lines[start..end] {
            assert!(line.highlight);
            assert!(text(line).starts_with("▸ "));
        }
    }
}

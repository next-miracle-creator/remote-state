// Lay out every view once as styled segment lines. The TUI and the plain
// renderer only translate tones to ANSI / ratatui styles, so both stay in
// sync and width handling lives in one place.

use std::collections::HashSet;
use std::time::Duration;

use unicode_width::UnicodeWidthStr;

use crate::cli::Config;
use crate::model::{
    dedup_fs, fit, fit_groups, gpu_avail_mib, gpu_fits, gpu_free_mib, group_fits, group_ready,
    headroom, host_visible, human_kb, mib_g, need_label, pad, pct_of, role_agg, short_dt,
    short_model, size_mib, sorted_gpus, total_plan, Fs, Gpu, Headroom, Host, HpcData, HpcWindow,
    Need, Role, Roles, TotalPlan,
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
}

impl StyledLine {
    pub fn new() -> StyledLine {
        StyledLine {
            segs: Vec::new(),
            highlight: false,
            offline: false,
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
        let max_free = h.gpus.iter().filter_map(gpu_avail_mib).max();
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
                    !g.shared
                        && g.mem_total > 0
                        && gpu_avail_mib(g).unwrap_or(0) >= cfg.min_free_mib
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
            let grace = Duration::from_secs(cfg.interval.saturating_mul(3).clamp(10, 300));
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
    book: bool,
}

fn card_cols(width: usize, book: bool) -> CardCols {
    let wide = width >= 92;
    let bar_w = if width < 78 {
        6
    } else if width < 100 {
        8
    } else {
        10
    };
    let fixed = if wide {
        // indent + GPU cell + model gap + FREE + optional BOOK + two
        // bar/percent groups + TEMP/PWR
        44 + bar_w * 2 + if book { 8 } else { 0 }
    } else {
        50 + bar_w * 2
    };
    CardCols {
        wide,
        compact: width < 70,
        bar_w,
        model_w: width.saturating_sub(fixed).clamp(8, 20),
        book: book && wide,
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
fn card_header(width: usize, book: bool) -> StyledLine {
    let c = card_cols(width, book);
    let mut l = StyledLine::new();
    l.push(Seg::new(format!("  {:<5} ", "GPU"), Tone::Accent));
    l.push(Seg::new(
        format!("{:<w$} ", "MODEL", w = c.model_w),
        Tone::Accent,
    ));
    // Capacity first: FREE (and BOOK where it differs) is the answer to
    // "can this card take my job?", so it sits next to the card identity.
    // Utilization, memory pressure and thermal data follow as context.
    l.push(Seg::new(format!("{:>9}  ", "FREE"), Tone::Accent));
    if c.book {
        l.push(Seg::new(format!("  {:>4}  ", "BOOK"), Tone::Accent));
    }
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
fn card_line(g: &Gpu, width: usize, book: bool) -> StyledLine {
    let c = card_cols(width, book);
    let mem_pct = if g.mem_total > 0 {
        pct_of(g.mem_used.max(0), g.mem_total)
    } else {
        -1
    };
    let free = (g.mem_total - g.mem_used.max(0)).max(0);
    // Narrow rows have no BOOK column, so show usable VRAM directly instead of
    // a hardware-free figure that a reservation may not actually allow.
    let usable_free = gpu_avail_mib(g).unwrap_or(free);

    let mut l = StyledLine::new();
    l.push_raw(format!("  GPU{:<2} ", g.index));
    l.push_raw(pad(&fit(&short_model(&g.name), c.model_w), c.model_w));
    l.push_raw(" ");

    if c.wide {
        // PRIMARY: usable capacity. It is the only bold figure in the row, and
        // it yields that weight to BOOK when a reservation makes the hardware
        // free figure misleading.
        let free_text = if g.mem_total > 0 {
            format!("{}/{}", mib_g(free), mib_g(g.mem_total))
        } else {
            "—".into()
        };
        let shown = gpu_avail_mib(g).filter(|b| *b != free);
        let free_tone = if c.book && shown.is_some() {
            Tone::Plain
        } else {
            Tone::Bold
        };
        l.push(Seg::new(right(&free_text, 9), free_tone));
        l.push_raw("  ");
        if c.book {
            // Same usable figure the fit logic uses: bookable capacity capped
            // by what is physically free. Blank when it equals FREE.
            match shown {
                Some(b) => l.push(Seg::new(
                    format!("  {:>4}  ", gb_label(b)),
                    if b > 0 { Tone::Green } else { Tone::Yellow },
                )),
                None => l.push_raw("        "),
            }
        }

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
        let value = format!("{}/{}", mib_g(usable_free), mib_g(g.mem_total));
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
/// the name at body weight. Bold is reserved for the card's primary capacity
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
fn set_highlight(l: &mut StyledLine, on: bool) {
    l.highlight = on;
    if !on {
        return;
    }
    if l.segs.first().is_some_and(|s| s.text.starts_with("  ")) {
        if let Some(first) = l.segs.first_mut() {
            first.text.drain(..2);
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
    // same figure they rank by: bookable VRAM on a reservation backend,
    // hardware-free VRAM everywhere else.
    let hw_free = (g.mem_total - g.mem_used.max(0)).max(0);
    let free = gpu_avail_mib(g).unwrap_or(hw_free);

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
            let free = gpu_avail_mib(g).unwrap_or(0);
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
                        && gpu_avail_mib(g).unwrap_or(0) >= min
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

/// Detailed reservation analysis for hosts with an `hpc`-style backend.
///
/// The central point: on such a host hardware-free VRAM is not bookable VRAM.
/// A card can look empty while `available_gb` is 0 because somebody already
/// holds a reservation. Every number here comes from the read-only query
/// interface; the suggested `hpc reserve` lines are printed, never executed.
pub fn build_reserve(
    hosts: &[Host],
    cfg: &Config,
    roles: &Roles,
    width: usize,
    stable: &HashSet<CardKey>,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    let mut any_backend = false;
    for h in ordered(hosts, cfg) {
        if !h.online {
            lines.push(offline_line(h, width));
            continue;
        }
        lines.extend(host_heading(h, cfg, roles, false, width, total_mib));
        match &h.hpc {
            Some(hpc) => {
                any_backend = true;
                lines.extend(reserve_body(h, hpc, cfg, width, stable, total_mib));
            }
            None => lines.push(seg_line(
                "  reservation  backend did not answer (hpc missing or the query failed)",
                Tone::Yellow,
            )),
        }
        lines.push(StyledLine::new());
    }
    if !any_backend {
        let configured: Vec<&str> = cfg
            .local
            .reservations
            .iter()
            .map(|r| r.host.as_str())
            .filter(|a| {
                hosts.iter().any(|h| {
                    h.alias.eq_ignore_ascii_case(a) && host_visible(h, &cfg.filter, &cfg.exclude)
                })
            })
            .collect();
        if configured.is_empty() {
            lines.push(seg_line(
                "no visible host has a reservation backend; add a line like\n\
                 `reservation <alias> hpc window=+1h/4h` to ~/.config/remote-state/config",
                Tone::Dim,
            ));
        } else {
            lines.push(seg_line(
                &format!(
                    "no backend data yet for {}; the host is offline or the probe failed \
                     (retry, or add --all to see unreachable hosts)",
                    configured.join(", ")
                ),
                Tone::Yellow,
            ));
        }
    }
    lines
}

/// One future window evaluated for the planning view.
struct WhenEval {
    fits: bool,
    detail: String,
    /// Card index and the MiB this plan would give it. Empty when the window
    /// cannot take the job.
    picked: Vec<(i64, i64)>,
    /// Synthetic cards for this window, so command suggestions can reuse the
    /// reservation-size helpers.
    gpus: Vec<Gpu>,
}

/// Turn one `hpc avail` window into cards whose `bookable_mib` is the legally
/// usable figure: zero below the reservation floor, capped at the ceiling.
/// Utilization is unknown in the future, so it is reported as idle rather than
/// excluding the card.
fn window_gpus(h: &Host, hpc: &HpcData, w: &HpcWindow) -> Vec<Gpu> {
    w.gpus
        .iter()
        .map(|wg| {
            let src = h.gpus.iter().find(|g| g.index == wg.index);
            let avail = (wg.available_gb * 1024).max(0);
            let required = wg.needs_reservation;
            let min = if required {
                hpc.rules.min_for(wg.index) * 1024
            } else {
                0
            };
            let max = if required {
                hpc.rules.max_for(wg.index) * 1024
            } else {
                0
            };
            let legal = if required && min > 0 && avail < min {
                0
            } else if max > 0 {
                avail.min(max)
            } else {
                avail
            };
            Gpu {
                index: wg.index,
                name: src
                    .map(|g| g.name.clone())
                    .unwrap_or_else(|| format!("GPU{}", wg.index)),
                util: 0,
                mem_total: wg.capacity_gb * 1024,
                capacity_mib: wg.capacity_gb * 1024,
                bookable_mib: Some(legal),
                reserved_mib: wg.reserved_peak_gb * 1024,
                reservation_required: required,
                min_reserve_mib: min,
                max_reserve_mib: max,
                ..Default::default()
            }
        })
        .collect()
}

fn eval_when_window(
    h: &Host,
    hpc: &HpcData,
    w: &HpcWindow,
    cfg: &Config,
    total_mib: i64,
) -> WhenEval {
    let gpus = window_gpus(h, hpc, w);
    let mut tmp = Host::new(h.alias.clone());
    tmp.gpus = gpus.clone();

    if let Some(need) = cfg.need {
        let groups = fit_groups(&tmp, &need, None, cfg.same_model);
        let chosen: Vec<(i64, i64)> = groups
            .iter()
            .find(|gr| group_fits(gr, &need, None))
            .map(|gr| {
                gr.cards
                    .iter()
                    .take(need.cards)
                    .map(|g| (g.index, need.free_mib))
                    .collect()
            })
            .unwrap_or_default();
        if chosen.len() >= need.cards {
            let idx: Vec<String> = chosen.iter().map(|(i, _)| format!("GPU{i}")).collect();
            return WhenEval {
                fits: true,
                detail: format!("fits {}", idx.join(" + ")),
                picked: chosen,
                gpus,
            };
        }
        // Explain why: no room at all, room below the floor, or room but the
        // requested size is outside the allowed reservation range.
        let need_gb = (need.free_mib + 1023) / 1024;
        let mut below: Vec<String> = Vec::new();
        let mut outside: Vec<String> = Vec::new();
        let mut enough: Vec<String> = Vec::new();
        for wg in &w.gpus {
            if wg.available_gb <= 0 {
                continue;
            }
            let min = if wg.needs_reservation {
                hpc.rules.min_for(wg.index)
            } else {
                0
            };
            let max = if wg.needs_reservation {
                hpc.rules.max_for(wg.index)
            } else {
                0
            };
            if wg.available_gb * 1024 >= need.free_mib {
                if min > 0 && need_gb < min {
                    outside.push(format!("GPU{} needs ≥{min}G", wg.index));
                } else if max > 0 && need_gb > max {
                    outside.push(format!("GPU{} allows ≤{max}G", wg.index));
                } else {
                    enough.push(format!("GPU{} {}G", wg.index, wg.available_gb));
                }
            } else if min > 0 && wg.available_gb < min {
                below.push(format!(
                    "GPU{} {}G < floor {min}G",
                    wg.index, wg.available_gb
                ));
            }
        }
        let detail = if !outside.is_empty() {
            outside.join(", ")
        } else if !below.is_empty() {
            below.join(", ")
        } else if !enough.is_empty() {
            // Enough cards exist, but not enough of them for a multi-card job.
            format!(
                "only {} legal card{}: {}",
                enough.len(),
                if enough.len() == 1 { "" } else { "s" },
                enough.join(", ")
            )
        } else if let Some(best) = w.gpus.iter().max_by_key(|g| g.available_gb) {
            if best.available_gb > 0 {
                format!(
                    "best GPU{} {}G < {}G",
                    best.index, best.available_gb, need_gb
                )
            } else {
                "window full".to_string()
            }
        } else {
            "window full".to_string()
        };
        return WhenEval {
            fits: false,
            detail,
            picked: Vec::new(),
            gpus,
        };
    }

    if total_mib > 0 {
        let plan = total_plan(&tmp, total_mib, None);
        if plan.available >= total_mib {
            let parts: Vec<String> = plan
                .parts
                .iter()
                .map(|(gpu, mib)| format!("GPU{gpu} {}", mib_g(*mib)))
                .collect();
            return WhenEval {
                fits: true,
                detail: format!("fits total · {}", parts.join(" + ")),
                picked: plan.parts.clone(),
                gpus,
            };
        }
        return WhenEval {
            fits: false,
            detail: format!(
                "pool {} < {}",
                size_mib(plan.available),
                size_mib(total_mib)
            ),
            picked: Vec::new(),
            gpus,
        };
    }

    // No numeric target: the earliest window with any legal card wins.
    let best = gpus
        .iter()
        .filter(|g| g.bookable_mib.unwrap_or(0) > 0)
        .max_by_key(|g| g.bookable_mib.unwrap_or(0));
    match best {
        Some(g) => WhenEval {
            fits: true,
            detail: format!("GPU{} {}", g.index, gb_label(g.bookable_mib.unwrap_or(0))),
            picked: vec![(g.index, g.bookable_mib.unwrap_or(0))],
            gpus,
        },
        None => {
            let raw_room = w.gpus.iter().any(|wg| wg.available_gb > 0);
            WhenEval {
                fits: false,
                detail: if raw_room {
                    "room exists, but only below a reservation floor".into()
                } else {
                    "window full".into()
                },
                picked: Vec::new(),
                gpus,
            }
        }
    }
}

/// Copy-ready booking line for a fitting window. Only required cards get a
/// reservation; cards that need none are reported as direct targets.
fn when_command(
    hpc: &HpcData,
    label: &str,
    eval: &WhenEval,
    cfg: &Config,
    total_mib: i64,
) -> Option<(String, bool)> {
    let (start, dur) = label.split_once('/').unwrap_or(("+1h", "4h"));
    let g = |idx: i64| eval.gpus.iter().find(|g| g.index == idx);
    let mut direct: Vec<String> = Vec::new();
    let mut gpus: Vec<String> = Vec::new();
    let mut mems: Vec<String> = Vec::new();
    for &(idx, mib) in &eval.picked {
        let Some(card) = g(idx) else { continue };
        if !card.reservation_required {
            direct.push(format!("GPU{idx}"));
            continue;
        }
        let mem = if total_mib > 0 {
            let lo = (card.min_reserve_mib / 1024).max(1);
            let hi = if card.max_reserve_mib > 0 {
                (card.max_reserve_mib / 1024).max(1)
            } else {
                (card.capacity_mib / 1024).max(1)
            };
            let want = ((mib + 1023) / 1024).max(lo);
            want.min(hi)
                .min((card.bookable_mib.unwrap_or(0) / 1024).max(0))
        } else {
            suggested_mem_gb(card, cfg.need.map(|n| n.free_mib))
        };
        if mem <= 0 {
            return None;
        }
        gpus.push(idx.to_string());
        mems.push(mem.to_string());
    }
    if gpus.is_empty() {
        if direct.is_empty() {
            return None;
        }
        return Some((
            format!(
                "no reservation needed: run directly on {}",
                direct.join(",")
            ),
            false,
        ));
    }
    let mem = if mems.iter().all(|m| m == &mems[0]) {
        mems[0].clone()
    } else {
        mems.join(",")
    };
    let mut cmd = format!(
        "hpc reserve --gpu {} --mem {} --start {} --duration {} --reason '<why>'",
        gpus.join(","),
        mem,
        start,
        dur
    );
    if hpc.rules.max_gpus_without_auth > 0 && gpus.len() as i64 > hpc.rules.max_gpus_without_auth {
        cmd.push_str(" --auth-code <CODE>");
    }
    let mut text = cmd;
    if !direct.is_empty() {
        text.push_str(&format!("  (also direct: {})", direct.join(",")));
    }
    Some((text, true))
}

fn when_label(labels: &[String], i: usize) -> String {
    labels
        .get(i)
        .cloned()
        .unwrap_or_else(|| format!("#{}", i + 1))
}

fn when_body(
    h: &Host,
    hpc: &HpcData,
    cfg: &Config,
    width: usize,
    total_mib: i64,
    labels: &[String],
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    let windows = &hpc.windows;
    let evals: Vec<WhenEval> = windows
        .iter()
        .map(|w| eval_when_window(h, hpc, w, cfg, total_mib))
        .collect();
    let earliest = evals.iter().position(|e| e.fits);

    let target = if let Some(need) = cfg.need {
        format!(" · need {}", need_label(&need))
    } else if total_mib > 0 {
        format!(" · total {}", size_mib(total_mib))
    } else {
        String::new()
    };
    let span = if windows.is_empty() {
        String::new()
    } else {
        format!(
            "{}…{}",
            when_label(labels, 0),
            when_label(labels, windows.len() - 1)
        )
    };
    lines.push(seg_line(
        &format!(
            "  when  {} window{} {}{}",
            windows.len(),
            if windows.len() == 1 { "" } else { "s" },
            span,
            target
        ),
        Tone::Dim,
    ));

    match earliest {
        Some(i) => {
            let w = &windows[i];
            let mut l = StyledLine::new();
            l.push(Seg::new("  earliest  ", Tone::Dim));
            l.push(Seg::new(
                format!(
                    "{} · {} → {}",
                    when_label(labels, i),
                    short_dt(&w.start),
                    short_dt(&w.end)
                ),
                Tone::Green,
            ));
            l.push(Seg::new(format!(" · {}", evals[i].detail), Tone::Green));
            lines.push(l);
            if let Some((cmd, is_cmd)) =
                when_command(hpc, &when_label(labels, i), &evals[i], cfg, total_mib)
            {
                let prefix = if is_cmd {
                    "  booking   "
                } else {
                    "  direct    "
                };
                lines.extend(wrap_note(prefix, "            ", &cmd, width, Tone::Plain));
                if is_cmd {
                    lines.push(seg_line(
                        "  note      printed only; remote commands are never executed",
                        Tone::Dim,
                    ));
                }
            }
        }
        None => {
            let best = evals.iter().enumerate().max_by_key(|(_, e)| {
                e.gpus
                    .iter()
                    .filter_map(|g| g.bookable_mib)
                    .max()
                    .unwrap_or(0)
            });
            let mut l = StyledLine::new();
            l.push(Seg::new("  earliest  ", Tone::Dim));
            l.push(Seg::new(
                format!("none within the horizon ({} windows)", windows.len()),
                Tone::Yellow,
            ));
            if let Some((i, _)) = best {
                let avail = windows[i]
                    .gpus
                    .iter()
                    .map(|g| g.available_gb)
                    .max()
                    .unwrap_or(0);
                l.push(Seg::new(
                    format!(
                        " · best {} has {}G free on GPU{}",
                        when_label(labels, i),
                        avail,
                        windows[i]
                            .gpus
                            .iter()
                            .max_by_key(|g| g.available_gb)
                            .map(|g| g.index)
                            .unwrap_or(-1)
                    ),
                    Tone::Dim,
                ));
            }
            lines.push(l);
        }
    }

    // Per-window table. The `*` marks the earliest fitting window. Column
    // widths follow the actual labels so a dense --step does not merge them.
    let idx_w = usize::max(2, windows.len().to_string().len()) + 2;
    let label_w = labels
        .iter()
        .take(windows.len())
        .map(|l| l.width())
        .max()
        .unwrap_or(6)
        .clamp(6, 14)
        + 2;
    let span_w = windows
        .iter()
        .map(|w| short_dt(&w.start).width() + 3 + short_dt(&w.end).width())
        .max()
        .unwrap_or(22)
        .clamp(16, 30)
        + 2;
    lines.push(seg_line(
        &format!(
            "  {:<idx_w$}{:<label_w$}{:<span_w$}{}",
            "#", "window", "start → end", "result"
        ),
        Tone::Dim,
    ));
    for (i, (w, e)) in windows.iter().zip(evals.iter()).enumerate() {
        let mut l = StyledLine::new();
        l.highlight = earliest == Some(i);
        let mark = if earliest == Some(i) { "*" } else { "" };
        l.push_raw(format!("  {:<idx_w$}", format!("{}{mark}", i + 1)));
        l.push_raw(format!("{:<label_w$}", when_label(labels, i)));
        let span = format!("{} → {}", short_dt(&w.start), short_dt(&w.end));
        l.push_raw(format!("{:<span_w$}", fit(&span, span_w)));
        let used = 2 + idx_w + label_w + span_w;
        let tail_w = width.saturating_sub(used).max(12);
        l.push(Seg::new(
            fit(&e.detail, tail_w),
            if e.fits { Tone::Green } else { Tone::Plain },
        ));
        lines.push(l);
    }
    lines
}

/// Multi-window planning view: one block per reservation backend, listing every
/// queried window, the earliest that can take the job, and a booking command.
pub fn build_when(
    hosts: &[Host],
    cfg: &Config,
    roles: &Roles,
    width: usize,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    let labels = cfg.when_windows();
    let mut any_backend = false;
    for h in ordered(hosts, cfg) {
        if !h.online {
            lines.push(offline_line(h, width));
            continue;
        }
        lines.extend(host_heading(h, cfg, roles, false, width, total_mib));
        match &h.hpc {
            Some(hpc) if !hpc.windows.is_empty() => {
                any_backend = true;
                lines.extend(when_body(h, hpc, cfg, width, total_mib, &labels));
            }
            Some(_) => {
                any_backend = true;
                lines.push(seg_line(
                    "  when  backend returned no future windows (the avail query failed or is unsupported)",
                    Tone::Yellow,
                ));
            }
            None => lines.push(seg_line(
                "  when  reservation backend did not answer (hpc missing or the query failed)",
                Tone::Yellow,
            )),
        }
        lines.push(StyledLine::new());
    }
    if !any_backend {
        let configured: Vec<&str> = cfg
            .local
            .reservations
            .iter()
            .map(|r| r.host.as_str())
            .filter(|a| {
                hosts.iter().any(|h| {
                    h.alias.eq_ignore_ascii_case(a) && host_visible(h, &cfg.filter, &cfg.exclude)
                })
            })
            .collect();
        if configured.is_empty() {
            lines.push(seg_line(
                "no visible host has a reservation backend; add a line like\n\
                 `reservation <alias> hpc` to ~/.config/remote-state/config",
                Tone::Dim,
            ));
        } else {
            lines.push(seg_line(
                &format!(
                    "no backend data yet for {}; the host is offline or the probe failed \
                     (retry, or add --all to see unreachable hosts)",
                    configured.join(", ")
                ),
                Tone::Yellow,
            ));
        }
    }
    lines
}

fn seg_line(text: &str, tone: Tone) -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new(text, tone));
    l
}

/// Greedy word wrap with a fixed prefix on the first line and an indented
/// continuation prefix.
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

fn gb_label(mib: i64) -> String {
    mib_g(mib)
}

fn reserve_body(
    h: &Host,
    hpc: &HpcData,
    cfg: &Config,
    width: usize,
    stable: &HashSet<CardKey>,
    total_mib: i64,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();

    // 1. Identity and the exact analysis window.
    let mut id = StyledLine::new();
    id.push(Seg::new("  reservation  ", Tone::Dim));
    id.push(Seg::new(
        format!("user {}", if hpc.user.is_empty() { "?" } else { &hpc.user }),
        Tone::Plain,
    ));
    match hpc.window_label() {
        Some(w) => id.push(Seg::new(format!("  ·  window {w}"), Tone::Plain)),
        None => id.push(Seg::new(
            "  ·  no window configured (whole-horizon worst case)",
            Tone::Yellow,
        )),
    }
    lines.push(id);
    if hpc.window.is_none() {
        lines.extend(wrap_note(
            "      ",
            "      ",
            "Set `reservation <alias> hpc window=+1h/4h` in the local config to analyze a \
             specific future window. hpc info's available_gb is the worst case over the \
             entire future and says nothing about when the card is free.",
            width,
            Tone::Dim,
        ));
    }

    // 2. Rules. These decide whether a reservation request is even legal.
    let r = &hpc.rules;
    let mut rules: Vec<String> = Vec::new();
    if !r.required.is_empty() {
        rules.push(format!(
            "reservation required on GPU {}",
            r.required_label()
        ));
    }
    if !r.no_reservation.is_empty() {
        let no: Vec<String> = r.no_reservation.iter().map(|g| g.to_string()).collect();
        rules.push(format!("no reservation needed on GPU {}", no.join(",")));
    }
    if r.max_gpus_without_auth > 0 {
        rules.push(format!(
            "≤{} GPU{} without an auth code",
            r.max_gpus_without_auth,
            if r.max_gpus_without_auth == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    if let Some((cards, gb)) = r.min_mem.first() {
        rules.push(format!(
            "min {}G per reservation on GPU {}",
            gb,
            crate::model::ranges_label(cards)
        ));
    }
    if let Some((cards, gb)) = r.max_mem.first() {
        rules.push(format!(
            "max {}G per reservation on GPU {}",
            gb,
            crate::model::ranges_label(cards)
        ));
    }
    if r.low_util_pct > 0 {
        rules.push(format!(
            "below {}% util for {}m may be reclaimed",
            r.low_util_pct, r.low_util_window_min
        ));
    }
    if r.grace_minutes > 0 {
        rules.push(format!("{}m grace after a booking ends", r.grace_minutes));
    }
    if !rules.is_empty() {
        lines.extend(wrap_note(
            "  rules  ",
            "         ",
            &rules.join(" · "),
            width,
            Tone::Plain,
        ));
    }

    // 3. Card table: live hardware figures next to bookable capacity.
    let idx_w = 4;
    let model_w = 14.min(width.saturating_sub(56)).max(8);
    let mut hdr = StyledLine::new();
    hdr.push(Seg::new(
        format!("  {:<idx_w$}{:<model_w$}  ", "GPU", "MODEL"),
        Tone::Accent,
    ));
    hdr.push(Seg::new(
        format!("{:<24} {:<24} ", "NOW (hardware)", "BOOKABLE (window)"),
        Tone::Accent,
    ));
    hdr.push(Seg::new("STATUS", Tone::Accent));
    lines.push(hdr);

    let mine_on = |gpu: i64| -> Option<&crate::model::HpcReservation> {
        hpc.mine()
            .find(|b| b.gpu == gpu && (b.state == "active" || b.state == "upcoming"))
    };

    for g in sorted_gpus(&h.gpus, true) {
        if g.shared {
            continue;
        }
        let mut l = StyledLine::new();
        set_highlight(&mut l, stable.contains(&(h.alias.clone(), g.index)));
        l.push_raw(format!("  {:<idx_w$}", format!("{}", g.index)));
        l.push_raw(format!(
            "{:<model_w$}  ",
            fit(&short_model(&g.name), model_w)
        ));

        // Prefer the backend's live figures; hpc status/info sample the same
        // hardware and are the source the daemon itself reasons from.
        let live = hpc.gpus.iter().find(|x| x.index == g.index);
        let now = if let Some(n) = live {
            let util = if g.util >= 0 {
                format!("{}%", g.util)
            } else {
                "—".into()
            };
            format!(
                "{} used {} free {:>4}",
                mib_g(n.used_mem_mib),
                mib_g(n.free_mem_mib),
                util
            )
        } else if g.mem_total > 0 {
            let free = (g.mem_total - g.mem_used.max(0)).max(0);
            let util = if g.util >= 0 {
                format!("{}%", g.util)
            } else {
                "—".into()
            };
            format!("{} free {:>4}", mib_g(free), util)
        } else {
            "—".to_string()
        };
        l.push(Seg::new(pad(&fit(&now, 24), 24), Tone::Plain));
        l.push_raw(" ");

        let bookable = match g.bookable_mib {
            Some(b) if g.capacity_mib > 0 => format!(
                "{} / {}{}",
                gb_label(b),
                gb_label(g.capacity_mib),
                if g.reserved_mib > 0 {
                    format!(" res {}", gb_label(g.reserved_mib))
                } else {
                    String::new()
                }
            ),
            Some(b) => gb_label(b),
            None => "—".into(),
        };
        l.push(Seg::new(pad(&fit(&bookable, 24), 24), Tone::Plain));
        l.push_raw(" ");

        let (status, tone) = if let Some(b) = mine_on(g.index) {
            (
                format!(
                    "mine {} until {}",
                    format_args!("{}G", b.memory_gb),
                    short_dt(&b.end)
                ),
                Tone::Green,
            )
        } else if !g.reservation_required {
            ("no reservation needed".to_string(), Tone::Green)
        } else if g.bookable_mib.unwrap_or(0) <= 0 {
            ("window full".to_string(), Tone::Red)
        } else if g.min_reserve_mib > g.bookable_mib.unwrap_or(0) {
            // Room remains, but less than this card's reservation floor, so no
            // legal booking can use it in this window.
            (
                format!("no legal slot (floor {})", gb_label(g.min_reserve_mib)),
                Tone::Yellow,
            )
        } else {
            (
                format!(
                    "bookable{}",
                    if g.min_reserve_mib > 0 {
                        format!(" (min {})", gb_label(g.min_reserve_mib))
                    } else {
                        String::new()
                    }
                ),
                Tone::Yellow,
            )
        };
        l.push(Seg::new(status, tone));
        lines.push(l);

        if cfg.top {
            if let Some(t) = reserve_top_line(h, hpc, g.index, width) {
                lines.push(t);
            }
        }
    }

    // 4. Bookings that explain the bookable figures.
    let active: Vec<&crate::model::HpcReservation> = hpc.active_bookings().collect();
    if !active.is_empty() {
        let mine: Vec<&&crate::model::HpcReservation> =
            active.iter().filter(|b| b.user == hpc.user).collect();
        if !mine.is_empty() {
            lines.push(seg_line("  my bookings", Tone::Dim));
            for b in mine {
                lines.push(booking_line(b, width, Tone::Green, true));
            }
        }
        let others: Vec<&&crate::model::HpcReservation> =
            active.iter().filter(|b| b.user != hpc.user).collect();
        if !others.is_empty() {
            lines.push(seg_line("  other bookings", Tone::Dim));
            for b in others {
                lines.push(booking_line(b, width, Tone::Plain, false));
            }
        }
    }

    // 6. Analysis: what can this host actually take, and what would I run?
    let mut analysis: Vec<String> = Vec::new();
    let usable: Vec<&Gpu> = h
        .gpus
        .iter()
        .filter(|g| {
            let b = g.bookable_mib.unwrap_or(0);
            b > 0 && !(g.reservation_required && g.min_reserve_mib > b)
        })
        .collect();
    if usable.is_empty() {
        analysis.push("no card has a legal reservation slot in this window".into());
    } else {
        let names: Vec<String> = usable
            .iter()
            .map(|g| format!("GPU{} {}", g.index, gb_label(g.bookable_mib.unwrap_or(0))))
            .collect();
        analysis.push(format!("bookable: {}", names.join(" · ")));
    }

    if let Some(need) = cfg.need {
        let groups = fit_groups(h, &need, cfg.max_util, cfg.same_model);
        let fitted: Vec<&Gpu> = groups
            .iter()
            .find(|gr| group_fits(gr, &need, cfg.max_util))
            .map(|gr| gr.cards.clone())
            .unwrap_or_default();
        if fitted.len() >= need.cards {
            analysis.push(format!(
                "{} fits on GPU {}",
                need_label(&need),
                fitted
                    .iter()
                    .take(need.cards)
                    .map(|g| g.index.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        } else {
            // Distinguish "no room" from "room, but the allowed reservation
            // size blocks it" — a common reservation-backend surprise.
            let blocked: Vec<&Gpu> = h
                .gpus
                .iter()
                .filter(|g| {
                    g.reservation_required
                        && g.bookable_mib.unwrap_or(0) >= need.free_mib
                        && ((g.min_reserve_mib > 0 && need.free_mib < g.min_reserve_mib)
                            || (g.max_reserve_mib > 0 && need.free_mib > g.max_reserve_mib))
                })
                .collect();
            if !blocked.is_empty() {
                let mins: Vec<String> = blocked
                    .iter()
                    .map(|g| {
                        if g.min_reserve_mib > 0 {
                            format!("GPU{} min {}", g.index, gb_label(g.min_reserve_mib))
                        } else {
                            format!("GPU{} max {}", g.index, gb_label(g.max_reserve_mib))
                        }
                    })
                    .collect();
                analysis.push(format!(
                    "{} does not fit as a reservation size: {}",
                    need_label(&need),
                    mins.join(" · ")
                ));
            } else {
                analysis.push(format!(
                    "{} does not fit in this window; best card has {} bookable",
                    need_label(&need),
                    gb_label(
                        h.gpus
                            .iter()
                            .filter_map(|g| g.bookable_mib)
                            .max()
                            .unwrap_or(0)
                    )
                ));
            }
        }
        let chosen: Vec<&Gpu> = fitted.iter().take(need.cards).copied().collect();
        if chosen.len() == need.cards && chosen.iter().all(|g| !g.reservation_required) {
            let gpus: Vec<String> = chosen.iter().map(|g| format!("GPU{}", g.index)).collect();
            analysis.push(format!(
                "no reservation needed for {}: run directly on {}",
                need_label(&need),
                gpus.join(",")
            ));
        } else if let Some(cmd) = reserve_command(h, hpc, cfg, &need) {
            analysis.push(format!("suggested (read-only; not executed): {cmd}"));
        }
    } else {
        if let Some(g) = sorted_gpus(&h.gpus, true)
            .into_iter()
            .find(|g| g.reservation_required && g.bookable_mib.unwrap_or(0) > 0)
        {
            let mem = suggested_mem_gb(g, None);
            if mem > 0 {
                let window = command_window(hpc);
                let cmd = format!(
                    "hpc reserve --gpu {} --mem {} --start {} --duration {} --reason '<why>'",
                    g.index, mem, window.0, window.1
                );
                analysis.push(format!("suggested (read-only; not executed): {cmd}"));
            }
        }
    }

    if total_mib > 0 {
        let plan = total_plan(h, total_mib, cfg.max_util);
        let parts: Vec<String> = plan
            .parts
            .iter()
            .map(|(gpu, mib)| format!("GPU{gpu} {}", gb_label(*mib)))
            .collect();
        if plan.available >= total_mib {
            analysis.push(format!(
                "total {} fits: {}",
                size_mib(total_mib),
                parts.join(" + ")
            ));
        } else {
            analysis.push(format!(
                "total {} short {}: bookable pool {}",
                size_mib(total_mib),
                size_mib(total_mib - plan.available),
                size_mib(plan.available)
            ));
        }
    }

    for a in analysis {
        lines.extend(wrap_note(
            "  analysis  ",
            "            ",
            &a,
            width,
            Tone::Plain,
        ));
    }
    lines.extend(wrap_note(
        "  next  ",
        "        ",
        &format!(
            "booking grants permission, not a process. After booking, run your job with \
             --gpus device=<index>. Re-check any time with `hpc avail --start {} \
             --duration {}`.",
            command_window(hpc).0,
            command_window(hpc).1
        ),
        width,
        Tone::Dim,
    ));
    lines
}

fn booking_line(
    b: &crate::model::HpcReservation,
    width: usize,
    tone: Tone,
    mine: bool,
) -> StyledLine {
    let mut l = StyledLine::new();
    l.push_raw(if mine { "    * " } else { "      " });
    let head = format!(
        "GPU{} {} {}→{} {}",
        b.gpu,
        format_args!("{}G", b.memory_gb),
        short_dt(&b.start),
        short_dt(&b.end),
        b.state
    );
    l.push(Seg::new(head, tone));
    l.push(Seg::new(format!("  {}  ", b.user), Tone::Dim));
    let used: usize = l.segs.iter().map(Seg::width).sum();
    l.push(Seg::new(
        fit(&b.reason, width.saturating_sub(used).max(8)),
        Tone::Dim,
    ));
    l
}

fn reserve_top_line(h: &Host, hpc: &HpcData, gpu: i64, width: usize) -> Option<StyledLine> {
    if let Some(mut l) = top_proc_line(h, gpu, width) {
        l.segs[0].text = format!("  GPU{:<2} top ", gpu);
        return Some(l);
    }
    // `hpc status` also knows about processes that are not NVIDIA compute apps
    // (or when --top did not ask nvidia-smi for the process list at all).
    let p = hpc
        .processes
        .iter()
        .filter(|p| p.gpu == gpu && p.mem_mib >= 256)
        .max_by_key(|p| p.mem_mib)?;
    let mut l = StyledLine::new();
    l.push(Seg::new(format!("  GPU{:<2} top ", gpu), Tone::Dim));
    l.push(Seg::new(format!("{} ", mib_g(p.mem_mib)), Tone::Plain));
    let owner = if !p.container.is_empty() {
        format!("container {}", p.container)
    } else if !p.user.is_empty() {
        format!("user {}", p.user)
    } else {
        "?".into()
    };
    push_owner(&mut l, &owner);
    let name = p.name.rsplit('/').next().unwrap_or(&p.name);
    let tail = format!("  ·  pid {}  ·  {}", p.pid, name);
    let used: usize = l.segs.iter().map(Seg::width).sum();
    l.push(Seg::new(fit(&tail, width.saturating_sub(used)), Tone::Dim));
    Some(l)
}

/// Reservation size to suggest: the card's floor when the job size is
/// unknown, otherwise the job size clamped into the legal range.
fn suggested_mem_gb(g: &Gpu, need_mib: Option<i64>) -> i64 {
    let cap = (g.capacity_mib / 1024).max(1);
    let avail = (g.bookable_mib.unwrap_or(0) / 1024).max(0);
    let lo = (g.min_reserve_mib / 1024).max(1);
    let hi = if g.max_reserve_mib > 0 {
        (g.max_reserve_mib / 1024).max(1)
    } else {
        cap
    };
    let want = match need_mib {
        Some(m) => ((m + 1023) / 1024).max(1),
        // No stated job size: suggest a modest 40G slot (or the card size /
        // floor when smaller or larger), never the whole card by default.
        None => lo.max(40.min(cap)),
    };
    let mem = want.clamp(lo, hi).min(cap);
    if mem > avail {
        return 0;
    }
    mem
}

/// `(+1h, 4h)` from the configured window, or a clearly editable default.
fn command_window(hpc: &HpcData) -> (String, String) {
    match hpc.window.as_deref().and_then(|w| w.split_once('/')) {
        Some((start, dur)) => (start.to_string(), dur.to_string()),
        None => ("+1h".into(), "4h".into()),
    }
}

fn reserve_command(h: &Host, hpc: &HpcData, cfg: &Config, need: &Need) -> Option<String> {
    let max_util = cfg.max_util;
    let groups = fit_groups(h, need, max_util, cfg.same_model);
    let cards: Vec<&Gpu> = groups
        .iter()
        .find(|gr| group_fits(gr, need, max_util))
        .map(|gr| gr.cards.iter().copied().take(need.cards).collect())
        .unwrap_or_default();
    if cards.len() < need.cards {
        return None;
    }
    // A card usable without a booking needs no command; only the required
    // cards are worth reserving.
    let cards: Vec<&Gpu> = cards
        .into_iter()
        .filter(|g| g.reservation_required)
        .collect();
    if cards.is_empty() {
        return None;
    }
    let mut gpus: Vec<String> = Vec::new();
    let mut mems: Vec<String> = Vec::new();
    for g in &cards {
        let mem = suggested_mem_gb(g, Some(need.free_mib));
        if mem <= 0 {
            return None;
        }
        gpus.push(g.index.to_string());
        mems.push(mem.to_string());
    }
    let (start, dur) = command_window(hpc);
    let mem = if mems.iter().all(|m| m == &mems[0]) {
        mems[0].clone()
    } else {
        mems.join(",")
    };
    let mut cmd = format!(
        "hpc reserve --gpu {} --mem {} --start {} --duration {} --reason '<why>'",
        gpus.join(","),
        mem,
        start,
        dur
    );
    let n = cards.len() as i64;
    if hpc.rules.max_gpus_without_auth > 0 && n > hpc.rules.max_gpus_without_auth {
        cmd.push_str(" --auth-code <CODE>");
    }
    Some(cmd)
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
        let show_book = h.gpus.iter().any(|g| gpu_avail_mib(g) != gpu_free_mib(g));
        if card_cols(width, show_book).wide {
            lines.push(card_header(width, show_book));
        }
        for g in sorted_gpus(&h.gpus, sort_free) {
            let mut l = card_line(g, width, show_book);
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
        let show_book = h.gpus.iter().any(|g| gpu_avail_mib(g) != gpu_free_mib(g));
        if card_cols(width, show_book).wide {
            lines.push(card_header(width, show_book));
        }
        for g in sorted_gpus(&h.gpus, sort_free) {
            let mut l = card_line(g, width, show_book);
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
        crate::model::View::Reserve => build_reserve(hosts, cfg, roles, width, stable, total_mib),
        crate::model::View::When => build_when(hosts, cfg, roles, width, total_mib),
    };
    // A filter that hides everything would otherwise render as an empty
    // screen with no explanation.
    let filtered = cfg.filter.is_some() || !cfg.exclude.is_empty();
    let any_visible = hosts.iter().any(|h| {
        host_visible(h, &cfg.filter, &cfg.exclude)
            && (h.online || (h.tried && offline_enabled(cfg)))
    });
    if filtered && !any_visible {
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
        let mut line = card_line(&h.gpus[0], 140, false);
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
    fn reserve_view_shows_bookable_memory_rules_and_booking() {
        use crate::model::{HpcData, HpcGpu, HpcReservation, HpcRules, Need};

        let mut h = host("gpu-a", &[81920, 40960]);
        h.gpus[0].bookable_mib = Some(80 * 1024);
        h.gpus[0].bookable_now_mib = Some(80 * 1024);
        h.gpus[0].capacity_mib = 80 * 1024;
        h.gpus[1].bookable_mib = Some(0);
        h.gpus[1].bookable_now_mib = Some(24 * 1024);
        h.gpus[1].capacity_mib = 80 * 1024;
        h.gpus[1].reserved_mib = 80 * 1024;
        h.gpus[1].reservation_required = true;
        h.gpus[1].min_reserve_mib = 40 * 1024;
        h.hpc = Some(HpcData {
            user: "alice".into(),
            rules: HpcRules {
                required: vec![1],
                no_reservation: vec![0],
                max_gpus_without_auth: 2,
                min_mem: vec![(vec![1], 40)],
                ..Default::default()
            },
            gpus: vec![
                HpcGpu {
                    index: 0,
                    capacity_gb: 80,
                    available_gb: 80,
                    free_mem_mib: 81920,
                    ..Default::default()
                },
                HpcGpu {
                    index: 1,
                    capacity_gb: 80,
                    available_gb: 24,
                    reserved_peak_gb: 80,
                    needs_reservation: true,
                    used_mem_mib: 40960,
                    free_mem_mib: 40960,
                },
            ],
            window: Some("+1h/4h".into()),
            window_start: "2026-01-01T10:00:00+08:00".into(),
            window_end: "2026-01-01T14:00:00+08:00".into(),
            window_gpus: vec![
                HpcGpu {
                    index: 0,
                    capacity_gb: 80,
                    available_gb: 80,
                    ..Default::default()
                },
                HpcGpu {
                    index: 1,
                    capacity_gb: 80,
                    available_gb: 0,
                    reserved_peak_gb: 80,
                    needs_reservation: true,
                    ..Default::default()
                },
            ],
            bookings: vec![HpcReservation {
                id: 7,
                gpu: 1,
                memory_gb: 80,
                start: "2026-01-01T00:00:00+08:00".into(),
                end: "2026-01-02T00:00:00+08:00".into(),
                reason: "training".into(),
                state: "active".into(),
                user: "bob".into(),
            }],
            windows: Vec::new(),
            processes: Vec::new(),
        });
        let cfg = Config {
            need: Some(Need {
                cards: 1,
                free_mib: 80 * 1024,
            }),
            ..Config::default()
        };
        let roles = Roles::load(std::path::Path::new("/nonexistent-roles"));
        let lines = build_reserve(&[h], &cfg, &roles, 140, &HashSet::new(), 0);
        let all: String = lines.iter().map(|l| text(l) + "\n").collect();
        assert!(all.contains("BOOKABLE (window)"), "{all}");
        assert!(all.contains("window +1h/4h"), "{all}");
        assert!(all.contains("min 40G per reservation on GPU 1"), "{all}");
        // GPU1 is empty on hardware but fully reserved for the window.
        assert!(all.contains("window full"), "{all}");
        assert!(all.contains("other bookings"), "{all}");
        assert!(all.contains("training"), "{all}");
        // GPU0 needs no booking, so the suggestion is to run directly.
        assert!(all.contains("no reservation needed for"), "{all}");
        assert!(!all.contains("hpc reserve --gpu 1"), "{all}");
    }

    #[test]
    fn when_view_reports_the_earliest_legal_window() {
        use crate::model::{HpcData, HpcGpu, HpcRules, HpcWindow, Need};

        let mut h = host("gpu-a", &[81920, 81920]);
        let gpu = |index, available_gb, needs_reservation| HpcGpu {
            index,
            capacity_gb: 80,
            available_gb,
            needs_reservation,
            ..Default::default()
        };
        let window = |start: &str, end: &str, g0: i64, g1: i64| HpcWindow {
            start: start.into(),
            end: end.into(),
            gpus: vec![gpu(0, g0, false), gpu(1, g1, true)],
        };
        h.hpc = Some(HpcData {
            user: "alice".into(),
            rules: HpcRules {
                required: vec![1],
                no_reservation: vec![0],
                min_mem: vec![(vec![1], 40)],
                ..Default::default()
            },
            windows: vec![
                // Too little room on GPU0, and GPU1's 25G is below the floor.
                window(
                    "2026-01-01T20:30:00+08:00",
                    "2026-01-02T00:30:00+08:00",
                    10,
                    25,
                ),
                // The first window that can legally take 40G.
                window(
                    "2026-01-01T22:30:00+08:00",
                    "2026-01-02T02:30:00+08:00",
                    80,
                    0,
                ),
                window(
                    "2026-01-02T00:30:00+08:00",
                    "2026-01-02T04:30:00+08:00",
                    80,
                    80,
                ),
            ],
            ..Default::default()
        });
        let cfg = Config {
            need: Some(Need {
                cards: 1,
                free_mib: 40 * 1024,
            }),
            ..Config::default()
        };
        let roles = Roles::load(std::path::Path::new("/nonexistent-roles"));
        let lines = build_when(&[h], &cfg, &roles, 140, 0);
        let all: String = lines.iter().map(|l| text(l) + "\n").collect();
        assert!(all.contains("when  3 windows"), "{all}");
        assert!(all.contains("earliest  +2h30m"), "{all}");
        assert!(all.contains("fits GPU0"), "{all}");
        assert!(
            all.contains("no reservation needed: run directly on GPU0"),
            "{all}"
        );
        // The blocking reason on the first window names the floor.
        assert!(all.contains("GPU1 25G < floor 40G"), "{all}");
        // Only the earliest fit is starred.
        assert_eq!(all.matches('*').count(), 1, "{all}");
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
        let line = text(&card_line(&card.gpus[0], 140, false));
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
}

// Board and workspace rendering for the `agent` view. Pure layout: state and
// actions live in main.rs / agent_ops.rs. The four fixed agent rows are always
// shown so missing agents are visible; any extra detected `magpie ls` harness
// follows them. Checkboxes are transient and begin unchecked.

use std::collections::{HashMap, HashSet};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::agent::{AgentProbe, AgentRow, AgentState};
use crate::cli::Config;
use crate::magpie::ProviderCheck;
use crate::model::{fit, host_visible, Host};
use crate::proxy::Reach;
use crate::render::{self, Seg, StyledLine, Tone};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WorkspaceTab {
    #[default]
    Overview,
    Gpu,
    Data,
    Net,
    Agent,
}

impl WorkspaceTab {
    pub const ALL: [WorkspaceTab; 5] = [
        WorkspaceTab::Overview,
        WorkspaceTab::Gpu,
        WorkspaceTab::Data,
        WorkspaceTab::Net,
        WorkspaceTab::Agent,
    ];

    pub fn label(self) -> &'static str {
        match self {
            WorkspaceTab::Overview => "overview",
            WorkspaceTab::Gpu => "gpu",
            WorkspaceTab::Data => "data",
            WorkspaceTab::Net => "net",
            WorkspaceTab::Agent => "agent",
        }
    }

    pub fn from_number(n: usize) -> Option<WorkspaceTab> {
        n.checked_sub(1).and_then(|i| Self::ALL.get(i).copied())
    }

    pub fn next(self) -> WorkspaceTab {
        match self {
            WorkspaceTab::Overview => WorkspaceTab::Gpu,
            WorkspaceTab::Gpu => WorkspaceTab::Data,
            WorkspaceTab::Data => WorkspaceTab::Net,
            WorkspaceTab::Net => WorkspaceTab::Agent,
            WorkspaceTab::Agent => WorkspaceTab::Overview,
        }
    }

    pub fn prev(self) -> WorkspaceTab {
        match self {
            WorkspaceTab::Overview => WorkspaceTab::Agent,
            WorkspaceTab::Gpu => WorkspaceTab::Overview,
            WorkspaceTab::Data => WorkspaceTab::Gpu,
            WorkspaceTab::Net => WorkspaceTab::Data,
            WorkspaceTab::Agent => WorkspaceTab::Net,
        }
    }

    pub fn needs_resources(self) -> bool {
        matches!(
            self,
            WorkspaceTab::Overview | WorkspaceTab::Gpu | WorkspaceTab::Data
        )
    }
}

pub struct AgentView {
    pub lines: Vec<StyledLine>,
    pub selected: Option<(usize, usize)>,
}

/// Local (Mac-side) Magpie gateway and proxy baseline. Every remote `mac`
/// provider ultimately depends on this local gateway, so the agent board and
/// workspace show the same baseline as the net view.
pub fn local_gateways_line(cfg: &Config) -> StyledLine {
    render::net_local_gateways_line(cfg)
}

/// Keep a styled line within the terminal width. Prefer wrapping fields and
/// tokens before this runs; clipping is the final safety net for very narrow
/// terminals, long provider URLs and long model names.
fn clip_line(line: &mut StyledLine, max_width: usize) {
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
    let mut truncated = false;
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
        truncated = true;
        break;
    }
    if truncated && !out.last().is_some_and(|s| s.text.ends_with('…')) {
        if let Some(last) = out.last_mut() {
            last.text.push('…');
        } else {
            out.push(Seg::new("…", Tone::Dim));
        }
    }
    line.segs = out;
}

pub fn clip_lines(lines: &mut [StyledLine], width: usize) {
    for line in lines {
        clip_line(line, width);
    }
}

fn split_seg(seg: Seg, max_width: usize) -> Vec<Seg> {
    let max_width = max_width.max(1);
    if seg.width() <= max_width {
        return vec![seg];
    }
    let tone = seg.tone;
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in seg.text.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w > 0 && cur_w + cw > max_width {
            out.push(Seg::new(std::mem::take(&mut cur), tone));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    if !cur.is_empty() {
        out.push(Seg::new(cur, tone));
    }
    out
}

fn short_agent_name(id: &str) -> &'static str {
    match id {
        "claude" => "Claude",
        "pi" => "Pi",
        "codex" => "Codex",
        "agy" => "agy",
        _ => "?",
    }
}

fn long_agent_name(id: &str) -> &'static str {
    match id {
        "claude" => "Claude Code",
        "pi" => "Pi",
        "codex" => "Codex",
        "agy" => "agy",
        _ => "?",
    }
}

/// Display label for a row: the fixed core names for the four built-ins, and
/// the `magpie ls` display name for dynamically detected harnesses.
pub fn row_display_name(row: &AgentRow) -> &str {
    if crate::agent::is_core_agent(&row.id) {
        long_agent_name(&row.id)
    } else {
        &row.name
    }
}

fn row_short_name(row: &AgentRow) -> &str {
    if crate::agent::is_core_agent(&row.id) {
        short_agent_name(&row.id)
    } else {
        &row.name
    }
}

/// The remote proxy port from the net channel's last confirmed check, when
/// usable. `None` means operations will go direct.
pub fn usable_proxy_port(h: &Host, cfg: &Config) -> Option<u16> {
    crate::agent::proxy_port_for_remote(h.proxy.as_ref(), &cfg.local.proxy)
}

/// Facts shared by the board and the workspace summary. Returns
/// `(magpie_fields, link_fields, warning_lines)` with no leading indentation.
struct Facts {
    magpie: Vec<Seg>,
    link: Vec<Seg>,
    agents: Vec<Seg>,
    warnings: Vec<String>,
}

fn build_facts(h: &Host, cfg: &Config, probe: &AgentProbe) -> Facts {
    let tunnel_port = h
        .magpie
        .as_ref()
        .map(|m| m.tunnel_port(&cfg.local.magpie, &h.alias))
        .unwrap_or_else(|| cfg.local.magpie.port_for(&h.alias));
    let proxy_port = usable_proxy_port(h, cfg);

    // Magpie program + daemon.
    let mut magpie: Vec<Seg> = Vec::new();
    if !probe.installed() {
        magpie.push(Seg::new("– not installed", Tone::Dim));
    } else {
        if probe.running() {
            magpie.push(Seg::new("✓", Tone::Green));
            magpie.push(Seg::new(
                format!(" running {}", probe.version().unwrap_or("")),
                Tone::Plain,
            ));
        } else {
            magpie.push(Seg::new("✗", Tone::Red));
            magpie.push(Seg::new(
                format!(" not running {}", probe.version().unwrap_or("")),
                Tone::Red,
            ));
        }
        if let Some(role) = probe.role.as_deref() {
            magpie.push(Seg::new(format!(" {role}"), Tone::Bold));
        }
        magpie.push(Seg::new("  ·  ", Tone::Faint));
        if probe.daemon_installed {
            if probe.daemon_active() {
                magpie.push(Seg::new("daemon ", Tone::Dim));
                magpie.push(Seg::new("✓ active", Tone::Green));
            } else {
                magpie.push(Seg::new("daemon ", Tone::Dim));
                magpie.push(Seg::new(format!("! {}", probe.daemon_state), Tone::Yellow));
            }
            if !probe.daemon_path_ok {
                magpie.push(Seg::new("  ·  ", Tone::Faint));
                magpie.push(Seg::new("! PATH lacks ~/.local/bin", Tone::Yellow));
            }
            match probe.linger {
                Some(false) => {
                    // Fact only: on shared hosts without sudo this is normal,
                    // and the warning list must not repeat it.
                    magpie.push(Seg::new("  ·  ", Tone::Faint));
                    magpie.push(Seg::new("linger off", Tone::Dim));
                }
                Some(true) => {
                    magpie.push(Seg::new("  ·  ", Tone::Faint));
                    magpie.push(Seg::new("linger on", Tone::Dim));
                }
                None => {}
            }
        } else {
            magpie.push(Seg::new("daemon ", Tone::Dim));
            magpie.push(Seg::new("– none", Tone::Dim));
        }
    }

    // Tunnel + provider `mac` + key + models.
    let mut link: Vec<Seg> = Vec::new();
    match &probe.magpie.reach {
        Reach::Ok { code, latency_ms } => {
            link.push(Seg::new("✓", Tone::Green));
            link.push(Seg::new(
                format!(" :{tunnel_port} ok {code} {latency_ms}ms"),
                Tone::Plain,
            ));
        }
        Reach::Timeout => {
            link.push(Seg::new("✗", Tone::Red));
            link.push(Seg::new(format!(" :{tunnel_port} timeout"), Tone::Red));
        }
        Reach::Failed(detail) => {
            link.push(Seg::new("✗", Tone::Red));
            link.push(Seg::new(format!(" :{tunnel_port} {detail}"), Tone::Red));
        }
        Reach::Unchecked => {
            link.push(Seg::new("?", Tone::Dim));
            link.push(Seg::new(format!(" :{tunnel_port} unchecked"), Tone::Dim));
        }
    }
    link.push(Seg::new("  ·  ", Tone::Faint));
    match &probe.provider {
        ProviderCheck::Points => {
            link.push(Seg::new("mac ", Tone::Dim));
            link.push(Seg::new("✓", Tone::Green));
        }
        ProviderCheck::Mismatch(root) => {
            link.push(Seg::new("mac ", Tone::Dim));
            link.push(Seg::new(
                format!("! → {root} (want http://127.0.0.1:{tunnel_port})"),
                Tone::Yellow,
            ));
        }
        ProviderCheck::Missing => {
            link.push(Seg::new("mac ", Tone::Dim));
            link.push(Seg::new("! missing", Tone::Yellow));
        }
        ProviderCheck::Unknown => {
            link.push(Seg::new("mac ", Tone::Dim));
            if probe.installed() {
                link.push(Seg::new("?", Tone::Dim));
            } else {
                link.push(Seg::new("–", Tone::Dim));
            }
        }
    }
    if matches!(probe.provider, ProviderCheck::Points) {
        let n = probe.provider_models.len();
        link.push(Seg::new("  ·  ", Tone::Faint));
        link.push(Seg::new(
            format!("{n} model{}", if n == 1 { "" } else { "s" }),
            if n == 0 { Tone::Yellow } else { Tone::Plain },
        ));
        if probe.provider_key_set {
            link.push(Seg::new("  ·  ", Tone::Faint));
            link.push(Seg::new("key ", Tone::Dim));
            link.push(Seg::new("✓ set", Tone::Green));
        } else {
            link.push(Seg::new("  ·  ", Tone::Faint));
            link.push(Seg::new("key ", Tone::Dim));
            link.push(Seg::new("! unset", Tone::Yellow));
        }
    }

    // Four fixed agents plus any extra detected `magpie ls` rows.
    let rows = probe.rows_or_core();
    let mut agents: Vec<Seg> = Vec::new();
    let mut detected = 0usize;
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            agents.push(Seg::new("  ·  ", Tone::Faint));
        }
        agents.push(Seg::new(row_short_name(row), Tone::Bold));
        if row.installed {
            detected += 1;
            agents.push(Seg::new(" ✓", Tone::Green));
            match &row.model {
                Some(m) => agents.push(Seg::new(format!(" {m}"), Tone::Plain)),
                None => agents.push(Seg::new(" —", Tone::Dim)),
            }
        } else if row.cli_missing {
            agents.push(Seg::new(" ! CLI missing", Tone::Yellow));
        } else {
            agents.push(Seg::new(" –", Tone::Dim));
        }
    }
    agents.push(Seg::new(
        format!("  ({detected}/{})", rows.len()),
        Tone::Dim,
    ));

    let warnings = probe.warnings(tunnel_port, proxy_port);
    Facts {
        magpie,
        link,
        agents,
        warnings,
    }
}

fn wrap_fields(indent: &str, fields: Vec<(&str, Vec<Seg>)>, width: usize) -> Vec<StyledLine> {
    let mut out: Vec<StyledLine> = Vec::new();
    let label_w = fields
        .iter()
        .map(|(label, _)| format!("{label} ").width())
        .max()
        .unwrap_or(0);
    for (label, segs) in fields {
        let label_text = format!(
            "{label}{} ",
            " ".repeat(label_w.saturating_sub(label.width() + 1))
        );
        let budget = width.max(indent.width() + label_w + 8);
        let cont_prefix_w = indent.width() + label_w;
        let piece_w = budget.saturating_sub(cont_prefix_w).max(1);
        let mut cur = StyledLine::new();
        cur.push_raw(indent);
        cur.push(Seg::new(label_text, Tone::Dim));
        let mut cur_w = cont_prefix_w;
        let mut cur_content = 0usize;
        let mut pieces: Vec<Seg> = Vec::new();
        for seg in segs {
            pieces.extend(split_seg(seg, piece_w));
        }
        for seg in pieces {
            let w = seg.width();
            if cur_content > 0 && cur_w + w > budget {
                out.push(cur);
                cur = StyledLine::new();
                cur.push_raw(indent);
                cur.push_raw(" ".repeat(label_w));
                cur_w = cont_prefix_w;
                cur_content = 0;
            }
            cur_w += w;
            cur_content += w;
            cur.push(seg);
        }
        out.push(cur);
    }
    out
}

fn wrap_note(text: &str, width: usize, tone: Tone) -> Vec<StyledLine> {
    let avail = width.saturating_sub(4).max(16);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut words: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        for piece in split_seg(Seg::new(word, tone), avail) {
            words.push(piece.text);
        }
    }
    for word in words {
        let w = word.width();
        if cur_w > 0 && cur_w + 1 + w > avail {
            let mut l = StyledLine::new();
            l.push(Seg::new("  ! ", tone));
            l.push(Seg::new(cur.clone(), tone));
            out.push(l);
            cur.clear();
            cur_w = 0;
        }
        if cur_w > 0 {
            cur.push(' ');
            cur_w += 1;
        }
        cur.push_str(&word);
        cur_w += w;
    }
    if !cur.is_empty() || out.is_empty() {
        let mut l = StyledLine::new();
        l.push(Seg::new("  ! ", tone));
        l.push(Seg::new(cur, tone));
        out.push(l);
    }
    out
}

fn wrap_warning(text: &str, width: usize) -> Vec<StyledLine> {
    wrap_note(text, width, Tone::Yellow)
}

fn wrap_tokens(indent: &str, tokens: Vec<Vec<Seg>>, width: usize) -> Vec<StyledLine> {
    let indent_w = indent.width();
    let limit = width.max(indent_w + 12);
    let max_piece = limit.saturating_sub(indent_w).max(1);
    let mut out: Vec<StyledLine> = Vec::new();
    let mut cur = StyledLine::new();
    cur.push_raw(indent);
    let mut cur_w = indent_w;
    let mut have_token = false;
    for token in tokens {
        let token_w: usize = token.iter().map(Seg::width).sum();
        let mut pieces: Vec<Vec<Seg>> = Vec::new();
        if token_w > max_piece {
            let mut current: Vec<Seg> = Vec::new();
            let mut cw = 0usize;
            for seg in token {
                for part in split_seg(seg, max_piece) {
                    let pw = part.width();
                    if cw > 0 && cw + pw > max_piece {
                        pieces.push(std::mem::take(&mut current));
                        cw = 0;
                    }
                    cw += pw;
                    current.push(part);
                }
            }
            if !current.is_empty() {
                pieces.push(current);
            }
        } else {
            pieces.push(token);
        }
        for piece in pieces {
            let pw: usize = piece.iter().map(Seg::width).sum();
            let sep_w = if have_token { 3 } else { 0 };
            if have_token && cur_w + sep_w + pw > limit {
                out.push(cur);
                cur = StyledLine::new();
                cur.push_raw(indent);
                cur_w = indent_w;
                have_token = false;
            }
            if have_token {
                cur.push(Seg::new(" · ", Tone::Faint));
                cur_w += 3;
            }
            for seg in piece {
                cur_w += seg.width();
                cur.push(seg);
            }
            have_token = true;
        }
    }
    out.push(cur);
    out
}

/// Facts lines for one host without its heading. Used by the expanded detail
/// under a selected matrix row and by the standalone block helper.
fn host_details(h: &Host, cfg: &Config, width: usize) -> Vec<StyledLine> {
    let Some(state) = &h.agent else {
        return wrap_warning("not checked yet (press r)", width);
    };
    let Some(probe) = &state.last else {
        let status = if state.checking {
            "checking…"
        } else {
            "not checked yet (press r)"
        };
        return wrap_warning(status, width);
    };
    let mut lines = Vec::new();
    if let Some(err) = &probe.ssh_error {
        let mut l = StyledLine::new();
        l.push(Seg::new("  ! ", Tone::Red));
        l.push(Seg::new(format!("ssh: {err}"), Tone::Red));
        lines.push(l);
        return lines;
    }
    if state.checking {
        let mut l = StyledLine::new();
        l.push(Seg::new("  … ", Tone::Dim));
        l.push(Seg::new("rechecking", Tone::Dim));
        lines.push(l);
    }
    let facts = build_facts(h, cfg, probe);
    lines.extend(wrap_fields(
        "  ",
        vec![
            ("magpie", facts.magpie),
            ("link", facts.link),
            ("agents", facts.agents),
        ],
        width,
    ));
    for w in &facts.warnings {
        lines.extend(wrap_warning(w, width));
    }
    lines
}

struct MatrixCells {
    magpie: (String, Tone),
    link: (String, Tone),
    gateway: (String, Tone),
    agents: (String, Tone),
    warn: (String, Tone),
    checked: (String, Tone),
}

fn short_checked(state: Option<&AgentState>, stale_after: u64) -> (String, Tone) {
    let Some(at) = state.and_then(|s| s.checked_at.as_deref()) else {
        return ("–".into(), Tone::Dim);
    };
    let Some((age, stale)) = crate::status::hms_age(at, stale_after) else {
        return ("–".into(), Tone::Dim);
    };
    if stale {
        (format!("{age}!"), Tone::Yellow)
    } else {
        (age, Tone::Dim)
    }
}

fn matrix_cells(h: &Host, cfg: &Config) -> MatrixCells {
    let state = h.agent.as_ref();
    let stale_after = cfg.interval.saturating_mul(12).clamp(120, 600);
    let checked = short_checked(state, stale_after);
    let Some(probe) = state.and_then(|s| s.last.as_ref()) else {
        return MatrixCells {
            magpie: ("?".into(), Tone::Dim),
            link: ("?".into(), Tone::Dim),
            gateway: ("?".into(), Tone::Dim),
            agents: ("–".into(), Tone::Dim),
            warn: ("–".into(), Tone::Dim),
            checked,
        };
    };
    if probe.ssh_error.is_some() {
        return MatrixCells {
            magpie: ("✗ ssh".into(), Tone::Red),
            link: ("✗".into(), Tone::Red),
            gateway: ("?".into(), Tone::Dim),
            agents: ("–".into(), Tone::Dim),
            warn: ("! ssh".into(), Tone::Red),
            checked,
        };
    }
    let magpie = if !probe.installed() {
        ("– none".into(), Tone::Dim)
    } else if !probe.running() {
        ("✗ down".into(), Tone::Red)
    } else if probe.daemon_installed && !probe.daemon_active() {
        ("! daemon".into(), Tone::Yellow)
    } else if probe.daemon_installed && !probe.daemon_path_ok {
        ("! PATH".into(), Tone::Yellow)
    } else {
        ("✓ run".into(), Tone::Green)
    };
    let link = match &probe.magpie.reach {
        Reach::Ok { .. } => ("✓ ok".to_string(), Tone::Green),
        Reach::Timeout | Reach::Failed(_) => ("✗ fail".to_string(), Tone::Red),
        Reach::Unchecked => ("? none".to_string(), Tone::Dim),
    };
    let gateway = match &probe.provider {
        ProviderCheck::Missing => ("! missing".to_string(), Tone::Yellow),
        ProviderCheck::Mismatch(_) => ("! wrong".to_string(), Tone::Yellow),
        ProviderCheck::Unknown => {
            if probe.installed() {
                ("? unknown".to_string(), Tone::Dim)
            } else {
                ("– none".to_string(), Tone::Dim)
            }
        }
        ProviderCheck::Points => {
            if !probe.provider_key_set {
                ("! key".to_string(), Tone::Yellow)
            } else if probe.provider_models.is_empty() {
                ("! 0 models".to_string(), Tone::Yellow)
            } else {
                ("✓ ready".to_string(), Tone::Green)
            }
        }
    };
    let rows = probe.rows_or_core();
    let detected = rows.iter().filter(|r| r.installed).count();
    let agents = (
        format!("{detected}/{}", rows.len()),
        if detected == 0 && !rows.is_empty() {
            Tone::Dim
        } else {
            Tone::Plain
        },
    );
    let tunnel_port = h
        .magpie
        .as_ref()
        .map(|m| m.tunnel_port(&cfg.local.magpie, &h.alias))
        .unwrap_or_else(|| cfg.local.magpie.port_for(&h.alias));
    let warnings = probe.warnings(tunnel_port, usable_proxy_port(h, cfg));
    let warn = if warnings.is_empty() {
        ("–".into(), Tone::Dim)
    } else {
        (format!("! {}", warnings.len()), Tone::Yellow)
    };
    MatrixCells {
        magpie,
        link,
        gateway,
        agents,
        warn,
        checked,
    }
}

/// Local gateway baseline is a peripheral fact: healthy rows do not need it
/// repeated in every view. Surface it only when it is unchecked or unhealthy.
pub fn local_gateways_ok(cfg: &Config) -> bool {
    let g = &cfg.net_gateways;
    g.checked && g.proxy.ok && g.magpie.ok
}

fn detail_lines_for_matrix(h: &Host, cfg: &Config, width: usize) -> Vec<StyledLine> {
    let mut block = if h.agent.as_ref().and_then(|s| s.last.as_ref()).is_none() {
        let status = match h.agent.as_ref() {
            Some(st) if st.checking => "checking…",
            _ => "not checked yet (press r)",
        };
        wrap_warning(status, width.saturating_sub(2))
    } else {
        host_details(h, cfg, width.saturating_sub(2))
    };
    for l in &mut block {
        l.segs.insert(0, Seg::new("  ", Tone::Plain));
    }
    block
}

/// Read-only agent board with optional selected host highlight. Wide
/// terminals get a fixed-column comparison matrix; narrower terminals get a
/// compact two-line row. The selected host expands to the full fact lines so
/// detail is still one keypress away without turning the fleet into a wall of
/// wrapped text.
pub fn build_agent_view(
    hosts: &[Host],
    cfg: &Config,
    width: usize,
    selected: Option<usize>,
) -> AgentView {
    let mut lines: Vec<StyledLine> = Vec::new();
    let visible: Vec<&Host> = hosts
        .iter()
        .filter(|h| host_visible(h, &cfg.filter, &cfg.exclude))
        .collect();
    if !visible.is_empty() && !local_gateways_ok(cfg) {
        let mut local = local_gateways_line(cfg);
        clip_line(&mut local, width);
        lines.push(local);
        lines.push(StyledLine::new());
    }
    let mut selected_span = None;
    if visible.is_empty() {
        if cfg.filter.is_some() || !cfg.exclude.is_empty() {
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
        clip_lines(&mut lines, width);
        return AgentView {
            lines,
            selected: selected_span,
        };
    }

    let cells: Vec<MatrixCells> = visible.iter().map(|h| matrix_cells(h, cfg)).collect();
    let host_w = visible
        .iter()
        .map(|h| h.label().width())
        .max()
        .unwrap_or(4)
        .clamp(6, 18);
    let magpie_w = 9usize;
    let link_w = 7usize;
    let gateway_w = cells
        .iter()
        .map(|c| c.gateway.0.width())
        .max()
        .unwrap_or(9)
        .clamp(9, 11);
    let agents_w = 6usize;
    let warn_w = 6usize;
    let checked_w = 7usize;
    let needed = 2
        + host_w
        + 2
        + magpie_w
        + 2
        + link_w
        + 2
        + gateway_w
        + 2
        + agents_w
        + 2
        + warn_w
        + 2
        + checked_w;
    let wide = width >= needed && width >= 84;

    if wide {
        let mut hdr = StyledLine::new();
        hdr.push_raw("  ");
        let cols: [(&str, usize); 7] = [
            ("HOST", host_w),
            ("MAGPIE", magpie_w),
            ("LINK", link_w),
            ("GATEWAY", gateway_w),
            ("AGENTS", agents_w),
            ("WARN", warn_w),
            ("CHECKED", checked_w),
        ];
        for (i, (title, w)) in cols.iter().enumerate() {
            if i > 0 {
                hdr.push_raw("  ");
            }
            let text = format!("{:<w$}", title, w = *w);
            hdr.push(Seg::new(fit(&text, *w), Tone::Accent));
        }
        lines.push(hdr);
    }

    for (pos, h) in visible.iter().enumerate() {
        let c = &cells[pos];
        let start = lines.len();
        if wide {
            let mut row = StyledLine::new();
            row.push_raw("  ");
            row.push(Seg::new(
                format!("{:<host_w$}", fit(&h.label(), host_w)),
                Tone::Bold,
            ));
            let cell = |row: &mut StyledLine, text: &str, tone: Tone, w: usize| {
                row.push_raw("  ");
                row.push(Seg::new(format!("{:<w$}", fit(text, w)), tone));
            };
            cell(&mut row, &c.magpie.0, c.magpie.1, magpie_w);
            cell(&mut row, &c.link.0, c.link.1, link_w);
            cell(&mut row, &c.gateway.0, c.gateway.1, gateway_w);
            cell(&mut row, &c.agents.0, c.agents.1, agents_w);
            cell(&mut row, &c.warn.0, c.warn.1, warn_w);
            row.push_raw("  ");
            row.push(Seg::new(
                format!("{:<checked_w$}", fit(&c.checked.0, checked_w)),
                c.checked.1,
            ));
            lines.push(row);
        } else {
            let mut title = StyledLine::new();
            title.push_raw("  ");
            title.push(Seg::new(fit(&h.label(), host_w), Tone::Bold));
            title.push_raw("  ");
            title.push(Seg::new(c.checked.0.clone(), c.checked.1));
            lines.push(title);
            let token = |label: &str, value: &str, tone: Tone| -> Vec<Seg> {
                vec![
                    Seg::new(format!("{label} "), Tone::Dim),
                    Seg::new(value.to_string(), tone),
                ]
            };
            let mut tokens = vec![
                token("magpie", &c.magpie.0, c.magpie.1),
                token("link", &c.link.0, c.link.1),
                token("gateway", &c.gateway.0, c.gateway.1),
                token("agents", &c.agents.0, c.agents.1),
            ];
            if c.warn.0 != "–" {
                tokens.push(token("warn", &c.warn.0, c.warn.1));
            }
            for mut l in wrap_tokens("    ", tokens, width) {
                clip_line(&mut l, width);
                lines.push(l);
            }
        }
        if selected == Some(pos) {
            let mut details = detail_lines_for_matrix(h, cfg, width);
            clip_lines(&mut details, width);
            lines.extend(details);
            if let Some(row) = lines.get_mut(start) {
                render::set_highlight(row, true);
            }
            for l in &mut lines[start + 1..] {
                l.highlight = true;
            }
            selected_span = Some((start, lines.len()));
            if pos + 1 < visible.len() {
                lines.push(StyledLine::new());
            }
        }
    }
    clip_lines(&mut lines, width);
    AgentView {
        lines,
        selected: selected_span,
    }
}

pub fn build_agent(hosts: &[Host], cfg: &Config, width: usize) -> Vec<StyledLine> {
    let mut lines = build_agent_view(hosts, cfg, width, None).lines;
    // One-shot / copy output has no selected row to expand, so append the
    // actionable notes (ssh failures and warnings) under the matrix. Full
    // facts stay one Enter away in the TUI.
    let mut notes: Vec<StyledLine> = Vec::new();
    for h in hosts
        .iter()
        .filter(|h| host_visible(h, &cfg.filter, &cfg.exclude))
    {
        let Some(probe) = h.agent.as_ref().and_then(|s| s.last.as_ref()) else {
            continue;
        };
        if let Some(err) = &probe.ssh_error {
            notes.extend(wrap_note(
                &format!("{}: ssh: {err}", h.label()),
                width,
                Tone::Red,
            ));
            continue;
        }
        let tunnel_port = h
            .magpie
            .as_ref()
            .map(|m| m.tunnel_port(&cfg.local.magpie, &h.alias))
            .unwrap_or_else(|| cfg.local.magpie.port_for(&h.alias));
        for w in probe.warnings(tunnel_port, usable_proxy_port(h, cfg)) {
            notes.extend(wrap_warning(&format!("{}: {w}", h.label()), width));
        }
    }
    if !notes.is_empty() {
        lines.push(StyledLine::new());
        lines.extend(notes);
    }
    lines
}

pub fn agent_legend() -> StyledLine {
    let mut l = StyledLine::new();
    l.push(Seg::new("legend  ", Tone::Dim));
    l.push(Seg::new("✓", Tone::Green));
    l.push(Seg::new(" provider ready  ", Tone::Dim));
    l.push(Seg::new("!", Tone::Yellow));
    l.push(Seg::new(" needs attention  ", Tone::Dim));
    l.push(Seg::new("✗", Tone::Red));
    l.push(Seg::new(" failed  ", Tone::Dim));
    l.push(Seg::new("–", Tone::Dim));
    l.push(Seg::new(" not installed  ", Tone::Dim));
    l.push(Seg::new("·  ", Tone::Dim));
    l.push(Seg::new("Enter", Tone::Accent));
    l.push(Seg::new(
        " opens host workspace · a agent · n net",
        Tone::Dim,
    ));
    l
}

/// Legend sized to the terminal. The full text needs roughly 120 columns; on
/// narrower screens a compact variant stays readable instead of being clipped.
pub fn agent_legend_for(width: usize) -> StyledLine {
    let mut l = if width >= 120 {
        agent_legend()
    } else {
        let mut l = StyledLine::new();
        l.push(Seg::new("legend ", Tone::Dim));
        l.push(Seg::new("✓", Tone::Green));
        l.push(Seg::new(" provider ready  ", Tone::Dim));
        l.push(Seg::new("!", Tone::Yellow));
        l.push(Seg::new(" attention  ", Tone::Dim));
        l.push(Seg::new("✗", Tone::Red));
        l.push(Seg::new(" failed  ", Tone::Dim));
        l.push(Seg::new("–", Tone::Dim));
        l.push(Seg::new(" none · ", Tone::Dim));
        l.push(Seg::new("Enter", Tone::Accent));
        l.push(Seg::new(" workspace (a/n)", Tone::Dim));
        l
    };
    clip_line(&mut l, width);
    l
}

fn detected_seg(row: &AgentRow) -> Seg {
    if row.installed {
        Seg::new("✓ detected", Tone::Green)
    } else if row.cli_missing {
        Seg::new("! CLI missing", Tone::Yellow)
    } else {
        Seg::new("– not installed", Tone::Dim)
    }
}

/// Tab header shared by every workspace section: one host identity and the
/// sections that belong to it. The footer carries the key hints so the header
/// stays compact on narrow terminals.
pub fn workspace_header(h: &Host, tab: WorkspaceTab, width: usize) -> StyledLine {
    let mut head = StyledLine::new();
    head.push(Seg::new("▌ ", Tone::Accent));
    head.push(Seg::new(fit(&h.label(), 18), Tone::Bold));
    head.push(Seg::new("  ", Tone::Faint));
    for (i, t) in WorkspaceTab::ALL.iter().enumerate() {
        if i > 0 {
            head.push(Seg::new("  ", Tone::Faint));
        }
        let name = t.label();
        if *t == tab {
            // Reverse video marks the active tab without relying on colour;
            // the brackets keep the selected page identifiable in Ctrl-C copy.
            head.push(Seg::new(format!("[{name}]"), Tone::Focus));
        } else {
            head.push(Seg::new(format!(" {name} "), Tone::Dim));
        }
    }
    let tab_w: usize = head.segs.iter().map(Seg::width).sum();
    let hint = "  Tab/←→ · 1-5 · Esc back";
    if tab_w + hint.width() <= width {
        head.push(Seg::new(hint, Tone::Dim));
    }
    clip_line(&mut head, width);
    head
}

/// Compact agent summary shown on the workspace overview. The full checkbox
/// table and actions live in the agent section; this only carries the facts
/// that explain whether Magpie and the provider are ready.
pub fn build_workspace_overview_agent(h: &Host, cfg: &Config, width: usize) -> Vec<StyledLine> {
    let mut lines: Vec<StyledLine> = Vec::new();
    let Some(state) = &h.agent else {
        return lines;
    };
    let Some(probe) = &state.last else {
        let mut l = StyledLine::new();
        l.push(Seg::new("  agent    ", Tone::Dim));
        l.push(Seg::new(
            if state.checking {
                "checking agent state…"
            } else {
                "no agent data yet · press r"
            },
            Tone::Dim,
        ));
        lines.push(l);
        clip_lines(&mut lines, width);
        return lines;
    };
    if let Some(err) = &probe.ssh_error {
        let mut l = StyledLine::new();
        l.push(Seg::new("  agent    ", Tone::Dim));
        l.push(Seg::new("! ", Tone::Red));
        l.push(Seg::new(format!("ssh: {err}"), Tone::Red));
        lines.push(l);
        clip_lines(&mut lines, width);
        return lines;
    }
    // One compact summary line; full facts, warnings and key state belong to
    // the agent tab (`a`).
    let c = matrix_cells(h, cfg);
    let token = |label: &str, value: &str, tone: Tone| -> Vec<Seg> {
        vec![
            Seg::new(format!("{label} "), Tone::Dim),
            Seg::new(value.to_string(), tone),
        ]
    };
    let mut tokens = vec![
        token("magpie", &c.magpie.0, c.magpie.1),
        token("link", &c.link.0, c.link.1),
        token("gateway", &c.gateway.0, c.gateway.1),
        token("agents", &c.agents.0, c.agents.1),
    ];
    if c.warn.0 != "–" {
        tokens.push(token("warn", &c.warn.0, c.warn.1));
    }
    for mut l in wrap_tokens("  agent    ", tokens, width) {
        clip_line(&mut l, width);
        lines.push(l);
    }
    if c.warn.0 != "–" {
        for w in probe.warnings(
            h.magpie
                .as_ref()
                .map(|m| m.tunnel_port(&cfg.local.magpie, &h.alias))
                .unwrap_or_else(|| cfg.local.magpie.port_for(&h.alias)),
            usable_proxy_port(h, cfg),
        ) {
            for mut l in wrap_warning(&w, width) {
                // keep the warning under the agent summary
                clip_line(&mut l, width);
                lines.push(l);
            }
        }
    }
    clip_lines(&mut lines, width);
    lines
}

/// Agent tab of a host workspace. Selection is the agent row index over the
/// four core rows plus any extra detected `magpie ls` harnesses.
#[allow(clippy::too_many_arguments)]
pub fn build_workspace_agent(
    h: &Host,
    cfg: &Config,
    width: usize,
    tab: WorkspaceTab,
    selected_agent: usize,
    checked: &HashSet<String>,
    models: &HashMap<String, String>,
    key_label: Option<&str>,
) -> (Vec<StyledLine>, Option<(usize, usize)>) {
    let mut lines: Vec<StyledLine> = Vec::new();
    lines.push(workspace_header(h, tab, width));
    lines.push(StyledLine::new());
    if !local_gateways_ok(cfg) {
        let mut local = local_gateways_line(cfg);
        clip_line(&mut local, width);
        lines.push(local);
        lines.push(StyledLine::new());
    } else {
        // Header + blank already form the separation; keep the healthy local
        // baseline out of the way.
    }

    let Some(state) = &h.agent else {
        lines.push(StyledLine::new());
        return (lines, None);
    };
    let Some(probe) = &state.last else {
        let mut l = StyledLine::new();
        l.push(Seg::new(
            if state.checking {
                "  checking agent state…"
            } else {
                "  no agent data yet · press r"
            },
            Tone::Dim,
        ));
        lines.push(l);
        return (lines, None);
    };
    if let Some(err) = &probe.ssh_error {
        let mut l = StyledLine::new();
        l.push(Seg::new("  ! ", Tone::Red));
        l.push(Seg::new(format!("ssh: {err}"), Tone::Red));
        lines.push(l);
        return (lines, None);
    }

    // Compact facts and key state. The workspace table below already lists
    // every agent, so the board's `agents` summary line is omitted here to
    // save vertical space on small terminals.
    let facts = build_facts(h, cfg, probe);
    lines.extend(wrap_fields(
        "  ",
        vec![("magpie", facts.magpie), ("link", facts.link)],
        width,
    ));
    let mut keyline = StyledLine::new();
    keyline.push(Seg::new("  gateway key  ", Tone::Dim));
    match key_label {
        Some(label) => {
            keyline.push(Seg::new(label, Tone::Accent));
            keyline.push(Seg::new(" (for next Apply)", Tone::Dim));
        }
        None if probe.provider_key_set => {
            keyline.push(Seg::new("set on remote (kept)", Tone::Green));
        }
        None => {
            keyline.push(Seg::new("not set · Apply will ask", Tone::Yellow));
        }
    }
    lines.push(keyline);
    for w in &facts.warnings {
        lines.extend(wrap_warning(w, width));
    }
    lines.push(StyledLine::new());

    // Agent table. The single-line layout is used only when every column
    // (including the full current and apply model names) fits; otherwise each
    // row uses three lines so nothing is pushed off the right edge.
    let default_model = probe.default_model();
    let rows = probe.rows_or_core();
    let name_w = rows
        .iter()
        .map(|r| row_display_name(r).width())
        .max()
        .unwrap_or(0)
        .max(17);
    let current_values: Vec<String> = rows
        .iter()
        .map(|r| r.model.clone().unwrap_or_else(|| "—".into()))
        .collect();
    let apply_texts: Vec<String> = rows
        .iter()
        .map(|row| {
            if !checked.contains(&row.id) {
                return "unchecked · untouched".into();
            }
            let chosen = models.get(&row.id);
            match chosen {
                Some(m) => format!("→ {m}"),
                None => match &default_model {
                    Some(d) => format!("default → {d}"),
                    None => "default (no model until provider exists)".to_string(),
                },
            }
        })
        .collect();
    let prefix_w = 2 + 4 + name_w + 2 + 15 + 2;
    let cw = current_values
        .iter()
        .map(|c| c.width())
        .max()
        .unwrap_or(0)
        .max(13);
    let max_apply = apply_texts.iter().map(|t| t.width()).max().unwrap_or(0);
    let wide = width >= prefix_w + cw + 2 + max_apply;
    if wide {
        let mut hdr = StyledLine::new();
        hdr.push_raw(" ".repeat(2 + 4));
        hdr.push(Seg::new(format!("{:<name_w$}", "agent"), Tone::Dim));
        hdr.push_raw("  ");
        hdr.push(Seg::new(format!("{:<15}", "detected"), Tone::Dim));
        hdr.push_raw("  ");
        hdr.push(Seg::new(format!("{:<cw$}", "current model"), Tone::Dim));
        hdr.push_raw("  ");
        hdr.push(Seg::new("apply", Tone::Dim));
        lines.push(hdr);
    }
    let mut selected_span = None;
    for (i, row) in rows.iter().enumerate() {
        let id = row.id.as_str();
        let is_checked = checked.contains(id);
        let chosen = models.get(id).cloned();
        let apply_text = apply_texts[i].clone();
        let current = current_values[i].clone();
        let start = lines.len();
        let mut l = StyledLine::new();
        l.push_raw("  ");
        l.push(Seg::new(
            if is_checked { "[x] " } else { "[ ] " },
            if is_checked { Tone::Accent } else { Tone::Dim },
        ));
        l.push(Seg::new(
            format!("{:<name_w$}", row_display_name(row)),
            if row.installed {
                Tone::Bold
            } else {
                Tone::Plain
            },
        ));
        l.push(Seg::new("  ", Tone::Faint));
        let det = detected_seg(row);
        if wide {
            l.push(Seg::new(format!("{:<15}", det.text), det.tone));
            l.push_raw("  ");
            l.push(Seg::new(
                format!("{:<cw$}", current),
                if row.model.is_some() {
                    Tone::Plain
                } else {
                    Tone::Dim
                },
            ));
            l.push_raw("  ");
            l.push(Seg::new(
                apply_text.clone(),
                if !is_checked {
                    Tone::Dim
                } else if chosen.is_some() {
                    Tone::Accent
                } else {
                    Tone::Plain
                },
            ));
        } else {
            l.push(det);
        }
        lines.push(l);
        let manual_only = id == "agy" || !crate::agent::is_core_agent(id);
        if !wide {
            let mut cur = StyledLine::new();
            cur.push(Seg::new("        current  ", Tone::Dim));
            cur.push(Seg::new(
                current,
                if row.model.is_some() {
                    Tone::Plain
                } else {
                    Tone::Dim
                },
            ));
            lines.push(cur);
            let mut app = StyledLine::new();
            app.push(Seg::new("        apply    ", Tone::Dim));
            app.push(Seg::new(
                apply_text,
                if !is_checked {
                    Tone::Dim
                } else if chosen.is_some() {
                    Tone::Accent
                } else {
                    Tone::Plain
                },
            ));
            if manual_only && !row.installed {
                app.push(Seg::new(
                    if id == "agy" {
                        "  ·  manual install (agy)"
                    } else {
                        "  ·  manual install"
                    },
                    Tone::Yellow,
                ));
            }
            lines.push(app);
        } else if manual_only && !row.installed {
            let mut note = StyledLine::new();
            note.push(Seg::new(
                format!(
                    "        {} has no automated installer from Magpie; install it manually",
                    row_display_name(row)
                ),
                Tone::Yellow,
            ));
            lines.push(note);
        }
        let end = lines.len();
        if i == selected_agent.min(rows.len().saturating_sub(1)) {
            for line in &mut lines[start..end] {
                render::set_highlight(line, true);
            }
            selected_span = Some((start, end));
        }
    }
    lines.push(StyledLine::new());
    // Key hints live in the shared footer, not in the body. Only the routing
    // fact that the footer has no room for stays here.
    let proxy_note = match usable_proxy_port(h, cfg) {
        Some(p) => format!("network actions proxy-first via 127.0.0.1:{p}, direct fallback"),
        None => "no remote proxy confirmed: actions recheck, else run direct".to_string(),
    };
    lines.extend(wrap_tokens(
        "  ",
        vec![vec![Seg::new(proxy_note, Tone::Dim)]],
        width,
    ));
    clip_lines(&mut lines, width);
    (lines, selected_span)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{parse_agent_probe, AgentState};
    use crate::magpie::MagpieState;
    use crate::proxy::LocalService;

    fn text(l: &StyledLine) -> String {
        l.segs.iter().map(|s| s.text.as_str()).collect()
    }

    fn all_text(lines: &[StyledLine]) -> String {
        lines.iter().map(text).collect::<Vec<_>>().join("\n")
    }

    const PROBE: &str = "\
GL\t34250\t127.0.0.1
GC\t34250\t200\t0.012\t0\t1
GB\t1
GM\t1\t0.1.6896
GP\tpoints\t127.0.0.1:34250
AX\t/h/.local/bin/magpie
AR\tserve
AL\t  Claude Code   mac/auto/demo-fast[1m]  ·  ~/.claude/settings.json
AL\t  Codex   demo-current  ·  ~/.codex/config.toml
AL\t  Pi   CLI not found   ~/.pi/agent/settings.json
AM\tclaude\t0\tClaude Code model mac/auto/demo-fast[1m]
AM\tcodex\t0\tCodex model demo-current
PX\t0\tRemote magpie mac
PV\t  chat       http://127.0.0.1:34250/v1
PV\t  key        sk-…abcd
PV\t  models     2 exposed · fetched 2m ago
PV\t             mac/auto/demo-fast[1m]  DeepSeek
PV\t             mac/group/demo  demo
AD\t1\tactive\t7897\t1
AI\tno
";

    fn usable_proxy(port: u16) -> crate::proxy::ProxyState {
        crate::proxy::ProxyState {
            local: LocalService::missing("p.lab-a".into()),
            remote: crate::proxy::RemoteState {
                last: Some(crate::proxy::RemoteProbe {
                    env_present: true,
                    env_port: Some(port),
                    reach: Reach::Ok {
                        code: 204,
                        latency_ms: 3,
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
        }
    }

    fn healthy_gateways() -> crate::magpie::LocalGateways {
        crate::magpie::LocalGateways {
            checked: true,
            proxy: crate::magpie::LocalGatewayCheck {
                ok: true,
                detail: String::new(),
            },
            magpie: crate::magpie::LocalGatewayCheck {
                ok: true,
                detail: "0.1.6896".into(),
            },
        }
    }

    fn host_with(probe_text: &str) -> Host {
        let mut h = Host::new("lab-a".into());
        let mut st = AgentState::new();
        st.last = Some(parse_agent_probe(probe_text, 34250));
        h.agent = Some(st);
        h.magpie = Some(MagpieState::new(LocalService::missing("m.lab-a".into())));
        h
    }

    #[test]
    fn board_has_one_heading_three_fact_lines_and_conditional_warnings() {
        let cfg = Config {
            net_gateways: healthy_gateways(),
            ..Config::default()
        };
        let mut h = host_with(PROBE);
        h.proxy = Some(usable_proxy(7880));
        let view = build_agent_view(&[h.clone()], &cfg, 140, Some(0));
        let rendered = all_text(&view.lines);
        assert_eq!(rendered.matches("lab-a").count(), 1);
        assert!(rendered.contains("HOST"));
        assert!(rendered.contains("MAGPIE"));
        assert!(rendered.contains("✓ run"));
        assert!(rendered.contains("✓ running 0.1.6896 serve"));
        assert!(rendered.contains("daemon ✓ active"));
        assert!(rendered.contains("✓ :34250 ok 200 12ms"));
        assert!(rendered.contains("mac ✓"));
        assert!(rendered.contains("2 models"));
        assert!(rendered.contains("key ✓ set"));
        assert!(rendered.contains("Claude ✓ mac/auto/demo-fast[1m]"));
        assert!(rendered.contains("Pi ! CLI missing"));
        assert!(rendered.contains("Codex ✓ demo-current"));
        assert!(rendered.contains("agy –"));
        // Linger is a single dim fact; only real extra drift is a warning.
        assert!(rendered.contains("linger off"));
        assert!(!rendered.contains("linger off: service"));
        assert_eq!(rendered.matches("linger off").count(), 1, "{rendered}");
        assert!(rendered.contains("daemon env proxy 127.0.0.1:7897 ≠ current proxy 127.0.0.1:7880"));
    }

    #[test]
    fn board_is_a_compact_matrix_and_hides_healthy_local_baseline() {
        let cfg = Config {
            net_gateways: healthy_gateways(),
            ..Config::default()
        };
        let probe_text = PROBE.replace("7897", "7880").replace("AI\tno", "AI\tyes");
        let mut h = host_with(&probe_text);
        h.proxy = Some(usable_proxy(7880));
        // Wide matrix without an expanded row: header + one row only.
        let board = build_agent(std::slice::from_ref(&h), &cfg, 200);
        assert_eq!(board.len(), 2, "{}", all_text(&board));
        assert!(!all_text(&board).contains("local  proxy"));
        assert!(text(&board[0]).starts_with("  HOST"));
        assert!(text(&board[0]).contains("CHECKED"));
        assert!(text(&board[1]).contains("lab-a"));
        assert!(text(&board[1]).contains("✓ run"));
        assert!(text(&board[1]).contains("✓ ready"));
        // Selected row expands the full facts without repeating the heading.
        let view = build_agent_view(std::slice::from_ref(&h), &cfg, 200, Some(0));
        assert!(view.lines.len() > 2, "{}", all_text(&view.lines));
        let rendered = all_text(&view.lines);
        assert_eq!(rendered.matches("lab-a").count(), 1, "{rendered}");
        assert!(rendered.contains("✓ running 0.1.6896 serve"), "{rendered}");
        assert!(rendered.contains("agents Claude"), "{rendered}");
        assert!(rendered.contains("(2/4)"), "{rendered}");
        // Unchecked local gateways surface the baseline warning row.
        let default_cfg = Config::default();
        let with_local = all_text(&build_agent(std::slice::from_ref(&h), &default_cfg, 200));
        assert!(
            with_local.contains("local  proxy 127.0.0.1:"),
            "{with_local}"
        );
    }

    #[test]
    fn board_rows_are_dense_without_blank_separators() {
        let cfg = Config {
            net_gateways: healthy_gateways(),
            ..Config::default()
        };
        let hosts = vec![host_with(PROBE), host_with(PROBE)];
        let view = build_agent_view(&hosts, &cfg, 140, None);
        assert_eq!(view.lines.len(), 3, "{}", all_text(&view.lines));
    }

    #[test]
    fn board_selection_marks_whole_block_and_drops_heading_only_once() {
        let cfg = Config::default();
        let hosts = vec![host_with(PROBE), host_with(PROBE)];
        let view = build_agent_view(&hosts, &cfg, 140, Some(1));
        let (start, end) = view.selected.unwrap();
        assert!(start > 0);
        assert!(text(&view.lines[start]).starts_with("▸ "));
        for l in &view.lines[start..end] {
            assert!(l.highlight);
        }
        let rendered = all_text(&view.lines);
        assert_eq!(rendered.matches("lab-a").count(), 2);
    }

    #[test]
    fn workspace_checkboxes_start_unchecked_and_selection_does_not_alter_remote_state() {
        let cfg = Config::default();
        let h = host_with(PROBE);
        let checked = HashSet::new();
        let models = HashMap::new();
        let (lines, sel) = build_workspace_agent(
            &h,
            &cfg,
            120,
            WorkspaceTab::Agent,
            0,
            &checked,
            &models,
            None,
        );
        let rendered = all_text(&lines);
        assert!(!rendered.contains("[x]"));
        assert_eq!(rendered.matches("[ ]").count(), 4);
        assert!(rendered.contains("Claude Code"));
        assert!(rendered.contains("[ ] agy"));
        // This probe has no extra `magpie ls` rows, so only the core four
        // appear; dynamically detected rows are covered separately.
        assert!(!rendered.contains("OpenCode"));
        assert!(rendered.contains("[agent]"));
        assert!(rendered.contains("net"));
        let (start, end) = sel.unwrap();
        assert!(text(&lines[start]).starts_with("▸ "));
        assert!(text(&lines[start]).contains("[ ] Claude Code"));
        assert_eq!(end - start, 1);
        assert!(rendered.contains("unchecked · untouched"));
        assert!(!rendered.contains("default → mac/auto/demo-fast[1m]"));
        assert!(rendered.contains("set on remote (kept)"));
        assert!(rendered.contains("no remote proxy confirmed: actions recheck, else run direct"));
        let mut with_proxy = h.clone();
        with_proxy.proxy = Some(usable_proxy(7897));
        let (plines, _) = build_workspace_agent(
            &with_proxy,
            &cfg,
            140,
            WorkspaceTab::Agent,
            0,
            &checked,
            &models,
            None,
        );
        assert!(all_text(&plines).contains("proxy-first via 127.0.0.1:7897, direct fallback"));
    }

    #[test]
    fn workspace_checked_models_key_and_narrow_layout() {
        let cfg = Config::default();
        let h = host_with(&PROBE.replace("AI\tno", "AI\tyes"));
        let mut checked = HashSet::new();
        checked.insert("claude".to_string());
        checked.insert("pi".to_string());
        let mut models = HashMap::new();
        models.insert("pi".to_string(), "mac/group/demo".to_string());
        let (lines, sel) = build_workspace_agent(
            &h,
            &cfg,
            70,
            WorkspaceTab::Agent,
            1,
            &checked,
            &models,
            Some("new key 'lab-a' on this Mac"),
        );
        let rendered = all_text(&lines);
        assert!(rendered.contains("[x] Claude Code"));
        assert!(rendered.contains("[x] Pi"));
        assert!(!rendered.contains("[ ] Claude"));
        assert!(rendered.contains("apply    → mac/group/demo"));
        assert!(rendered.contains("current  —") || rendered.contains("current  magpie/"));
        assert!(rendered.contains("new key 'lab-a' on this Mac"));
        let (start, end) = sel.unwrap();
        // Narrow layout spans three lines (main + current + apply).
        assert_eq!(end - start, 3);
        assert!(text(&lines[start]).starts_with("▸ "));
        assert!(text(&lines[start]).contains("[x] Pi"));
    }

    #[test]
    fn extra_magpie_ls_harnesses_appear_on_board_and_workspace() {
        let cfg = Config::default();
        let probe_text = format!(
            "{PROBE}AL\t  OpenCode   magpie/auto/demo  ·  effort —  ~/.config/opencode/opencode.jsonc\n\
             AL\t  VS Code   —   ~/Library/Application Support/Code/User/settings.json\n"
        );
        let h = host_with(&probe_text);
        let board = all_text(&build_agent_view(std::slice::from_ref(&h), &cfg, 160, Some(0)).lines);
        assert!(board.contains("OpenCode ✓ magpie/auto/demo"), "{board}");
        assert!(board.contains("VS Code ✓ —"), "{board}");
        assert!(board.contains("4/6"), "{board}");

        let checked = HashSet::new();
        let models = HashMap::new();
        let (lines, sel) = build_workspace_agent(
            &h,
            &cfg,
            140,
            WorkspaceTab::Agent,
            4,
            &checked,
            &models,
            None,
        );
        let rendered = all_text(&lines);
        assert_eq!(rendered.matches("[ ]").count(), 6, "{rendered}");
        assert!(rendered.contains("[ ] OpenCode"), "{rendered}");
        assert!(rendered.contains("[ ] VS Code"), "{rendered}");
        let (start, end) = sel.unwrap();
        assert!(text(&lines[start]).starts_with("▸ "), "{rendered}");
        assert!(text(&lines[start]).contains("[ ] OpenCode"), "{rendered}");
        assert_eq!(end - start, 1);
        for l in &lines {
            assert!(line_width(l) <= 140);
        }
        for w in [60usize, 100] {
            let (narrow, _) =
                build_workspace_agent(&h, &cfg, w, WorkspaceTab::Agent, 5, &checked, &models, None);
            let narrow_text = all_text(&narrow);
            assert!(narrow_text.contains("[ ] OpenCode"), "{narrow_text}");
            assert!(narrow_text.contains("[ ] VS Code"), "{narrow_text}");
            for l in &narrow {
                assert!(
                    line_width(l) <= w,
                    "w={w} width={}: {:?}",
                    line_width(l),
                    text(l)
                );
            }
        }
    }

    #[test]
    fn antigravity_rows_display_only_as_agy_in_board_and_workspace() {
        let cfg = Config::default();
        let probe_text = format!(
            "{PROBE}AL\t  Antigravity CLI   —  ·  effort —  ~/.gemini/antigravity-cli/settings.json\n\
             AL\t  Antigravity   —  ·  effort —  ~/.antigravity/settings.json\n"
        );
        let h = host_with(&probe_text);
        let board = all_text(&build_agent_view(std::slice::from_ref(&h), &cfg, 160, Some(0)).lines);
        assert!(board.contains("agy"), "{board}");
        assert!(!board.contains("Antigravity"), "{board}");
        let (lines, _) = build_workspace_agent(
            &h,
            &cfg,
            140,
            WorkspaceTab::Agent,
            3,
            &HashSet::new(),
            &HashMap::new(),
            None,
        );
        let rendered = all_text(&lines);
        assert!(rendered.contains("[ ] agy"), "{rendered}");
        assert!(!rendered.contains("Antigravity"), "{rendered}");
        assert_eq!(rendered.matches("[ ]").count(), 4, "{rendered}");
    }

    #[test]
    fn workspace_handles_missing_probe_and_ssh_error() {
        let cfg = Config::default();
        let mut h = Host::new("lab-a".into());
        h.agent = Some(AgentState::new());
        let (lines, sel) = build_workspace_agent(
            &h,
            &cfg,
            100,
            WorkspaceTab::Agent,
            0,
            &HashSet::new(),
            &HashMap::new(),
            None,
        );
        assert!(all_text(&lines).contains("no agent data yet"));
        assert!(sel.is_none());
        let mut h2 = Host::new("lab-b".into());
        let mut st = AgentState::new();
        let mut p = parse_agent_probe(PROBE, 34250);
        p.ssh_error = Some("timed out".into());
        st.last = Some(p);
        h2.agent = Some(st);
        let view = build_agent_view(&[h2], &cfg, 120, Some(0));
        assert!(all_text(&view.lines).contains("ssh: timed out"));
    }

    fn line_width(l: &StyledLine) -> usize {
        l.segs.iter().map(Seg::width).sum()
    }

    #[test]
    fn board_and_workspace_show_local_gateway_baseline_once() {
        let cfg = Config::default();
        let h = host_with(PROBE);
        let board = all_text(&build_agent(std::slice::from_ref(&h), &cfg, 140));
        assert_eq!(board.matches("local  proxy ").count(), 1, "{board}");
        assert!(board.contains("magpie 127.0.0.1:"), "{board}");

        let checked = HashSet::new();
        let models = HashMap::new();
        let (lines, _) = build_workspace_agent(
            &h,
            &cfg,
            140,
            WorkspaceTab::Agent,
            0,
            &checked,
            &models,
            None,
        );
        let rendered = all_text(&lines);
        assert_eq!(rendered.matches("local  proxy ").count(), 1, "{rendered}");
        assert!(rendered.contains("magpie 127.0.0.1:"), "{rendered}");
        // The workspace table supersedes the board's agents summary line.
        assert!(!rendered.contains("agents Claude"), "{rendered}");
        assert!(rendered.contains("[ ] Claude Code"), "{rendered}");
    }

    #[test]
    fn legend_adapts_to_width_without_overflow() {
        for w in [40usize, 60, 80, 100, 120] {
            let l = agent_legend_for(w);
            assert!(
                line_width(&l) <= w,
                "w={w} width={} {:?}",
                line_width(&l),
                text(&l)
            );
            let t = text(&l);
            assert!(t.contains("provider ready"), "w={w}: {t}");
        }
        let compact = text(&agent_legend_for(80));
        assert!(compact.contains("workspace (a/n)"), "{compact}");
        assert!(!compact.contains("needs attention"), "{compact}");
        let full = text(&agent_legend_for(120));
        assert!(full.contains("needs attention"), "{full}");
        assert!(full.contains("opens host workspace"), "{full}");
        assert!(full.contains("a agent · n net"), "{full}");
    }

    #[test]
    fn board_and_workspace_never_exceed_terminal_width() {
        let cfg = Config::default();
        let long_model =
            "mac/group/extremely-long-model-name-for-ultra-wide-context-experiments-demo-2026";
        let long_probe = PROBE
            .replace("mac/auto/demo-fast[1m]", long_model)
            .replace("mac/group/demo", long_model);
        let h = host_with(&long_probe);
        let mut checked = HashSet::new();
        checked.insert("claude".to_string());
        let mut models = HashMap::new();
        models.insert("pi".to_string(), long_model.to_string());
        for w in [60usize, 80, 100, 120] {
            let view = build_agent_view(&[h.clone(), h.clone()], &cfg, w, Some(0));
            assert!(!view.lines.is_empty());
            for l in &view.lines {
                assert!(
                    line_width(l) <= w,
                    "board w={w} line width {}: {:?}",
                    line_width(l),
                    text(l)
                );
            }
            let (lines, sel) = build_workspace_agent(
                &h,
                &cfg,
                w,
                WorkspaceTab::Agent,
                0,
                &checked,
                &models,
                Some("new key 'lab-a' on this Mac"),
            );
            assert!(sel.is_some());
            for l in &lines {
                assert!(
                    line_width(l) <= w,
                    "workspace w={w} line width {}: {:?}",
                    line_width(l),
                    text(l)
                );
            }
        }
    }
}

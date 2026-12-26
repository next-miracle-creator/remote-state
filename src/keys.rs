// Single source of truth for key hints. Footers and the `?` help overlay all
// render from these tables so an action cannot be advertised in one place and
// silently omitted from another.

use unicode_width::UnicodeWidthStr;

use crate::agent_ui::WorkspaceTab;
use crate::model::View;
use crate::render::{Seg, StyledLine, Tone};

#[derive(Clone, Debug)]
pub struct Hint {
    pub key: String,
    pub label: String,
    /// Shown on narrow terminals when the full footer does not fit.
    pub primary: bool,
}

impl Hint {
    pub fn new(key: &str, label: &str) -> Hint {
        Hint {
            key: key.to_string(),
            label: label.to_string(),
            primary: false,
        }
    }

    pub fn primary(key: &str, label: &str) -> Hint {
        Hint {
            key: key.to_string(),
            label: label.to_string(),
            primary: true,
        }
    }
}

pub fn format_hints(hints: &[Hint], primary_only: bool) -> String {
    hints
        .iter()
        .filter(|h| !primary_only || h.primary)
        .map(|h| format!("{} {}", h.key, h.label).trim().to_string())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn common_workspace() -> Vec<Hint> {
    vec![
        Hint::primary("Tab/←→", "switch"),
        Hint::primary("Esc", "back"),
        Hint::new("1-5", "section"),
        Hint::new("r", "refresh"),
        Hint::primary("?", "help"),
    ]
}

/// Tab-specific actions, shared by the footer and the contextual help.
pub fn workspace_action_hints(tab: WorkspaceTab, extra: &[Hint]) -> Vec<Hint> {
    let mut out: Vec<Hint> = Vec::new();
    match tab {
        WorkspaceTab::Overview => {
            out.push(Hint::primary("g", "gpu"));
            out.push(Hint::primary("d", "data"));
            out.push(Hint::primary("n", "net"));
            out.push(Hint::primary("a", "agent"));
        }
        WorkspaceTab::Gpu => {
            out.push(Hint::primary("s", "sort"));
            out.push(Hint::primary("+/-", "need"));
            out.push(Hint::new("[ ]", "total"));
        }
        WorkspaceTab::Data => {
            out.push(Hint::new("↑↓", "scroll"));
        }
        WorkspaceTab::Net => {
            out.push(Hint::primary("↑↓", "channel"));
            out.push(Hint::primary("i/Enter", "ensure"));
            out.push(Hint::new("s", "stop"));
            out.push(Hint::new("u", "uninstall"));
        }
        WorkspaceTab::Agent => {
            out.push(Hint::primary("↑↓", "agent"));
            out.push(Hint::primary("Space", "check"));
            out.push(Hint::primary("m", "model"));
            out.push(Hint::primary("a", "Apply"));
            out.push(Hint::new("k", "gateway key"));
            out.push(Hint::primary("p", "harness proxy"));
            out.push(Hint::primary("t", "Magpie TUI"));
            out.push(Hint::new("u", "update Magpie"));
            out.push(Hint::new("i", "install interactive"));
        }
    }
    out.extend_from_slice(extra);
    out
}

/// Hints for one workspace tab.
pub fn workspace_hints(tab: WorkspaceTab, extra: &[Hint]) -> Vec<Hint> {
    let mut out = workspace_action_hints(tab, extra);
    out.extend(common_workspace());
    out
}

/// Full help sections for the current context. Each entry is `(key, meaning)`.
pub fn help_shell() -> Vec<(String, String)> {
    vec![
        (
            "q".into(),
            "fully quit the app from any page (except while typing in a text field or secret; ? is literal there too)".into(),
        ),
        (
            "Esc".into(),
            "go back one page/modal; on the root page it quits like q".into(),
        ),
        (
            "?".into(),
            "toggle this help outside text inputs; PgUp/PgDn scroll any modal or help".into(),
        ),
        (
            "/".into(),
            "filter by alias, hostname, GPU model or mount".into(),
        ),
        (
            "Ctrl-C".into(),
            "copy the smallest visible page as plain text (topmost modal/help, else current workspace tab or view)".into(),
        ),
        (
            "↑↓ / PgUp PgDn".into(),
            "move selection or scroll the current view".into(),
        ),
    ]
}

pub fn help_view(view: View, free_rank: bool, extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut rows = match view {
        View::All | View::Gpu | View::Data => {
            let mut v = vec![
                (
                    "↑↓ / Enter".into(),
                    "select a host; Enter opens its workspace".into(),
                ),
                ("s".into(), "toggle card order (name / free VRAM)".into()),
                ("+ / -".into(), "per-card free-VRAM need, 20G steps".into()),
                ("] / [".into(), "per-host total need, 20G steps".into()),
            ];
            if view == View::Gpu && free_rank {
                v.clear();
                v.push((
                    "↑↓ / PgUp PgDn".into(),
                    "scroll the ranked card list".into(),
                ));
                v.push((
                    "+ / -".into(),
                    "change the free-VRAM need; ranking updates".into(),
                ));
            }
            v
        }
        View::Net => vec![
            ("↑↓".into(), "select one (host, channel) row".into()),
            (
                "i / Enter".into(),
                "ensure/repair the selected channel".into(),
            ),
            ("s".into(), "stop the selected channel".into()),
            ("u".into(), "uninstall the selected channel".into()),
            (
                "r".into(),
                "reread local LaunchAgents and recheck remotely".into(),
            ),
        ],
        View::Agent => vec![
            (
                "↑↓ / Enter".into(),
                "select host; Enter opens the host workspace".into(),
            ),
            (
                "a / n".into(),
                "open the same workspace at agent / net".into(),
            ),
            ("r".into(), "re-probe agent state".into()),
        ],
        View::Custom(_) => Vec::new(),
    };
    rows.extend_from_slice(extra);
    rows
}

pub fn help_workspace(tab: WorkspaceTab, extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    match tab {
        WorkspaceTab::Overview => {
            v.push((
                "g / d / n / a".into(),
                "jump to gpu / data / net / agent section".into(),
            ));
        }
        WorkspaceTab::Gpu => {
            v.push(("s".into(), "toggle card order (name / free VRAM)".into()));
            v.push(("+ / -".into(), "per-card need, 20G steps".into()));
            v.push(("] / [".into(), "per-host total need, 20G steps".into()));
        }
        WorkspaceTab::Data => {
            v.push((
                "↑↓ / PgUp PgDn".into(),
                "scroll mounts and layout labels".into(),
            ));
        }
        WorkspaceTab::Net => {
            v.push(("↑↓".into(), "select proxy or magpie channel".into()));
            v.push(("i / Enter".into(), "ensure/repair selected channel".into()));
            v.push(("s".into(), "stop selected channel".into()));
            v.push(("u".into(), "uninstall selected channel".into()));
        }
        WorkspaceTab::Agent => {
            v.push(("↑↓".into(), "select agent row".into()));
            v.push((
                "Space".into(),
                "toggle checkbox for the next Apply (transient)".into(),
            ));
            v.push(("m".into(), "choose model for the selected agent".into()));
            v.push((
                "a / Enter".into(),
                "Apply: only checked rows are wired".into(),
            ));
            v.push(("k".into(), "gateway key menu for the next Apply".into()));
            v.push((
                "p".into(),
                "read-only harness proxy panel for Codex/agy/Claude".into(),
            ));
            v.push(("t".into(), "open Magpie TUI on the host".into()));
            v.push(("u".into(), "update Magpie on the host".into()));
            v.push((
                "i".into(),
                "run the selected core agent's official installer in a framed remote terminal so prompts can be answered (failed installs can also be retried with i from the Apply report)".into(),
            ));
        }
    }
    v.extend_from_slice(extra);
    v
}

pub fn help_glyphs() -> Vec<(String, String)> {
    vec![
        ("✓".into(), "usable / configured / ok".into()),
        ("!".into(), "warning or partial; needs attention".into()),
        ("✗".into(), "failed / unreachable".into()),
        (
            "?".into(),
            "unchecked or unknown (for example login state)".into(),
        ),
        (
            "–".into(),
            "not installed / not configured / not applicable".into(),
        ),
        ("off".into(), "service installed but stopped".into()),
        (
            "retrying".into(),
            "LaunchAgent exited non-zero and launchd is retrying it".into(),
        ),
        (
            "stale".into(),
            "last check is older than expected or a refresh failed".into(),
        ),
    ]
}

/// Ready-to-render help lines for the `?` overlay, including current-context
/// keys, glyph vocabulary, shared keys and thresholds.
pub fn help_lines(
    view: View,
    free_rank: bool,
    tab: Option<WorkspaceTab>,
    extra: &[(String, String)],
    width: usize,
) -> Vec<StyledLine> {
    let mut lines: Vec<StyledLine> = Vec::new();
    let section = |title: &str, rows: Vec<(String, String)>, lines: &mut Vec<StyledLine>| {
        lines.push(StyledLine::new());
        let mut h = StyledLine::new();
        h.push(Seg::new(title, Tone::Accent));
        lines.push(h);
        let key_w = rows
            .iter()
            .map(|(k, _)| unicode_width::UnicodeWidthStr::width(k.as_str()))
            .max()
            .unwrap_or(0)
            .min(26);
        for (key, meaning) in rows {
            let ki = key.width().min(key_w);
            let pad = key_w.saturating_sub(ki);
            let mut l = StyledLine::new();
            l.push_raw("  ");
            l.push(Seg::new(key, Tone::Accent));
            l.push_raw(" ".repeat(pad + 2));
            let body = meaning;
            let used = 2 + key_w + 2;
            if used + unicode_width::UnicodeWidthStr::width(body.as_str()) <= width {
                l.push(Seg::new(body, Tone::Plain));
                lines.push(l);
            } else {
                // Simple word wrap under the meaning column.
                let cont = " ".repeat(used);
                let mut cur = l;
                let mut cur_w = used;
                let mut first = true;
                for word in body.split_whitespace() {
                    let ww = unicode_width::UnicodeWidthStr::width(word);
                    if !first && cur_w + 1 + ww > width {
                        lines.push(cur);
                        cur = StyledLine::new();
                        cur.push_raw(cont.clone());
                        cur_w = used;
                        first = true;
                    }
                    if !first {
                        cur.push_raw(" ");
                        cur_w += 1;
                    }
                    cur.push(Seg::new(word, Tone::Plain));
                    cur_w += ww;
                    first = false;
                }
                lines.push(cur);
            }
        }
    };
    let title = if tab.is_some() {
        "host workspace keys"
    } else {
        "fleet keys"
    };
    let mut ctx = help_view(view, free_rank, extra);
    if let Some(t) = tab {
        ctx = help_workspace(t, extra);
    }
    section(title, ctx, &mut lines);
    section("shared keys", help_shell(), &mut lines);
    section("glyphs and state words", help_glyphs(), &mut lines);
    section(
        "colour thresholds",
        vec![
            (
                "util".into(),
                "<10% green · 10–75% yellow · >75% red".into(),
            ),
            (
                "vram used".into(),
                "<80% green · 80–89% yellow · ≥90% red".into(),
            ),
            ("disk".into(), ">=90% is a red alert; 80–89% yellow".into()),
            ("temp".into(), ">=85°C red · >=75°C yellow".into()),
        ],
        &mut lines,
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_text(lines: &[StyledLine]) -> String {
        lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn workspace_hints_share_the_agent_proxy_and_install_actions() {
        let agent = workspace_hints(WorkspaceTab::Agent, &[]);
        let agent_text = format_hints(&agent, false);
        assert!(agent_text.contains("p harness proxy"), "{agent_text}");
        assert!(agent_text.contains("Space check"), "{agent_text}");
        assert!(agent_text.contains("a Apply"), "{agent_text}");
        assert!(agent_text.contains("k gateway key"), "{agent_text}");
        assert!(agent_text.contains("i install interactive"), "{agent_text}");
        assert!(agent_text.contains("Esc back"), "{agent_text}");
        assert!(agent_text.contains("? help"), "{agent_text}");

        let ov = format_hints(&workspace_hints(WorkspaceTab::Overview, &[]), false);
        assert!(ov.contains("g gpu"), "{ov}");
        assert!(ov.contains("a agent"), "{ov}");
        assert!(ov.contains("r refresh"), "{ov}");
    }

    #[test]
    fn help_overlay_lists_the_same_keys_as_the_footer_and_action_row() {
        let lines = help_lines(View::Agent, false, Some(WorkspaceTab::Agent), &[], 76);
        let text = all_text(&lines);
        for needle in [
            "host workspace keys",
            "harness proxy",
            "Apply",
            "gateway key",
            "open Magpie TUI",
            "shared keys",
            "glyphs and state words",
            "colour thresholds",
            "unknown",
            "stale",
            "not configured",
        ] {
            assert!(text.contains(needle), "missing {needle:?}:\n{text}");
        }
        for line in &lines {
            let w: usize = line.segs.iter().map(Seg::width).sum();
            assert!(w <= 76, "width {w}: {line:?}");
        }
        let ov = all_text(&help_lines(
            View::All,
            false,
            Some(WorkspaceTab::Overview),
            &[],
            76,
        ));
        assert!(ov.contains("jump to gpu"), "{ov}");
        let net = all_text(&help_lines(View::Net, false, None, &[], 76));
        assert!(net.contains("fleet keys"), "{net}");
        assert!(net.contains("ensure"), "{net}");
        assert!(net.contains("fully quit"), "{net}");
        assert!(net.contains("smallest visible page"), "{net}");
        assert!(net.contains("go back one page"), "{net}");
    }
}

// Shared age, freshness and derived host-readiness helpers.
//
// Nothing here introduces a desired-state policy: every field is derived from
// the same read-only probes the individual views already render. The readiness
// line exists only to answer "can this host take work right now, and if not
// which layer should I open?" without making the user assemble four tabs.

use chrono::{Local, NaiveTime, Timelike};
use unicode_width::UnicodeWidthStr;

use crate::cli::Config;
use crate::magpie::ProviderCheck;
use crate::model::Host;
use crate::proxy::{Health, Reach};
use crate::render::{Seg, StyledLine, Tone};

/// Seconds since a local `HH:MM:SS` timestamp. Wraps across midnight; callers
/// treat a timestamp from the future (after wrap) as a full day minus delta.
pub fn age_secs_from_hms(at: &str, now: NaiveTime) -> Option<u64> {
    let t = NaiveTime::parse_from_str(at.trim(), "%H:%M:%S").ok()?;
    let now_s = now.num_seconds_from_midnight() as i64;
    let at_s = t.num_seconds_from_midnight() as i64;
    let mut d = now_s - at_s;
    if d < 0 {
        d += 24 * 3600;
    }
    Some(d as u64)
}

pub fn age_text(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Age of an `HH:MM:SS` timestamp relative to now, plus the stale flag. The
/// timeout is deliberately generous: age indicates staleness, it is not a
/// countdown.
pub fn hms_age(at: &str, stale_after_secs: u64) -> Option<(String, bool)> {
    let age = age_secs_from_hms(at, Local::now().time())?;
    Some((age_text(age), age > stale_after_secs))
}

/// `checked 4s ago` / `checked 4s ago · stale`, always relative to a local
/// timestamp string. Returns `None` for empty/invalid timestamps.
pub fn checked_ago(at: Option<&str>, stale_after_secs: u64) -> Option<(String, Tone)> {
    let at = at?.trim();
    if at.is_empty() || at == "–" {
        return None;
    }
    let (age, stale) = hms_age(at, stale_after_secs)?;
    let text = format!("checked {at} ({age} ago)");
    let tone = if stale { Tone::Yellow } else { Tone::Dim };
    Some((
        if stale {
            format!("{text} · stale")
        } else {
            text
        },
        tone,
    ))
}

/// Age of the last successful host resource sample.
pub fn host_sampled_ago(h: &Host, cfg: &Config) -> Option<(String, Tone)> {
    let sampled = h.sampled_at?;
    let secs = sampled.elapsed().as_secs();
    let stale_after = cfg.probe_interval_secs().saturating_mul(2).max(15);
    let stale = secs > stale_after;
    Some((
        if stale {
            format!("{} ago · stale", age_text(secs))
        } else {
            format!("{} ago", age_text(secs))
        },
        if stale { Tone::Yellow } else { Tone::Dim },
    ))
}

/// Wrap one labelled field with hanging indentation. Text is tokenized at
/// spaces so words like `GPU 1` stay together; only tokens wider than a line
/// (URLs, model ids) are hard-split.
pub fn wrap_labelled(label: &str, segs: Vec<Seg>, width: usize) -> Vec<StyledLine> {
    let prefix = format!("  {label:<9}");
    let cont = " ".repeat(prefix.width());
    let budget = width.max(prefix.width() + 8);
    let max_token = budget.saturating_sub(prefix.width()).max(1);
    let mut out: Vec<StyledLine> = Vec::new();
    let mut cur = StyledLine::new();
    cur.push(Seg::new(prefix.clone(), Tone::Dim));
    let mut cur_w = prefix.width();
    let mut started = false;

    for seg in segs {
        for token in seg.text.split_inclusive(' ') {
            let tw = UnicodeWidthStr::width(token);
            let pieces: Vec<String> = if tw <= max_token {
                vec![token.to_string()]
            } else {
                let mut parts = Vec::new();
                let mut buf = String::new();
                let mut w = 0usize;
                for ch in token.chars() {
                    let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if w + cw > max_token && !buf.is_empty() {
                        parts.push(std::mem::take(&mut buf));
                        w = 0;
                    }
                    buf.push(ch);
                    w += cw;
                }
                if !buf.is_empty() {
                    parts.push(buf);
                }
                parts
            };
            for piece in pieces {
                let piece = if !started {
                    piece.trim_start().to_string()
                } else {
                    piece
                };
                if piece.is_empty() {
                    continue;
                }
                let pw = UnicodeWidthStr::width(piece.as_str());
                if started && cur_w + pw > budget {
                    out.push(std::mem::take(&mut cur));
                    cur.push(Seg::new(cont.clone(), Tone::Dim));
                    cur_w = cont.width();
                }
                cur.push(Seg::new(piece, seg.tone));
                cur_w += pw;
                started = true;
            }
        }
    }
    if started || out.is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ready,
    Degraded,
}

impl Verdict {
    pub fn word(&self) -> &'static str {
        match self {
            Verdict::Ready => "ready",
            Verdict::Degraded => "degraded",
        }
    }

    pub fn tone(&self) -> Tone {
        match self {
            Verdict::Ready => Tone::Green,
            Verdict::Degraded => Tone::Yellow,
        }
    }
}

fn health_glyph(h: Health) -> (&'static str, Tone) {
    match h {
        Health::Ok => ("✓", Tone::Green),
        Health::Warn => ("!", Tone::Yellow),
        Health::Fail => ("✗", Tone::Red),
        Health::Unchecked => ("?", Tone::Dim),
        Health::Stopped => ("off", Tone::Yellow),
        Health::Missing => ("–", Tone::Dim),
    }
}

fn reach_glyph(reach: &Reach) -> (&'static str, Tone) {
    match reach {
        Reach::Ok { .. } => ("✓", Tone::Green),
        Reach::Timeout | Reach::Failed(_) => ("✗", Tone::Red),
        Reach::Unchecked => ("?", Tone::Dim),
    }
}

pub struct Readiness {
    /// Content after the `status` label; callers wrap with `wrap_labelled`.
    pub segs: Vec<Seg>,
    pub warnings: Vec<String>,
}

fn sep(line: &mut Vec<Seg>) {
    if !line.is_empty() {
        line.push(Seg::new(" · ", Tone::Faint));
    }
}

/// Derive a compact, honest status line from the facts already in `Host`.
/// Unknown login/quota state is shown explicitly (`login ?`) instead of being
/// folded into a green check.
pub fn host_readiness(h: &Host, cfg: &Config) -> Readiness {
    let mut line = Vec::<Seg>::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut degraded = false;

    if !h.online {
        let (word, tone) = if !h.tried {
            ("checking", Tone::Dim)
        } else if h
            .error
            .as_deref()
            .is_some_and(|e| e.contains("keeping last sample"))
        {
            ("stale", Tone::Yellow)
        } else {
            ("offline", Tone::Red)
        };
        let mut segs = vec![Seg::new(word, tone)];
        if let Some(err) = &h.error {
            segs.push(Seg::new(" · ", Tone::Faint));
            segs.push(Seg::new(
                err.clone(),
                if h.tried { Tone::Red } else { Tone::Dim },
            ));
        }
        return Readiness { segs, warnings };
    }

    // Capacity / utilization. "idle" is the utilization signal alone; a
    // nearly-full card is still idle here and its memory shows separately.
    let n = if h.gpu_capacity_known() {
        h.gpus.len()
    } else {
        0
    };
    let idle = h.idle_gpus();
    if n > 0 {
        sep(&mut line);
        line.push(Seg::new(
            format!("{idle}/{n} idle"),
            if idle > 0 { Tone::Green } else { Tone::Yellow },
        ));
    }
    let disk_alerts = h.fs.iter().filter(|f| f.pct() >= 90).count();
    if disk_alerts > 0 {
        degraded = true;
        sep(&mut line);
        line.push(Seg::new(format!("disk ≥90% on {disk_alerts}"), Tone::Red));
        warnings.push(format!("{disk_alerts} filesystem(s) are at or above 90%"));
    } else if !h.fs.is_empty() {
        sep(&mut line);
        line.push(Seg::new("disk ok", Tone::Dim));
    }
    sep(&mut line);

    // Independent network channels. A missing optional service is not a
    // failure; installed-but-broken or warning states are.
    for (i, channel) in crate::net::NetChannel::ALL.iter().enumerate() {
        if i > 0 {
            line.push(Seg::new(" ", Tone::Faint));
        }
        let health = match channel {
            crate::net::NetChannel::Proxy => h
                .proxy
                .as_ref()
                .map(|s| s.health(&cfg.local.proxy))
                .unwrap_or(Health::Missing),
            crate::net::NetChannel::Magpie => h
                .magpie
                .as_ref()
                .map(|s| s.health(&cfg.local.magpie, &h.alias))
                .unwrap_or(Health::Missing),
        };
        let (glyph, tone) = health_glyph(health);
        line.push(Seg::new(format!("{} ", channel.label()), Tone::Dim));
        line.push(Seg::new(glyph, tone));
        if matches!(health, Health::Fail | Health::Warn | Health::Stopped) {
            degraded = true;
            warnings.push(format!("{} channel: {}", channel.label(), health.as_str()));
        }
    }
    sep(&mut line);

    // Agent gateway readiness, when the agent probe has run.
    let mut agents_summary: Option<String> = None;
    match h.agent.as_ref().and_then(|s| s.last.as_ref()) {
        None => {
            line.push(Seg::new("gateway ", Tone::Dim));
            line.push(Seg::new("?", Tone::Dim));
        }
        Some(probe) if probe.ssh_error.is_some() => {
            degraded = true;
            line.push(Seg::new("gateway ", Tone::Dim));
            line.push(Seg::new("✗", Tone::Red));
            warnings.push(format!(
                "agent probe failed: {}",
                probe.ssh_error.as_deref().unwrap_or("ssh error")
            ));
        }
        Some(probe) => {
            if !probe.installed() {
                line.push(Seg::new("gateway ", Tone::Dim));
                line.push(Seg::new("–", Tone::Dim));
            } else if probe.magpie.remote_ready()
                && probe.provider_key_set
                && !probe.provider_models.is_empty()
            {
                line.push(Seg::new("gateway ", Tone::Dim));
                line.push(Seg::new("✓", Tone::Green));
            } else if probe.magpie.remote_ready() {
                degraded = true;
                // Provider/key/model details are shown in the Agent tab.
                let why = if !probe.provider_key_set {
                    "key unset"
                } else if probe.provider_models.is_empty() {
                    "0 models"
                } else {
                    "not ready"
                };
                line.push(Seg::new("gateway ", Tone::Dim));
                line.push(Seg::new(format!("! {why}"), Tone::Yellow));
                warnings.push(format!("gateway is not ready: {why}"));
            } else {
                degraded = true;
                let why = if !probe.running() {
                    "magpie stopped"
                } else if matches!(probe.provider, ProviderCheck::Missing) {
                    "mac provider missing"
                } else if let ProviderCheck::Mismatch(_) = probe.provider {
                    "mac provider mismatch"
                } else {
                    "not ready"
                };
                line.push(Seg::new("gateway ", Tone::Dim));
                line.push(Seg::new(format!("! {why}"), Tone::Yellow));
                warnings.push(format!("gateway is not ready: {why}"));
            }
            let rows = probe.rows_or_core();
            let detected = rows.iter().filter(|r| r.installed).count();
            agents_summary = Some(format!("{detected}/{}", rows.len()));
            let (glyph, tone) = reach_glyph(&probe.magpie.reach);
            line.push(Seg::new(" · link ", Tone::Dim));
            line.push(Seg::new(glyph, tone));
            if matches!(probe.magpie.reach, Reach::Timeout | Reach::Failed(_)) {
                degraded = true;
                warnings.push("tunnel link to the gateway is unreachable".into());
            }
        }
    }
    if let Some(summary) = agents_summary {
        line.push(Seg::new(" · agents ", Tone::Dim));
        line.push(Seg::new(summary, Tone::Plain));
        // The probe knows whether a CLI/model is configured, not whether the
        // subscription is currently signed in or has quota. Say so.
        line.push(Seg::new(" · login ", Tone::Dim));
        line.push(Seg::new("?", Tone::Dim));
    }
    if let Some((age, tone)) = host_sampled_ago(h, cfg) {
        line.push(Seg::new(" · sampled ", Tone::Dim));
        line.push(Seg::new(age, tone));
    }

    let verdict = if degraded {
        Verdict::Degraded
    } else {
        Verdict::Ready
    };
    let mut segs = vec![
        Seg::new(verdict.word(), verdict.tone()),
        Seg::new(" · ", Tone::Faint),
    ];
    segs.extend(line);
    Readiness { segs, warnings }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Config;
    use crate::proxy::{LocalService, LocalStatus, ProxyState};
    use chrono::Duration;

    fn plain(lines: &[StyledLine]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect()
    }

    #[test]
    fn ages_wrap_across_midnight_and_text_units() {
        let now = NaiveTime::from_hms_opt(0, 0, 5).unwrap();
        assert_eq!(age_secs_from_hms("23:59:50", now), Some(15));
        assert_eq!(age_secs_from_hms("00:00:00", now), Some(5));
        assert_eq!(age_secs_from_hms("bad", now), None);
        assert_eq!(age_text(0), "0s");
        assert_eq!(age_text(59), "59s");
        assert_eq!(age_text(60), "1m");
        assert_eq!(age_text(3599), "59m");
        assert_eq!(age_text(3600), "1h");
        assert_eq!(age_text(86_400), "1d");
    }

    #[test]
    fn checked_ago_marks_stale_data_and_ignores_missing_timestamps() {
        assert!(checked_ago(None, 60).is_none());
        assert!(checked_ago(Some("–"), 60).is_none());
        assert!(checked_ago(Some(""), 60).is_none());
        let fresh = Local::now().format("%H:%M:%S").to_string();
        let (text, tone) = checked_ago(Some(&fresh), 300).unwrap();
        assert!(text.starts_with("checked "), "{text}");
        assert!(text.ends_with("ago)"), "{text}");
        assert!(!text.contains("stale"), "{text}");
        assert_eq!(tone, Tone::Dim);

        let old = (Local::now() - Duration::minutes(20))
            .format("%H:%M:%S")
            .to_string();
        let (text, tone) = checked_ago(Some(&old), 60).unwrap();
        assert!(text.contains("· stale"), "{text}");
        assert_eq!(tone, Tone::Yellow);
    }

    #[test]
    fn wrap_labelled_respects_width_and_preserves_the_label_gutter() {
        let segs = vec![
            Seg::new("warning: ", Tone::Dim),
            Seg::new(
                "GPU 1 is nearly full · storage /data is 91% full · probe finished in 120ms",
                Tone::Plain,
            ),
        ];
        for width in [36usize, 48, 60, 80] {
            let lines = wrap_labelled("rules", segs.clone(), width);
            let rows = plain(&lines);
            assert!(rows.len() > 1, "w={width} should wrap: {rows:?}");
            assert!(rows[0].starts_with("  rules    "), "{rows:?}");
            for row in &rows {
                assert!(
                    UnicodeWidthStr::width(row.as_str()) <= width.max(19),
                    "w={width} row={row:?}"
                );
            }
            let joined: String = rows.join(" ");
            assert!(joined.contains("GPU 1"), "word split mid-token: {rows:?}");
            assert!(joined.contains("120ms"), "{rows:?}");
            for row in &rows[1..] {
                assert!(
                    row.starts_with("           "),
                    "continuation indent: {row:?}"
                );
            }
        }
    }

    fn host_plain(h: &Host) -> String {
        host_readiness(h, &Config::default())
            .segs
            .iter()
            .map(|s| s.text.as_str())
            .collect()
    }

    #[test]
    fn readiness_is_honest_about_unknown_login_and_offline_state() {
        let mut h = Host::new("alpha".into());
        // Not probed yet: checking, not a fake pass or hard offline.
        let text = host_plain(&h);
        assert!(text.starts_with("checking"), "{text}");

        h.tried = true;
        h.error = Some("connect timed out".into());
        let text = host_plain(&h);
        assert!(text.starts_with("offline"), "{text}");
        assert!(text.contains("connect timed out"), "{text}");

        h.online = true;
        h.error = None;
        let text = host_plain(&h);
        assert!(text.starts_with("ready"), "{text}");
        assert!(text.contains("proxy – magpie –"), "{text}");
        assert!(text.contains("gateway ?"), "{text}");

        let probe_text = "\
GB\t1
GM\t1\t0.1.6896
GP\tpoints\t127.0.0.1:34250
AR\tserve
AL\t  Claude Code   mac/auto/demo  ·  ~/.claude/settings.json
PX\t0\tRemote magpie mac
PV\t  chat       http://127.0.0.1:34250/v1
PV\t  key        sk-…abcd
PV\t  models     2 exposed · fetched 2m ago
PV\t             mac/auto/demo  DeepSeek
AD\t1\tactive\t7897\t1
AI\tyes
";
        let probe = crate::agent::parse_agent_probe(probe_text, 34250);
        let mut st = crate::agent::AgentState::new();
        st.checked_at = Some(Local::now().format("%H:%M:%S").to_string());
        st.last = Some(probe);
        h.agent = Some(st);
        let text = host_plain(&h);
        assert!(text.contains("gateway ✓"), "{text}");
        assert!(
            text.contains("login ?"),
            "login/quota is never guessed: {text}"
        );
        assert!(text.contains("agents 1/4"), "{text}");
    }

    #[test]
    fn readiness_flags_a_launchd_crash_loop_as_degraded() {
        let mut h = Host::new("alpha".into());
        h.online = true;
        h.tried = true;
        let mut local = LocalService::missing("com.example.remote_proxy.alpha".into());
        local.status = LocalStatus::Stopped;
        local.last_exit = Some(1);
        h.proxy = Some(ProxyState::new(local));
        let r = host_readiness(&h, &Config::default());
        let text: String = r.segs.iter().map(|s| s.text.as_str()).collect();
        assert!(text.starts_with("degraded"), "{text}");
        assert!(text.contains("proxy ✗"), "{text}");
        assert!(
            r.warnings.iter().any(|w| w.contains("proxy channel")),
            "{:?}",
            r.warnings
        );
    }
}

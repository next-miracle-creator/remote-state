// Local display preferences: which aliases lead the host list, and what the
// paths on a particular host mean. Host membership still comes only from
// ssh_config; nothing here discovers or connects to a host.
//
// The format is deliberately line-based (no extra dependency), and unknown
// directives are ignored so an older binary can read a newer file.

use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostLayout {
    pub host: String,
    /// Optional profile name shown before the paths, such as a machine type.
    pub name: String,
    /// `(label, path)` pairs in display order.
    pub paths: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub host: String,
    /// Optional `START/DURATION`, for example `+1h/4h`.
    pub window: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct LocalConfig {
    /// Aliases to show first, in order.
    pub pin: Vec<String>,
    pub layouts: Vec<HostLayout>,
    /// Hosts with a read-only reservation backend (currently `hpc`).
    pub reservations: Vec<Reservation>,
}

impl LocalConfig {
    pub fn load(path: &Path) -> LocalConfig {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(_) => LocalConfig::default(),
        }
    }

    /// Parse the config file:
    ///
    /// ```text
    /// # aliases to put first, in this order
    /// pin gpu-a gpu-b
    ///
    /// # layout <alias> [<profile>] <label>=<path> [<label>=<path> ...]
    /// layout gpu-a A100 projects=/work datasets=/datasets
    /// ```
    ///
    /// `pin` accepts whitespace or comma separated aliases. A `layout` line
    /// without a profile name is valid. Several lines for the same host merge
    /// their paths, so labels can be grouped in the file.
    pub fn parse(text: &str) -> LocalConfig {
        let mut out = LocalConfig::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut it = line.split_whitespace();
            match it.next() {
                Some("pin") => {
                    for alias in it.flat_map(|tok| tok.split(',')) {
                        let Some(alias) = clean(alias) else { continue };
                        if alias.starts_with('-') {
                            continue;
                        }
                        if !out.pin.iter().any(|p| p.eq_ignore_ascii_case(&alias)) {
                            out.pin.push(alias);
                        }
                    }
                }
                Some("reservation") | Some("reserve") => {
                    let Some(host) = it.next().and_then(clean) else {
                        continue;
                    };
                    if host.starts_with('-') {
                        continue;
                    }
                    let mut window = None;
                    for tok in it {
                        if tok == "hpc" {
                            continue;
                        }
                        if let Some(v) = tok.strip_prefix("window=") {
                            if valid_window(v) {
                                window = Some(v.to_string());
                            }
                        }
                    }
                    if let Some(existing) = out
                        .reservations
                        .iter_mut()
                        .find(|r| r.host.eq_ignore_ascii_case(&host))
                    {
                        if existing.window.is_none() {
                            existing.window = window;
                        }
                    } else {
                        out.reservations.push(Reservation { host, window });
                    }
                }
                Some("layout") => {
                    let Some(host) = it.next().and_then(clean) else {
                        continue;
                    };
                    if host.starts_with('-') {
                        continue;
                    }
                    let mut name = String::new();
                    let mut paths: Vec<(String, String)> = Vec::new();
                    for tok in it {
                        if let Some((label, path)) = tok.split_once('=') {
                            let (Some(label), Some(path)) = (clean(label), clean(path)) else {
                                continue;
                            };
                            if !paths.iter().any(|(l, p)| l == &label && p == &path) {
                                paths.push((label, path));
                            }
                        } else if name.is_empty() && paths.is_empty() {
                            if let Some(n) = clean(tok) {
                                name = n;
                            }
                        }
                    }
                    if paths.is_empty() {
                        continue;
                    }
                    if let Some(existing) = out
                        .layouts
                        .iter_mut()
                        .find(|l| l.host.eq_ignore_ascii_case(&host))
                    {
                        if existing.name.is_empty() {
                            existing.name = name;
                        }
                        for p in paths {
                            if !existing.paths.contains(&p) {
                                existing.paths.push(p);
                            }
                        }
                    } else {
                        out.layouts.push(HostLayout { host, name, paths });
                    }
                }
                _ => {}
            }
        }
        out
    }

    pub fn layout_for(&self, host: &str) -> Option<&HostLayout> {
        self.layouts
            .iter()
            .find(|l| l.host.eq_ignore_ascii_case(host))
    }

    #[cfg(test)]
    pub fn reservation_for(&self, host: &str) -> Option<&Reservation> {
        self.reservations
            .iter()
            .find(|r| r.host.eq_ignore_ascii_case(host))
    }
}

/// Only relative `+1h/4h` style windows are accepted here. They contain no
/// shell metacharacters and are passed to the remote `hpc avail` as two args.
pub(crate) fn valid_window(s: &str) -> bool {
    let Some((start, duration)) = s.split_once('/') else {
        return false;
    };
    let start_ok = start.starts_with('+')
        && start.chars().any(|c| c.is_ascii_digit())
        && start
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | 'h' | 'm' | 'd'));
    let duration_ok = duration.chars().any(|c| c.is_ascii_digit())
        && duration
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'h' | 'm' | 'd'));
    start_ok && duration_ok
}

fn clean(s: &str) -> Option<String> {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pins_and_merges_layouts() {
        let cfg = LocalConfig::parse(
            "# local display preferences\n\
             pin gpu-b, GPU-A\n\
             pin gpu-b\n\
             layout gpu-a A100 projects=/work datasets=/datasets/train\n\
             layout gpu-a extra=/scratch\n\
             layout gpu-b projects=/srv\n",
        );
        assert_eq!(cfg.pin, vec!["gpu-b", "GPU-A"]);
        let a = cfg.layout_for("GPU-A").expect("layout for gpu-a");
        assert_eq!(a.name, "A100");
        assert_eq!(
            a.paths,
            vec![
                ("projects".to_string(), "/work".to_string()),
                ("datasets".to_string(), "/datasets/train".to_string()),
                ("extra".to_string(), "/scratch".to_string()),
            ]
        );
        assert_eq!(cfg.layouts.len(), 2);
    }

    #[test]
    fn layout_name_is_optional_and_unknown_lines_are_ignored() {
        let cfg = LocalConfig::parse(
            "layout gpu-a projects=/work\n\
             something else\n\
             layout -bad projects=/x\n\
             layout gpu-b broken\n",
        );
        assert_eq!(cfg.layouts.len(), 1);
        assert_eq!(cfg.layouts[0].host, "gpu-a");
        assert!(cfg.layouts[0].name.is_empty());
        assert!(cfg.layouts[0].paths[0].0 == "projects");
    }

    #[test]
    fn parses_reservation_backends_and_windows() {
        let cfg = LocalConfig::parse(
            "reservation gpu-a hpc window=+1h/4h\n\
             reservation gpu-b\n\
             reservation gpu-c window=2026-10-06 14:00/4h\n\
             reservation gpu-d window=+2h/90m\n",
        );
        assert_eq!(cfg.reservations.len(), 4);
        assert_eq!(
            cfg.reservation_for("GPU-A").unwrap().window.as_deref(),
            Some("+1h/4h")
        );
        assert!(cfg.reservation_for("gpu-b").unwrap().window.is_none());
        assert_eq!(
            cfg.reservation_for("gpu-d").unwrap().window.as_deref(),
            Some("+2h/90m")
        );
        assert!(
            cfg.reservation_for("gpu-c").unwrap().window.is_none(),
            "unsafe window is ignored, not executed"
        );
    }

    #[test]
    fn control_characters_are_stripped() {
        let cfg = LocalConfig::parse("pin gpu\u{1b}[31ma\nlayout gpu-a A\u{7}100 x=/w\u{1b}\n");
        assert_eq!(cfg.pin, vec!["gpu[31ma"]);
        assert_eq!(cfg.layouts[0].name, "A100");
        assert_eq!(cfg.layouts[0].paths[0].1, "/w");
    }
}

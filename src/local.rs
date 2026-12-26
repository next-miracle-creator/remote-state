// Local display preferences: which aliases lead the host list, and what the
// paths on a particular host mean. Host membership still comes only from
// ssh_config; nothing here discovers or connects to a host.
//
// The format is deliberately line-based (no extra dependency), and unknown
// directives are ignored so an older binary can read a newer file.

use std::path::Path;

use crate::ext::ExtData;
use crate::magpie::MagpieSettings;
use crate::proxy::ProxySettings;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostLayout {
    pub host: String,
    /// Optional profile name shown before the paths, such as a machine type.
    pub name: String,
    /// `(label, path)` pairs in display order.
    pub paths: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct LocalConfig {
    /// Aliases to show first, in order.
    pub pin: Vec<String>,
    pub layouts: Vec<HostLayout>,
    /// Local reverse-proxy LaunchAgent conventions (`proxy <key> <value>`).
    pub proxy: ProxySettings,
    /// Local Magpie tunnel LaunchAgent conventions (`magpie <key> <value>`).
    pub magpie: MagpieSettings,
    /// Extension-owned local preferences payload.
    pub ext: ExtData,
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
            let Some(key) = it.next() else { continue };
            if crate::ext::get().parse_local_directive(key, &mut it, &mut out) {
                continue;
            }
            match Some(key) {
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
                Some("proxy") => {
                    let (Some(key), Some(value)) = (it.next(), it.next()) else {
                        continue;
                    };
                    let Some(value) = clean(value) else { continue };
                    out.proxy.apply(key, &value);
                }
                Some("magpie") => {
                    let (Some(key), Some(value)) = (it.next(), it.next()) else {
                        continue;
                    };
                    if key == "port" {
                        let Some(port) = it.next().and_then(clean) else {
                            continue;
                        };
                        out.magpie.apply_port(value, &port);
                    } else {
                        let Some(value) = clean(value) else { continue };
                        out.magpie.apply(key, &value);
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
    fn parses_proxy_service_conventions() {
        let cfg = LocalConfig::parse(
            "proxy label com.example.remote_proxy\n\
             proxy upstream 127.0.0.1:7897\n\
             proxy port-base 30000\n\
             proxy remote-env .config/proxy.env\n\
             proxy label ../escape\n\
             proxy remote-env ../escape\n\
             proxy unknown value\n",
        );
        assert_eq!(cfg.proxy.label, "com.example.remote_proxy");
        assert_eq!(cfg.proxy.upstream, "127.0.0.1:7897");
        assert_eq!(cfg.proxy.port_base, 30000);
        assert_eq!(cfg.proxy.remote_env, ".config/proxy.env");
        assert_eq!(LocalConfig::default().proxy, ProxySettings::default());
    }

    #[test]
    fn parses_magpie_service_conventions() {
        let cfg = LocalConfig::parse(
            "magpie label com.example.remote_magpie\n\
             magpie upstream 127.0.0.1:3425\n\
             magpie remote-port 34250\n\
             magpie port gpu-a 34251\n\
             magpie label ../escape\n\
             magpie port -bad 34252\n\
             magpie unknown value\n",
        );
        assert_eq!(cfg.magpie.label, "com.example.remote_magpie");
        assert_eq!(cfg.magpie.upstream, "127.0.0.1:3425");
        assert_eq!(cfg.magpie.remote_port, 34250);
        assert_eq!(cfg.magpie.port_for("GPU-A"), 34251);
        assert_eq!(cfg.magpie.port_for("gpu-b"), 34250);
        assert_eq!(LocalConfig::default().magpie, MagpieSettings::default());
    }

    #[test]
    fn control_characters_are_stripped() {
        let cfg = LocalConfig::parse("pin gpu\u{1b}[31ma\nlayout gpu-a A\u{7}100 x=/w\u{1b}\n");
        assert_eq!(cfg.pin, vec!["gpu[31ma"]);
        assert_eq!(cfg.layouts[0].name, "A100");
        assert_eq!(cfg.layouts[0].paths[0].1, "/w");
    }
}

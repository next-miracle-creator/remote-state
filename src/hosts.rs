// Minimal ssh_config host discovery (Host + Include), matching the previous
// shell tool: wildcard entries are skipped, duplicates keep first position.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub fn discover(config: &Path) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    discover_file(config, &mut seen, &mut out, 0);
    out
}

fn discover_file(path: &Path, seen: &mut HashSet<String>, out: &mut Vec<String>, depth: usize) {
    if depth > 8 {
        return;
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return,
    };
    for raw in text.lines() {
        let line = match raw.find('#') {
            Some(i) => &raw[..i],
            None => raw,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Accept both forms OpenSSH accepts: `Host name` and `Host=name`
        // (also `Host = name`).
        let split = line
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(line.len());
        let kw = line[..split].to_ascii_lowercase();
        let rest: Vec<&str> = line[split..]
            .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
            .split_whitespace()
            .filter(|t| *t != "=")
            .collect();
        match kw.as_str() {
            "include" => {
                for pat in rest {
                    let pat = pat.trim_matches('"');
                    let expanded = expand_home(pat);
                    let base = if expanded.is_absolute() {
                        expanded
                    } else {
                        home_dir().join(".ssh").join(expanded)
                    };
                    for f in expand_glob(&base) {
                        discover_file(&f, seen, out, depth + 1);
                    }
                }
            }
            "host" => {
                for tok in rest {
                    if tok.is_empty()
                        || tok == "="
                        || tok.starts_with('!')
                        // Never hand ssh a destination that parses as an option.
                        || tok.starts_with('-')
                        || tok.contains('*')
                        || tok.contains('?')
                        || tok.contains('[')
                        || tok.contains('=')
                    {
                        continue;
                    }
                    // OpenSSH matches host aliases case-insensitively.
                    if seen.insert(tok.to_ascii_lowercase()) {
                        out.push(tok.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        home_dir().join(rest)
    } else if p == "~" {
        home_dir()
    } else {
        PathBuf::from(p)
    }
}

pub fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

/// Tiny glob for Include paths: `*` per path component.
fn expand_glob(path: &Path) -> Vec<PathBuf> {
    let s = path.to_string_lossy();
    if !s.contains('*') && !s.contains('?') {
        return if path.is_file() {
            vec![path.to_path_buf()]
        } else {
            vec![]
        };
    }
    let mut candidates = vec![PathBuf::new()];
    for comp in path.components() {
        use std::path::Component;
        let part = match comp {
            Component::RootDir => {
                for c in &mut candidates {
                    *c = PathBuf::from("/");
                }
                continue;
            }
            Component::Normal(p) => p.to_string_lossy().to_string(),
            _ => continue,
        };
        if part.contains('*') || part.contains('?') {
            let mut next = Vec::new();
            for base in &candidates {
                if let Ok(rd) = fs::read_dir(base) {
                    for ent in rd.flatten() {
                        let name = ent.file_name().to_string_lossy().to_string();
                        if crate::model::glob_match(&part, &name) {
                            next.push(base.join(&name));
                        }
                    }
                }
            }
            candidates = next;
        } else {
            for c in &mut candidates {
                c.push(&part);
            }
        }
    }
    candidates.retain(|p| p.is_file());
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_equals_form_and_dedupes_case_insensitively() {
        let dir = std::env::temp_dir().join(format!("rs-hosts-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config");
        fs::write(
            &path,
            "Host = Alpha beta\n  HostName example\nHost alpha\nHost *\nHost -badProxy gamma # note\n",
        )
        .unwrap();
        assert_eq!(discover(&path), vec!["Alpha", "beta", "gamma"]);
        let _ = fs::remove_dir_all(&dir);
    }
}

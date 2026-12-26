// Stable machine-readable output (same shape as the shell tool, plus role).

use serde_json::{json, Value};

use crate::magpie::{LocalGateways, MagpieSettings, ProviderCheck};
use crate::model::{dedup_fs, gpu_avail_mib, gpu_free_mib, headroom, Headroom, Host, Roles};
use crate::proxy::{LocalStatus, ProxySettings, Reach};

pub fn render(
    hosts: &[Host],
    roles: &Roles,
    settings: &ProxySettings,
    magpie: &MagpieSettings,
    gateways: &LocalGateways,
) -> String {
    let arr: Vec<Value> = hosts
        .iter()
        .map(|h| host_json(h, roles, settings, magpie))
        .collect();
    let online: Vec<&Host> = hosts.iter().filter(|h| h.online).collect();
    // Only hosts whose GPU domain answered completely contribute GPU counts.
    // An unknown GPU state is neither zero nor a fit; counting it either way
    // would lie, so it is excluded here (per-host objects still say unknown).
    let gpu_known: Vec<&Host> = hosts
        .iter()
        .filter(|h| h.online && h.gpu_capacity_known())
        .collect();
    let gpu_count: usize = gpu_known.iter().map(|h| h.gpus.len()).sum();
    let idle_gpus: usize = gpu_known.iter().map(|h| h.idle_gpus()).sum();
    let max_free_mib = gpu_known
        .iter()
        .flat_map(|h| h.gpus.iter())
        .filter_map(gpu_free_mib)
        .max();
    let mut summary = json!({
        "hosts_total": hosts.len(),
        "hosts_online": online.len(),
        "hosts_gpu_known": gpu_known.len(),
        "gpu_count": gpu_count,
        "idle_gpus": idle_gpus,
        "max_free_mib": max_free_mib,
    });
    if let Some(obj) = summary.as_object_mut() {
        obj.extend(crate::ext::get().summary_json(hosts));
    }
    let v = json!({
        // Increment when an existing field changes meaning or disappears.
        "schema_version": 1,
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "summary": summary,
        "local": local_gateways_json(settings, magpie, gateways),
        "hosts": arr,
    });
    serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".into())
}

fn headroom_str(h: Headroom) -> &'static str {
    match h {
        Headroom::Idle => "idle",
        Headroom::Warm => "warm",
        Headroom::Busy => "busy",
        Headroom::Unknown => "unknown",
    }
}

/// Structured probe status plus the legacy `probe_complete`/`probe_warnings`
/// pair kept for schema_version 1 compatibility. The legacy values are now
/// derived from the structured status, never stored separately.
fn probe_json(h: &Host) -> (bool, Value, Vec<String>) {
    let p = &h.probe;
    let warnings: Vec<Value> = p
        .warnings
        .iter()
        .map(|w| {
            json!({
                "domain": w.domain.as_str(),
                "kind": w.kind.as_str(),
                "target": w.target,
                "message": w.message,
                "text": w.text(),
            })
        })
        .collect();
    let mut value = json!({
        "system": p.system.as_str(),
        "gpu": p.gpu.as_str(),
        "processes": p.processes.as_str(),
        "storage": p.storage.as_str(),
        "complete": p.complete(),
        "warnings": warnings,
    });
    if let Some(obj) = value.as_object_mut() {
        obj.extend(crate::ext::get().probe_json(p));
    }
    (p.complete(), value, p.warning_texts())
}

fn host_json(h: &Host, roles: &Roles, settings: &ProxySettings, magpie: &MagpieSettings) -> Value {
    let gpus: Vec<Value> = h
        .gpus
        .iter()
        .map(|g| {
            let mut value = json!({
                "index": g.index,
                "name": g.name,
                "util": g.util,
                "mem_used_mib": g.mem_used,
                "mem_total_mib": g.mem_total,
                // Null for shared-memory devices, which have no VRAM figure.
                "free_mib": gpu_free_mib(g),
                // What a new job may actually take (`null` only means no
                // hardware VRAM figure, for shared-memory devices).
                "avail_mib": gpu_avail_mib(g),
                "headroom": headroom_str(headroom(g)),
                "temp_c": g.temp,
                "power_w": g.power,
                "shared": g.shared,
            });
            if let Some(obj) = value.as_object_mut() {
                obj.extend(crate::ext::get().gpu_json(h, g));
            }
            value
        })
        .collect();
    // Convenience summary so scripts do not have to re-derive the same
    // availability numbers the TUI uses.
    let free: Vec<i64> = h.gpus.iter().filter_map(gpu_free_mib).collect();
    let max_free_mib = free.iter().copied().max();
    let pool_free_mib: i64 = free.iter().sum();
    let idle_gpus = h.idle_gpus();
    let gpu_count = h.gpus.len();
    let procs: Vec<Value> = h
        .procs
        .iter()
        .map(|p| {
            json!({
                "pid": p.pid,
                "user": p.user,
                "mem_mib": p.mem,
                "cmd": p.cmd,
                "gpu": p.gpu,
                "container": p.container,
                "container_id": p.container_id,
            })
        })
        .collect();
    let filesystems: Vec<Value> = dedup_fs(&h.fs)
        .iter()
        .map(|f| {
            json!({
                "mount": f.mount,
                "role": roles.classify_fs(f).as_str(),
                "fstype": f.fstype,
                "source": f.source,
                "size_kb": f.size,
                "used_kb": f.used,
                "avail_kb": f.avail,
            })
        })
        .collect();

    let (probe_complete, probe_value, probe_warnings) = probe_json(h);
    let mut value = if h.online {
        if let Some(i) = &h.info {
            json!({
                "alias": h.alias,
                "online": true,
                "error": null,
                "probe_ms": h.probe_ms,
                "probe_complete": probe_complete,
                "probe_warnings": probe_warnings,
                "probe": probe_value,
                "hostname": i.hostname,
                "kernel": i.kernel,
                "nproc": i.nproc,
                "load": [i.load[0], i.load[1], i.load[2]],
                "uptime_s": i.uptime,
                "mem": {"total_kb": i.mem_total, "available_kb": i.mem_avail},
                "gpu_count": gpu_count,
                "max_free_mib": max_free_mib,
                "pool_free_mib": pool_free_mib,
                "idle_gpus": idle_gpus,
                "gpus": gpus,
                "procs": procs,
                "filesystems": filesystems,
                "proxy": proxy_json(h, settings),
                "magpie": magpie_json(h, magpie),
                "agent": agent_json(h, settings, magpie),
            })
        } else {
            json!({
                "alias": h.alias,
                "online": true,
                "error": null,
                "probe_ms": h.probe_ms,
                "probe_complete": probe_complete,
                "probe_warnings": probe_warnings,
                "probe": probe_value,
                "hostname": null,
                "kernel": null,
                "nproc": null,
                "load": null,
                "uptime_s": null,
                "mem": null,
                "gpu_count": gpu_count,
                "max_free_mib": max_free_mib,
                "pool_free_mib": pool_free_mib,
                "idle_gpus": idle_gpus,
                "gpus": gpus,
                "procs": procs,
                "filesystems": filesystems,
                "proxy": proxy_json(h, settings),
                "magpie": magpie_json(h, magpie),
                "agent": agent_json(h, settings, magpie),
            })
        }
    } else {
        json!({
            "alias": h.alias,
            "online": false,
            "error": h.error.clone().unwrap_or_else(|| "unreachable".into()),
            "probe_ms": h.probe_ms,
            "probe_complete": probe_complete,
            "probe_warnings": probe_warnings,
            "probe": probe_value,
            "hostname": null,
            "kernel": null,
            "nproc": null,
            "load": null,
            "uptime_s": null,
            "mem": null,
            "gpu_count": 0,
            "max_free_mib": null,
            "pool_free_mib": 0,
            "idle_gpus": 0,
            "gpus": [],
            "procs": [],
            "filesystems": [],
            "proxy": proxy_json(h, settings),
            "magpie": magpie_json(h, magpie),
            "agent": agent_json(h, settings, magpie),
        })
    };
    if let Some(obj) = value.as_object_mut() {
        obj.extend(crate::ext::get().host_json(h));
    }
    value
}
fn local_status_str(status: LocalStatus) -> &'static str {
    match status {
        LocalStatus::Running => "running",
        LocalStatus::Stopped => "stopped",
        LocalStatus::Missing => "missing",
    }
}

fn proxy_json(h: &Host, settings: &ProxySettings) -> Value {
    let Some(p) = &h.proxy else {
        return Value::Null;
    };
    let local = &p.local;
    let service = json!({
        "status": local_status_str(local.status),
        "installed": local.status != LocalStatus::Missing,
        "running": local.status == LocalStatus::Running,
        "label": local.label,
        "pid": local.pid,
        "plist": local.plist.as_ref().map(|path| path.display().to_string()),
        "program": local.program,
        "forward": local.forward.as_ref().map(|f| json!({
            "raw": f.raw,
            "bind": f.bind,
            "port": f.port,
            "upstream": f.upstream,
        })),
        "error": local.parse_error,
        "last_error": local.last_error,
    });
    let last = p.remote.last.as_ref();
    let ssh_error = last.and_then(|l| l.ssh_error.clone());
    let env = match last {
        Some(l) if l.ssh_error.is_none() => {
            json!({"present": l.env_present, "port": l.env_port})
        }
        _ => Value::Null,
    };
    let listeners: Vec<Value> = match last {
        Some(l) if l.ssh_error.is_none() => l
            .listeners
            .iter()
            .map(|l| json!({"port": l.port, "address": l.addr}))
            .collect(),
        _ => Vec::new(),
    };
    let (reach_state, http_code, latency_ms, detail) = match last {
        None => ("unchecked", None, None, None),
        Some(l) if l.ssh_error.is_some() => ("failed", None, None, l.ssh_error.clone()),
        Some(l) => match &l.reach {
            Reach::Unchecked => ("unchecked", None, None, None),
            Reach::Ok { code, latency_ms } => ("ok", Some(*code), Some(*latency_ms), None),
            Reach::Timeout => ("timeout", None, None, Some("timeout".into())),
            Reach::Failed(d) => ("failed", None, None, Some(d.clone())),
        },
    };
    json!({
        "health": p.health(settings).as_str(),
        "service": service,
        "env": env,
        "listeners": listeners,
        "reach": {
            "state": reach_state,
            "http_code": http_code,
            "latency_ms": latency_ms,
            "detail": detail,
        },
        "ssh_error": ssh_error,
        "checked_at": p.remote.checked_at,
        "checking": p.remote.checking,
        "warnings": p.warnings(settings),
    })
}

/// Optional agent-view object. Null outside the agent view; never contains a
/// gateway key or any other secret.
fn agent_json(h: &Host, settings: &ProxySettings, magpie: &MagpieSettings) -> Value {
    use crate::agent;
    let Some(state) = &h.agent else {
        return Value::Null;
    };
    let tunnel_port = h
        .magpie
        .as_ref()
        .map(|m| m.tunnel_port(magpie, &h.alias))
        .unwrap_or_else(|| magpie.port_for(&h.alias));
    let Some(p) = &state.last else {
        return json!({
            "checked_at": state.checked_at,
            "checking": state.checking,
            "data": null,
        });
    };
    if let Some(err) = &p.ssh_error {
        return json!({
            "checked_at": state.checked_at,
            "checking": state.checking,
            "ssh_error": err,
            "data": null,
        });
    }
    let provider_state = match &p.provider {
        ProviderCheck::Points => "points",
        ProviderCheck::Mismatch(_) => "mismatch",
        ProviderCheck::Missing => "missing",
        ProviderCheck::Unknown => "unknown",
    };
    let agents: Vec<Value> = p
        .rows_or_core()
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "name": row.display_name(),
                "detected": row.installed,
                "cli_missing": row.cli_missing,
                "current_model": row.model,
            })
        })
        .collect();
    let proxy_port = agent::proxy_port_for_remote(h.proxy.as_ref(), settings);
    let reach = match &p.magpie.reach {
        Reach::Ok { code, latency_ms } => {
            json!({"state": "ok", "http_code": code, "latency_ms": latency_ms})
        }
        Reach::Timeout => json!({"state": "timeout"}),
        Reach::Failed(d) => json!({"state": "failed", "detail": d}),
        Reach::Unchecked => json!({"state": "unchecked"}),
    };
    json!({
        "checked_at": state.checked_at,
        "checking": state.checking,
        "ssh_error": null,
        "magpie": {
            "installed": p.installed(),
            "running": p.running(),
            "version": p.version(),
            "role": p.role,
            "binary": p.magpie_bin,
        },
        "daemon": {
            "installed": p.daemon_installed,
            "state": p.daemon_state,
            "active": p.daemon_active(),
            "path_ok": p.daemon_path_ok,
            "proxy_port": p.daemon_proxy_port,
            "linger": p.linger,
        },
        "tunnel": {
            "port": tunnel_port,
            "reachable": p.magpie.tunnel_reachable(),
            "reach": reach,
        },
        "provider": {
            "id": "mac",
            "state": provider_state,
            "root": p.provider_root,
            "expected_root": agent::desired_root(tunnel_port),
            "key_set": p.provider_key_set,
            "models": p.provider_models,
            "fetched": p.provider_fetched,
        },
        "proxy": {
            "usable_port": proxy_port,
        },
        "warnings": p.warnings(tunnel_port, proxy_port),
        "agents": agents,
    })
}

fn local_gateways_json(
    proxy: &ProxySettings,
    magpie: &MagpieSettings,
    gateways: &LocalGateways,
) -> Value {
    json!({
        "checked": gateways.checked,
        "proxy": {
            "upstream": proxy.upstream,
            "reachable": gateways.checked && gateways.proxy.ok,
            "detail": if gateways.proxy.detail.is_empty() { None } else { Some(gateways.proxy.detail.clone()) },
        },
        "magpie": {
            "upstream": magpie.upstream,
            "reachable": gateways.checked && gateways.magpie.ok,
            "version": if gateways.checked && gateways.magpie.ok && !gateways.magpie.detail.is_empty() {
                Some(gateways.magpie.detail.clone())
            } else {
                None
            },
            "detail": if gateways.checked && !gateways.magpie.ok { Some(gateways.magpie.detail.clone()) } else { None },
        },
    })
}

fn reach_json(reach: Option<&Reach>, ssh_error: Option<&String>) -> Value {
    let (state, http_code, latency_ms, detail) = match (reach, ssh_error) {
        (_, Some(err)) => ("failed", None, None, Some(err.clone())),
        (None, None) => ("unchecked", None, None, None),
        (Some(Reach::Unchecked), None) => ("unchecked", None, None, None),
        (Some(Reach::Ok { code, latency_ms }), None) => {
            ("ok", Some(*code), Some(*latency_ms), None)
        }
        (Some(Reach::Timeout), None) => ("timeout", None, None, Some("timeout".into())),
        (Some(Reach::Failed(d)), None) => ("failed", None, None, Some(d.clone())),
    };
    json!({
        "state": state,
        "http_code": http_code,
        "latency_ms": latency_ms,
        "detail": detail,
    })
}

fn magpie_json(h: &Host, settings: &MagpieSettings) -> Value {
    let Some(m) = &h.magpie else {
        return Value::Null;
    };
    let local = &m.local;
    let service = json!({
        "status": local_status_str(local.status),
        "installed": local.status != LocalStatus::Missing,
        "running": local.status == LocalStatus::Running,
        "label": local.label,
        "pid": local.pid,
        "plist": local.plist.as_ref().map(|path| path.display().to_string()),
        "program": local.program,
        "forward": local.forward.as_ref().map(|f| json!({
            "raw": f.raw,
            "bind": f.bind,
            "port": f.port,
            "upstream": f.upstream,
        })),
        "error": local.parse_error,
        "last_error": local.last_error,
    });
    let last = m.remote.last.as_ref();
    let ssh_error = last.and_then(|l| l.ssh_error.clone());
    let live = last.filter(|l| l.ssh_error.is_none());
    let listeners: Vec<Value> = match live {
        Some(l) => l
            .listeners
            .iter()
            .map(|l| json!({"port": l.port, "address": l.addr}))
            .collect(),
        None => Vec::new(),
    };
    let (provider, provider_detail) = match live.map(|l| &l.provider) {
        Some(ProviderCheck::Points) => ("points", None),
        Some(ProviderCheck::Mismatch(d)) => ("mismatch", Some(d.clone())),
        Some(ProviderCheck::Missing) => ("missing", None),
        _ => ("unknown", None),
    };
    let tunnel_port = local.port().unwrap_or_else(|| settings.port_for(&h.alias));
    json!({
        "health": m.health(settings, &h.alias).as_str(),
        "service": service,
        "tunnel_port": tunnel_port,
        "listeners": listeners,
        "reach": reach_json(live.map(|l| &l.reach), ssh_error.as_ref()),
        "remote": match live {
            Some(l) => json!({
                "installed": l.installed,
                "running": l.running,
                "version": l.version,
                "provider": provider,
                "provider_detail": provider_detail,
            }),
            None => Value::Null,
        },
        "ssh_error": ssh_error,
        "checked_at": m.remote.checked_at,
        "checking": m.remote.checking,
        "warnings": m.warnings(settings, &h.alias),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Domain, DomainState, Gpu, Host, ProbeWarning, WarningKind};
    use std::path::Path;

    #[test]
    fn includes_derived_availability_fields() {
        let mut h = Host::new("h".into());
        h.online = true;
        h.probe.system = DomainState::Ok;
        h.probe.gpu = DomainState::Ok;
        h.probe.processes = DomainState::Ok;
        h.probe.storage = DomainState::Ok;
        h.probe.warnings = vec![ProbeWarning::new(
            Domain::Storage,
            WarningKind::Timeout,
            "/nas0 probe timed out",
        )];
        h.gpus = vec![
            Gpu {
                index: 0,
                name: "NVIDIA A100-SXM4-80GB".into(),
                util: 0,
                mem_used: 40960,
                mem_total: 81920,
                ..Default::default()
            },
            Gpu {
                index: 1,
                name: "NVIDIA A100-SXM4-80GB".into(),
                util: 90,
                mem_used: 40960,
                mem_total: 81920,
                ..Default::default()
            },
        ];
        let roles = Roles::load(Path::new("/nonexistent-roles"));
        let settings = ProxySettings::default();
        let magpie = MagpieSettings::default();
        let gateways = LocalGateways::default();
        let v: Value =
            serde_json::from_str(&render(&[h], &roles, &settings, &magpie, &gateways)).unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["summary"]["hosts_total"], 1);
        assert_eq!(v["summary"]["hosts_online"], 1);
        assert_eq!(v["summary"]["gpu_count"], 2);
        assert_eq!(v["summary"]["idle_gpus"], 1);
        assert_eq!(v["summary"]["max_free_mib"], 40960);
        let host = &v["hosts"][0];
        assert_eq!(host["gpu_count"], 2);
        assert_eq!(host["max_free_mib"], 40960);
        assert_eq!(host["pool_free_mib"], 81920);
        assert_eq!(host["idle_gpus"], 1);
        assert_eq!(host["gpus"][0]["free_mib"], 40960);
        assert_eq!(host["gpus"][0]["headroom"], "idle");
        assert_eq!(host["gpus"][1]["headroom"], "busy");
        assert_eq!(host["probe_complete"], true);
        assert_eq!(host["probe"]["storage"], "ok");
        assert_eq!(host["probe_warnings"][0], "storage: /nas0 probe timed out");
    }
}

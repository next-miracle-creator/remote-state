// Stable machine-readable output (same shape as the shell tool, plus role).

use serde_json::{json, Value};

use crate::model::{dedup_fs, gpu_avail_mib, gpu_free_mib, headroom, Headroom, Host, Roles};

pub fn render(hosts: &[Host], roles: &Roles) -> String {
    let arr: Vec<Value> = hosts.iter().map(|h| host_json(h, roles)).collect();
    let online: Vec<&Host> = hosts.iter().filter(|h| h.online).collect();
    let gpu_count: usize = online.iter().map(|h| h.gpus.len()).sum();
    let idle_gpus: usize = online
        .iter()
        .flat_map(|h| h.gpus.iter())
        .filter(|g| headroom(g) == Headroom::Idle)
        .count();
    let max_free_mib = online
        .iter()
        .flat_map(|h| h.gpus.iter())
        .filter_map(gpu_free_mib)
        .max();
    let max_bookable_mib = online
        .iter()
        .flat_map(|h| h.gpus.iter())
        .filter_map(gpu_avail_mib)
        .max();
    let summary = json!({
        "hosts_total": hosts.len(),
        "hosts_online": online.len(),
        "gpu_count": gpu_count,
        "idle_gpus": idle_gpus,
        "max_free_mib": max_free_mib,
        "max_bookable_mib": max_bookable_mib,
    });
    let v = json!({
        // Increment when an existing field changes meaning or disappears.
        "schema_version": 1,
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "summary": summary,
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

fn host_json(h: &Host, roles: &Roles) -> Value {
    let gpus: Vec<Value> = h
        .gpus
        .iter()
        .map(|g| {
            json!({
                "index": g.index,
                "name": g.name,
                "util": g.util,
                "mem_used_mib": g.mem_used,
                "mem_total_mib": g.mem_total,
                // Null for shared-memory devices, which have no VRAM figure.
                "free_mib": gpu_free_mib(g),
                // What a new job may actually take. Equals free_mib unless a
                // reservation backend says part of the card is already spoken
                // for; `null` never means "unknown" here, only "no hardware".
                "avail_mib": gpu_avail_mib(g),
                "bookable_mib": g.bookable_mib,
                "bookable_now_mib": g.bookable_now_mib,
                "reserved_mib": g.reserved_mib,
                "capacity_mib": g.capacity_mib,
                "needs_reservation": g.reservation_required,
                "min_reserve_mib": g.min_reserve_mib,
                "max_reserve_mib": g.max_reserve_mib,
                "headroom": headroom_str(headroom(g)),
                "temp_c": g.temp,
                "power_w": g.power,
                "shared": g.shared,
            })
        })
        .collect();
    // Convenience summary so scripts do not have to re-derive the same
    // availability numbers the TUI uses.
    let free: Vec<i64> = h.gpus.iter().filter_map(gpu_free_mib).collect();
    let max_free_mib = free.iter().copied().max();
    let pool_free_mib: i64 = free.iter().sum();
    let bookable: Vec<i64> = h.gpus.iter().filter_map(gpu_avail_mib).collect();
    let max_bookable_mib = bookable.iter().copied().max();
    let pool_bookable_mib: i64 = bookable.iter().sum();
    let reservation = h.hpc.as_ref().map(reservation_json);
    let idle_gpus = h
        .gpus
        .iter()
        .filter(|g| headroom(g) == Headroom::Idle)
        .count();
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

    if h.online {
        if let Some(i) = &h.info {
            json!({
                "alias": h.alias,
                "online": true,
                "error": null,
                "probe_ms": h.probe_ms,
                "hostname": i.hostname,
                "kernel": i.kernel,
                "nproc": i.nproc,
                "load": [i.load[0], i.load[1], i.load[2]],
                "uptime_s": i.uptime,
                "mem": {"total_kb": i.mem_total, "available_kb": i.mem_avail},
                "gpu_count": gpu_count,
                "max_free_mib": max_free_mib,
                "pool_free_mib": pool_free_mib,
                "max_bookable_mib": max_bookable_mib,
                "pool_bookable_mib": pool_bookable_mib,
                "reservation": reservation,
                "idle_gpus": idle_gpus,
                "gpus": gpus,
                "procs": procs,
                "filesystems": filesystems,
            })
        } else {
            json!({
                "alias": h.alias,
                "online": true,
                "error": null,
                "probe_ms": h.probe_ms,
                "hostname": null,
                "kernel": null,
                "nproc": null,
                "load": null,
                "uptime_s": null,
                "mem": null,
                "gpu_count": gpu_count,
                "max_free_mib": max_free_mib,
                "pool_free_mib": pool_free_mib,
                "max_bookable_mib": max_bookable_mib,
                "pool_bookable_mib": pool_bookable_mib,
                "reservation": reservation,
                "idle_gpus": idle_gpus,
                "gpus": gpus,
                "procs": procs,
                "filesystems": filesystems,
            })
        }
    } else {
        json!({
            "alias": h.alias,
            "online": false,
            "error": h.error.clone().unwrap_or_else(|| "unreachable".into()),
            "probe_ms": h.probe_ms,
            "hostname": null,
            "kernel": null,
            "nproc": null,
            "load": null,
            "uptime_s": null,
            "mem": null,
            "gpu_count": 0,
            "max_free_mib": null,
            "pool_free_mib": 0,
            "max_bookable_mib": null,
            "pool_bookable_mib": 0,
            "reservation": null,
            "idle_gpus": 0,
            "gpus": [],
            "procs": [],
            "filesystems": [],
        })
    }
}

fn reservation_json(hpc: &crate::model::HpcData) -> Value {
    let rule = |rules: &[(Vec<i64>, i64)]| -> Value {
        rules
            .iter()
            .map(|(gpus, gb)| json!({"gpus": gpus, "gb": gb}))
            .collect::<Vec<Value>>()
            .into()
    };
    let windows: Vec<Value> = hpc
        .windows
        .iter()
        .map(|w| {
            let gpus: Vec<Value> = w
                .gpus
                .iter()
                .map(|g| {
                    json!({
                        "index": g.index,
                        "capacity_gb": g.capacity_gb,
                        "available_gb": g.available_gb,
                        "reserved_peak_gb": g.reserved_peak_gb,
                        "needs_reservation": g.needs_reservation,
                    })
                })
                .collect();
            json!({"start": w.start, "end": w.end, "gpus": gpus})
        })
        .collect();
    let bookings: Vec<Value> = hpc
        .bookings
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "user": b.user,
                "gpu": b.gpu,
                "memory_gb": b.memory_gb,
                "start": b.start,
                "end": b.end,
                "state": b.state,
                "reason": b.reason,
                "mine": b.user == hpc.user,
            })
        })
        .collect();
    json!({
        "user": hpc.user,
        "window": hpc.window,
        "window_start": hpc.window_start,
        "window_end": hpc.window_end,
        "windows": windows,
        "rules": {
            "reservation_required_gpus": hpc.rules.required,
            "no_reservation_needed_gpus": hpc.rules.no_reservation,
            "max_gpus_without_auth": hpc.rules.max_gpus_without_auth,
            "grace_minutes": hpc.rules.grace_minutes,
            "low_util_threshold_percent": hpc.rules.low_util_pct,
            "low_util_window_minutes": hpc.rules.low_util_window_min,
            "min_reservation": rule(&hpc.rules.min_mem),
            "max_reservation": rule(&hpc.rules.max_mem),
        },
        "bookings": bookings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Gpu, Host};
    use std::path::Path;

    #[test]
    fn includes_derived_availability_fields() {
        let mut h = Host::new("h".into());
        h.online = true;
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
        let v: Value = serde_json::from_str(&render(&[h], &roles)).unwrap();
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
    }
}

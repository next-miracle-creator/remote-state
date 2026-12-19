// Remote probe: one read-only POSIX sh script per host over ssh.
// The script is self-contained; nothing needs to be installed remotely.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::model::{
    fnum, num, Fs, Gpu, HostInfo, HpcData, HpcGpu, HpcProcess, HpcReservation, HpcRules, HpcWindow,
    Proc,
};

pub const PROBE: &str = r#"#!/bin/sh
# remote-state read-only probe. Emits tab-separated typed records.
LC_ALL=C
export LC_ALL
# `set -- $line` below splits df output; never let a glob in a mount name
# expand into local paths.
set -f
TMO=""
command -v timeout >/dev/null 2>&1 && TMO=timeout

# Portable timeout for df/tegrastats on hosts without GNU timeout. A process
# stuck in uninterruptible I/O can outlive these signals, but the client-side
# probe timeout still cuts the ssh session, so the tool never hangs.
run_limited() {
    secs=$1
    shift
    if [ -n "$TMO" ]; then
        "$TMO" "$secs" "$@"
        return $?
    fi
    "$@" &
    pid=$!
    ( sleep "$secs"; kill -TERM "$pid" 2>/dev/null; sleep 1; kill -KILL "$pid" 2>/dev/null ) &
    watcher=$!
    wait "$pid"
    rc=$?
    kill -TERM "$watcher" 2>/dev/null
    wait "$watcher" 2>/dev/null
    return $rc
}

trim() {
    s=$1
    s=${s#"${s%%[![:space:]]*}"}
    s=${s%"${s##*[![:space:]]}"}
    printf '%s' "$s"
}

# `ps` is surprisingly slow on big nodes; /proc + /etc/passwd is O(1).
user_for_pid() {
    [ -r "/proc/$1/status" ] || { printf '%s' '-'; return 0; }
    u=$(awk '/^Uid:/{print $2; exit}' "/proc/$1/status" 2>/dev/null)
    [ -n "$u" ] || { printf '%s' '-'; return 0; }
    n=$(awk -F: -v u="$u" '$3 == u {print $1; exit}' /etc/passwd 2>/dev/null)
    [ -n "$n" ] || n=$u
    printf '%s' "$n"
}

# Container id from the process cgroup, without Docker privileges. cgroup v1
# uses /docker/<id>, v2 uses /docker/<id> too, and systemd scopes use
# docker-<id>.scope.
container_id_for() {
    [ -r "/proc/$1/cgroup" ] || return 0
    sed -n 's#.*[dD]ocker[-/]\([0-9a-fA-F]\{64\}\).*#\1#p' "/proc/$1/cgroup" 2>/dev/null |
        head -n 1 | tr 'A-F' 'a-f'
}

hostn=$(hostname 2>/dev/null)
[ -n "$hostn" ] || hostn=$(uname -n 2>/dev/null)
[ -n "$hostn" ] || hostn=-
kern=$(uname -sr 2>/dev/null)
[ -n "$kern" ] || kern=-
cores=$(nproc 2>/dev/null)
[ -n "$cores" ] || cores=$(getconf _NPROCESSORS_ONLN 2>/dev/null)
[ -n "$cores" ] || cores=-
l1=-1; l2=-1; l3=-1
if [ -r /proc/loadavg ]; then
    read -r l1 l2 l3 _ < /proc/loadavg
fi
up=-1
if [ -r /proc/uptime ]; then
    up=$(cut -d. -f1 /proc/uptime 2>/dev/null)
    [ -n "$up" ] || up=-1
fi
printf 'H\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$hostn" "$kern" "$cores" "$l1" "$l2" "$l3" "$up"

if [ "${RS_MEM:-1}" = "1" ] && [ -r /proc/meminfo ]; then
    awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} END{if (t) printf "M\t%s\t%s\n", t, a+0}' /proc/meminfo
fi

if [ "${RS_GPU:-1}" = "1" ] && command -v nvidia-smi >/dev/null 2>&1; then
    # The UUID rides along with the GPU query, so attaching compute apps to a
    # card costs no extra nvidia-smi invocation.
    nvidia-smi --query-gpu=index,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,uuid \
        --format=csv,noheader,nounits 2>/dev/null |
    while IFS=, read -r idx gname util mu mt tp pw uuid; do
        idx=$(trim "$idx"); gname=$(trim "$gname"); util=$(trim "$util")
        mu=$(trim "$mu"); mt=$(trim "$mt"); tp=$(trim "$tp"); pw=$(trim "$pw")
        uuid=$(trim "$uuid")
        [ -n "$gname" ] || continue
        case $idx in ''|*[!0-9]*) idx=0 ;; esac
        case $util in ''|*N/A*|*Not*) util=-1 ;; esac
        case $mu in ''|*N/A*|*Not*) mu=-1 ;; esac
        case $mt in ''|*N/A*|*Not*) mt=-1 ;; esac
        case $tp in ''|*N/A*|*Not*) tp=-1 ;; esac
        case $pw in ''|*N/A*|*Not*) pw=-1 ;; esac
        printf 'G\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$idx" "$gname" "$util" "$mu" "$mt" "$tp" "$pw"
        [ -n "$uuid" ] && printf 'U\t%s\t%s\n' "$idx" "$uuid"
    done

    if [ "${RS_PROCS:-1}" = "1" ]; then
        # One docker query per host, not per process. The id -> name pairs go
        # to the client, which joins them with the process rows. If Docker is
        # absent or the socket is not readable there are no D rows, and the
        # cgroup id is still shown, so no sudo is required.
        if command -v docker >/dev/null 2>&1; then
            run_limited 2 docker ps --no-trunc --format '{{.ID}} {{.Names}}' 2>/dev/null |
            while read -r cid cname; do
                [ -n "$cid" ] && printf 'D\t%s\t%s\n' "$cid" "$cname"
            done
        fi
        nvidia-smi --query-compute-apps=pid,used_memory,process_name,gpu_uuid \
            --format=csv,noheader,nounits 2>/dev/null |
        while IFS=, read -r pid mem pname uuid; do
            pid=$(trim "$pid"); mem=$(trim "$mem"); pname=$(trim "$pname")
            uuid=$(trim "$uuid")
            case $pid in ''|*N/A*|*[!0-9]*) continue ;; esac
            case $mem in ''|*N/A*) mem=-1 ;; esac
            cid=$(container_id_for "$pid")
            # Inside a container the Unix user is normally root; skip that
            # lookup when the cgroup already identifies the container.
            if [ -n "$cid" ]; then
                usr=-
            else
                usr=$(user_for_pid "$pid")
            fi
            [ -n "$cid" ] || cid=-
            pname=$(printf '%s' "$pname" | tr '\t|' '  ')
            printf 'P\t%s\t%s\t%s\t%s\t%s\t%s\n' \
                "$pid" "${usr:--}" "$mem" "$pname" "${uuid:--}" "$cid"
        done
    fi
fi

# Jetson: nvidia-smi reports N/A for utilization/VRAM; tegrastats has the truth.
if [ "${RS_GPU:-1}" = "1" ] && command -v tegrastats >/dev/null 2>&1; then
    ts=$(run_limited 3 tegrastats --interval 500 2>/dev/null | head -n 1)
    if [ -n "$ts" ]; then
        util=$(printf '%s\n' "$ts" | sed -n 's/.*GR3D_FREQ \([0-9][0-9]*\)%.*/\1/p')
        ram=$(printf '%s\n' "$ts" | sed -n 's/.*RAM \([0-9][0-9]*\)\/\([0-9][0-9]*\)MB.*/\1 \2/p')
        tp=$(printf '%s\n' "$ts" | sed -n 's/.*gpu@\([0-9.]*\)C.*/\1/p')
        pw=$(printf '%s\n' "$ts" | sed -n 's/.*VDD_GPU_SOC \([0-9][0-9]*\)mW.*/\1/p')
        ru=-1; rt=-1
        if [ -n "$ram" ]; then
            ru=${ram%% *}; rt=${ram##* }
        fi
        printf 'J\t0\tOrin\t%s\t%s\t%s\t%s\t%s\n' "${util:--1}" "$ru" "$rt" "${tp:--1}" "${pw:--1}"
    fi
fi

# Read-only reservation queries. Only hosts named by the local display config
# set RS_HPC=1, so a coincidental `hpc` binary elsewhere is never called.
if [ "${RS_HPC:-0}" = "1" ] && command -v hpc >/dev/null 2>&1; then
    info=$(run_limited 3 hpc info 2>/dev/null | tr -d '\r\n')
    [ -n "$info" ] && printf 'R\tinfo\t%s\n' "$info"
    # A planning scan only needs rules + the requested windows; owners and
    # bookings would cost two extra daemon calls per probe for nothing.
    if [ "${RS_HPC_EXTRA:-1}" = "1" ]; then
        status=$(run_limited 3 hpc status 2>/dev/null | tr -d '\r\n')
        [ -n "$status" ] && printf 'R\tstatus\t%s\n' "$status"
        list=$(run_limited 3 hpc list --all --active 2>/dev/null | tr -d '\r\n')
        [ -n "$list" ] && printf 'R\tlist\t%s\n' "$list"
    fi
    for w in ${RS_HPC_WINDOWS:-}; do
        hpc_start=${w%%/*}
        hpc_duration=${w##*/}
        avail=$(run_limited 3 hpc avail --start "$hpc_start" \
            --duration "$hpc_duration" 2>/dev/null | tr -d '\r\n')
        [ -n "$avail" ] && printf 'R\tavail\t%s\n' "$avail"
    done
fi

# Disk stats change slowly; the client asks for them on a longer interval.
if [ "${RS_DISK:-1}" = "1" ] && [ -r /proc/mounts ]; then
    while read -r src mnt fst opts rest; do
        case $fst in
            tmpfs|devtmpfs|devpts|sysfs|proc|cgroup|cgroup2|securityfs|pstore|bpf|debugfs|tracefs|configfs|fusectl|mqueue|hugetlbfs|ramfs|autofs|efivarfs|squashfs|overlay|nsfs|binfmt_misc|rpc_pipefs|selinuxfs)
                continue ;;
        esac
        mnt=$(printf '%b' "$mnt")
        src=$(printf '%b' "$src")
        case $mnt in
            /boot|/boot/*|/snap/*|/var/snap/*|/var/lib/snapd/*|/run/*|/sys/*|/proc/*|/dev/*)
                continue ;;
        esac
        [ -d "$mnt" ] || continue
        line=$(run_limited 2 df -P -k "$mnt" 2>/dev/null | tail -n 1)
        set -- $line
        tot=${2:--1}; used=${3:--1}; avail=${4:--1}
        case $tot in ''|*[!0-9]*) continue ;; esac
        case $used in ''|*[!0-9]*) continue ;; esac
        case $avail in ''|*[!0-9]*) continue ;; esac
        if [ "$tot" -lt 1048576 ] && [ "$mnt" != / ]; then
            continue
        fi
        printf 'F\t%s\t%s\t%s\t%s\t%s\t%s\n' "$mnt" "$fst" "$src" "$tot" "$used" "$avail"
    done < /proc/mounts
fi
"#;

#[derive(Clone, Debug)]
pub struct SshOpts {
    /// ssh executable; wrappers and tests can substitute their own.
    pub ssh: String,
    pub connect_timeout: u64,
    pub probe_timeout: u64,
    pub debug: bool,
    pub control_path: Option<PathBuf>,
    // Probe scope: only collect what the selected view actually displays.
    pub gpu: bool,
    pub procs: bool,
    pub mem: bool,
    /// Hosts with a read-only reservation backend and optional window.
    pub reservations: Vec<crate::local::Reservation>,
    /// Explicit windows (`+start/duration`) to query for every backend host.
    /// Empty means "use the window from the local reservation directive".
    pub hpc_windows: Vec<String>,
    /// Ask for `hpc status` and `hpc list` too (owners, bookings). The
    /// planning view turns this off: it is one snapshot and needs neither.
    pub hpc_extra: bool,
}

impl SshOpts {
    pub fn args(&self) -> Vec<String> {
        let mut a = vec![
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            format!("ConnectTimeout={}", self.connect_timeout.max(1)),
            "-o".into(),
            "ClearAllForwardings=yes".into(),
            "-o".into(),
            "ForwardAgent=no".into(),
            "-o".into(),
            "ForwardX11=no".into(),
            "-o".into(),
            "ForwardX11Trusted=no".into(),
            "-o".into(),
            "RequestTTY=no".into(),
            "-o".into(),
            "KbdInteractiveAuthentication=no".into(),
        ];
        if self.debug {
            a.push("-v".into());
            a.push("-o".into());
            a.push("LogLevel=DEBUG1".into());
        } else {
            a.push("-o".into());
            a.push("LogLevel=INFO".into());
        }
        if let Some(cp) = &self.control_path {
            a.push("-o".into());
            a.push("ControlMaster=auto".into());
            a.push("-o".into());
            a.push(format!("ControlPath={}", cp.display()));
            a.push("-o".into());
            a.push("ControlPersist=90".into());
        } else {
            // One-shot probes must never ride on a ControlMaster the user
            // already has open for this host: that session may be carrying
            // LocalForward/RemoteForward ports. `-S none` equivalent.
            a.push("-o".into());
            a.push("ControlMaster=no".into());
            a.push("-o".into());
            a.push("ControlPath=none".into());
        }
        a
    }
}

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub online: bool,
    pub error: Option<String>,
    pub info: Option<HostInfo>,
    pub gpus: Vec<Gpu>,
    pub procs: Vec<Proc>,
    pub fs: Vec<Fs>,
    /// Reservation-backend snapshot when the host answered `hpc` queries.
    pub hpc: Option<HpcData>,
    pub disk_fetched: bool,
    /// End-to-end probe time, including connection setup and the remote script.
    pub probe_ms: u64,
    /// The SSH transport was refused before authentication (for example a
    /// busy login node at its `MaxStartups` limit). Worth an immediate retry,
    /// and not evidence that the host itself went away.
    pub retryable: bool,
}

/// Number of SSH attempts for one probe. A shared login node can refuse a
/// brand-new connection while still running every existing session; the next
/// attempt a second later usually gets in.
const MAX_ATTEMPTS: u32 = 3;

pub fn run(alias: &str, opts: &SshOpts, disk: bool) -> Outcome {
    let started = Instant::now();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut o = run_once(alias, opts, disk);
        o.probe_ms = started.elapsed().as_millis() as u64;
        if o.online || !o.retryable || attempt >= MAX_ATTEMPTS {
            if !o.online && o.retryable {
                let msg = o.error.take().unwrap_or_else(|| "ssh failed".into());
                o.error = Some(format!(
                    "{msg} (refused before auth {attempt}×; busy login node / MaxStartups)"
                ));
            }
            return o;
        }
        std::thread::sleep(retry_pause(attempt));
    }
}

/// Short, jittered pause so several hosts probing at once do not retry in
/// lockstep against the same gateway.
fn retry_pause(attempt: u32) -> Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis() as u64 % 250)
        .unwrap_or(0);
    Duration::from_millis(300 + 250 * u64::from(attempt.saturating_sub(1)) + jitter)
}

/// Detect the pre-auth refusals worth retrying. A timeout, DNS failure or
/// auth failure is not retried here: the host is genuinely unreachable or the
/// credentials are wrong, and repeating the probe only hides that.
fn retryable_ssh_error(stderr: &str, elapsed: Duration) -> bool {
    let low = stderr.to_ascii_lowercase();
    low.contains("exceeded maxstartups")
        || low.contains("kex_exchange_identification")
        || (elapsed < Duration::from_secs(5)
            && (low.contains("connection closed by") || low.contains("connection reset by peer")))
}

fn run_once(alias: &str, opts: &SshOpts, disk: bool) -> Outcome {
    let started = Instant::now();
    let reservation = opts
        .reservations
        .iter()
        .find(|r| r.host.eq_ignore_ascii_case(alias));
    // Explicit scan windows win; otherwise the configured single window is the
    // only thing asked about. Values were validated to `[+0-9hmd/]`, so they
    // are safe in the shell word list.
    let mut windows: Vec<String> = if opts.hpc_windows.is_empty() {
        reservation
            .and_then(|r| r.window.clone())
            .into_iter()
            .collect()
    } else {
        opts.hpc_windows.clone()
    };
    windows.retain(|w| crate::local::valid_window(w));
    let windows = windows.join(" ");
    let mut cmd = Command::new(&opts.ssh);
    cmd.args(opts.args())
        .arg(alias)
        .arg(format!(
            "RS_DISK={} RS_GPU={} RS_PROCS={} RS_MEM={} RS_HPC={} RS_HPC_EXTRA={} RS_HPC_WINDOWS='{}' sh -s",
            if disk { 1 } else { 0 },
            if opts.gpu { 1 } else { 0 },
            if opts.procs { 1 } else { 0 },
            if opts.mem { 1 } else { 0 },
            if reservation.is_some() { 1 } else { 0 },
            if opts.hpc_extra { 1 } else { 0 },
            windows,
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Outcome {
                error: Some(format!("cannot run ssh: {e}")),
                probe_ms: started.elapsed().as_millis() as u64,
                ..Default::default()
            }
        }
    };

    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(PROBE.as_bytes());
    }

    let mut out_pipe = child.stdout.take().unwrap();
    let out_h = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out_pipe.read_to_end(&mut v);
        v
    });
    let mut err_pipe = child.stderr.take().unwrap();
    let err_h = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err_pipe.read_to_end(&mut v);
        v
    });

    let deadline = Instant::now() + Duration::from_secs(opts.probe_timeout.max(1));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break None,
        }
    };

    let out = out_h.join().unwrap_or_default();
    let err = err_h.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err);

    let ok = matches!(&status, Some(s) if s.success()) && !out.is_empty();
    if !ok {
        let elapsed = started.elapsed();
        let retryable = !timed_out && retryable_ssh_error(&stderr, elapsed);
        let mut msg = if timed_out {
            format!("timed out after {}s", opts.probe_timeout)
        } else {
            ssh_error(&stderr, status.as_ref().and_then(|s| s.code()))
        };
        if opts.debug && !stderr.trim().is_empty() {
            msg = format!("{} | {}", msg, stderr.trim().replace(['\t', '\n'], " "));
        }
        return Outcome {
            online: false,
            error: Some(msg),
            probe_ms: elapsed.as_millis() as u64,
            retryable,
            ..Default::default()
        };
    }

    let text = String::from_utf8_lossy(&out);
    let mut outcome = parse(&text);
    outcome.online = true;
    if opts.hpc_windows.is_empty() {
        if let (Some(hpc), Some(r)) = (outcome.hpc.as_mut(), reservation) {
            hpc.window = r.window.clone();
        }
    }
    outcome.disk_fetched = disk;
    outcome.probe_ms = started.elapsed().as_millis() as u64;
    outcome
}

/// Remote text is untrusted for terminal purposes: a hostname, process name or
/// mount can contain control characters, and writing ESC/OSC straight to the
/// terminal would let the remote side manipulate it. Replace every control
/// character with a space before it reaches the renderer or the clipboard.
fn clean(s: &str) -> String {
    if s.chars().any(|c| c.is_control()) {
        s.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    } else {
        s.to_string()
    }
}

fn ssh_error(stderr: &str, code: Option<i32>) -> String {
    let needles = [
        "permission denied",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "no route to host",
        "could not resolve",
        "host key verification",
        "connection closed by",
    ];
    for line in stderr.lines().rev() {
        let low = line.to_ascii_lowercase();
        if needles.iter().any(|n| low.contains(n)) {
            return clean(line.trim());
        }
    }
    if let Some(l) = stderr.lines().rev().find(|l| !l.trim().is_empty()) {
        return clean(l.trim());
    }
    match code {
        Some(c) => format!("ssh failed (rc={c})"),
        None => "ssh failed".to_string(),
    }
}

pub fn parse(text: &str) -> Outcome {
    let mut o = Outcome::default();
    let mut info = HostInfo::default();
    let mut have_info = false;
    let mut gpus: Vec<Gpu> = Vec::new();
    let mut procs: Vec<Proc> = Vec::new();
    let mut fs: Vec<Fs> = Vec::new();
    let mut gpu_by_uuid: HashMap<String, i64> = HashMap::new();
    let mut docker_names: HashMap<String, String> = HashMap::new();
    let mut hpc_raw: HashMap<String, serde_json::Value> = HashMap::new();
    let mut hpc_windows: Vec<serde_json::Value> = Vec::new();

    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.first().copied() {
            Some("H") if f.len() >= 8 => {
                info.hostname = clean(f[1]);
                info.kernel = clean(f[2]);
                info.nproc = num(f[3]);
                info.load = [fnum(f[4]), fnum(f[5]), fnum(f[6])];
                info.uptime = num(f[7]);
                have_info = true;
            }
            Some("M") if f.len() >= 3 => {
                info.mem_total = num(f[1]);
                info.mem_avail = num(f[2]);
                have_info = true;
            }
            Some("G") if f.len() >= 8 => {
                gpus.push(Gpu {
                    index: num(f[1]),
                    name: clean(f[2]),
                    util: num(f[3]),
                    mem_used: num(f[4]),
                    mem_total: num(f[5]),
                    temp: num(f[6]),
                    power: fnum(f[7]),
                    shared: false,
                    ..Default::default()
                });
            }
            Some("J") if f.len() >= 8 => {
                gpus.push(Gpu {
                    index: num(f[1]),
                    name: if f[2].is_empty() {
                        "Orin".into()
                    } else {
                        clean(f[2])
                    },
                    util: num(f[3]),
                    mem_used: num(f[4]),
                    mem_total: num(f[5]),
                    temp: num(f[6]),
                    power: fnum(f[7]) / 1000.0,
                    shared: true,
                    ..Default::default()
                });
            }
            Some("U") if f.len() >= 3 => {
                gpu_by_uuid.insert(clean(f[2]), num(f[1]));
            }
            Some("D") if f.len() >= 3 => {
                docker_names.insert(clean(f[1]), clean(f[2]));
            }
            Some("P") if f.len() >= 5 => {
                let uuid = f.get(5).map(|s| clean(s)).unwrap_or_default();
                let container_id = f
                    .get(6)
                    .map(|s| clean(s))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "-".into());
                procs.push(Proc {
                    pid: num(f[1]),
                    user: clean(f[2]),
                    mem: num(f[3]),
                    cmd: clean(f[4]),
                    gpu: gpu_by_uuid.get(&uuid).copied().unwrap_or(-1),
                    container_id,
                    container: "-".into(),
                });
            }
            Some("R") if f.len() >= 3 => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(f[2]) {
                    if f[1] == "avail" {
                        hpc_windows.push(v);
                    } else {
                        hpc_raw.insert(clean(f[1]), v);
                    }
                }
            }
            Some("F") if f.len() >= 7 => {
                fs.push(Fs {
                    mount: clean(f[1]),
                    fstype: clean(f[2]),
                    source: clean(f[3]),
                    size: num(f[4]),
                    used: num(f[5]),
                    avail: num(f[6]),
                });
            }
            _ => {}
        }
    }

    // On Jetson nvidia-smi also emits rows with N/A fields; prefer tegrastats.
    if gpus.iter().any(|g| g.shared) {
        gpus.retain(|g| g.shared);
    }
    gpus.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.name.cmp(&b.name)));

    // Join the one-per-host Docker id -> name map with the process rows.
    for p in &mut procs {
        if p.container == "-" {
            if let Some(name) = docker_names.get(&p.container_id) {
                if !name.is_empty() {
                    p.container = name.clone();
                }
            }
        }
    }

    // Reservation backend: authoritative per-card availability and, when the
    // configured host also answered `hpc status`, real owners behind containers.
    if let Some(info) = hpc_raw.get("info") {
        let hpc = build_hpc(
            info,
            hpc_raw.get("status"),
            hpc_raw.get("list"),
            &hpc_windows,
        );
        apply_hpc(&mut gpus, &mut procs, &hpc);
        o.hpc = Some(hpc);
    }

    // Keep one row per pid (highest memory) for compute apps.
    procs.sort_by_key(|p| Reverse(p.mem));
    let mut seen = std::collections::HashSet::new();
    procs.retain(|p| seen.insert(p.pid));

    o.info = if have_info { Some(info) } else { None };
    o.gpus = gpus;
    o.procs = procs;
    o.fs = fs;
    o
}

fn j_i64(v: Option<&serde_json::Value>) -> i64 {
    match v {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(serde_json::Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn j_str(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => clean(s),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn j_arr_i64(v: Option<&serde_json::Value>) -> Vec<i64> {
    v.and_then(|v| v.as_array())
        .map(|a| a.iter().map(|x| j_i64(Some(x))).collect())
        .unwrap_or_default()
}

fn hpc_gpu(v: &serde_json::Value) -> HpcGpu {
    HpcGpu {
        index: j_i64(v.get("index")),
        capacity_gb: j_i64(v.get("capacity_gb")),
        available_gb: j_i64(v.get("available_gb")),
        reserved_peak_gb: j_i64(v.get("reserved_peak_gb")),
        needs_reservation: v
            .get("needs_reservation")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        used_mem_mib: j_i64(v.get("used_mem_mib")),
        free_mem_mib: j_i64(v.get("free_mem_mib")),
    }
}

fn hpc_gpus(v: Option<&serde_json::Value>) -> Vec<HpcGpu> {
    v.and_then(|v| v.get("gpus"))
        .and_then(|v| v.as_array())
        .map(|a| a.iter().map(hpc_gpu).collect())
        .unwrap_or_default()
}

/// `{"gpus":[2,3],"min_gb":40}` -> `Some(([2,3], 40))`.
fn hpc_rule(v: Option<&serde_json::Value>, gb_key: &str) -> Option<(Vec<i64>, i64)> {
    let v = v?;
    let gpus = j_arr_i64(v.get("gpus"));
    let gb = j_i64(v.get(gb_key));
    if gpus.is_empty() || gb <= 0 {
        return None;
    }
    Some((gpus, gb))
}

fn build_hpc(
    info: &serde_json::Value,
    status: Option<&serde_json::Value>,
    list: Option<&serde_json::Value>,
    avails: &[serde_json::Value],
) -> HpcData {
    let mut rules = HpcRules {
        required: j_arr_i64(info.get("reservation_required_gpus")),
        no_reservation: j_arr_i64(info.get("no_reservation_needed_gpus")),
        max_gpus_without_auth: j_i64(info.get("max_gpus_without_auth")),
        grace_minutes: j_i64(info.get("grace_period_minutes")),
        low_util_pct: j_i64(info.get("low_util_threshold_percent")),
        low_util_window_min: j_i64(info.get("low_util_window_minutes")),
        min_mem: Vec::new(),
        max_mem: Vec::new(),
    };
    if let Some(r) = hpc_rule(info.get("min_reservation_memory"), "min_gb") {
        rules.min_mem.push(r);
    }
    if let Some(r) = hpc_rule(info.get("max_reservation_memory"), "max_gb") {
        rules.max_mem.push(r);
    }

    let mut bookings: Vec<HpcReservation> = list
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|v| HpcReservation {
                    id: j_i64(v.get("id")),
                    gpu: j_i64(v.get("gpu_id")),
                    memory_gb: j_i64(v.get("memory_gb")),
                    start: j_str(v.get("start_time")),
                    end: j_str(v.get("end_time")),
                    reason: j_str(v.get("reason")),
                    state: j_str(v.get("state")),
                    user: j_str(v.get("user")),
                })
                .collect()
        })
        .unwrap_or_default();
    bookings.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.id.cmp(&b.id)));

    let mut processes: Vec<HpcProcess> = Vec::new();
    if let Some(gpus) = status.and_then(|v| v.as_array()) {
        for g in gpus {
            let index = j_i64(g.get("index"));
            if let Some(ps) = g.get("processes").and_then(|v| v.as_array()) {
                for p in ps {
                    let container = j_str(p.get("container_name"));
                    let container = if container == "host" {
                        String::new()
                    } else {
                        container
                    };
                    processes.push(HpcProcess {
                        pid: j_i64(p.get("pid")),
                        gpu: index,
                        name: j_str(p.get("name")),
                        user: j_str(p.get("user")),
                        container_id: j_str(p.get("container_id")),
                        container,
                        mem_mib: j_i64(p.get("used_mem_mib")),
                    });
                }
            }
        }
    }

    let windows: Vec<HpcWindow> = avails
        .iter()
        .map(|v| HpcWindow {
            start: j_str(v.get("start_time")),
            end: j_str(v.get("end_time")),
            gpus: hpc_gpus(Some(v)),
        })
        .collect();
    // The single-window views (`all`/`gpu`/`reserve`) annotate with the first
    // queried window; the planning view walks the whole list.
    let first = windows.first();

    HpcData {
        user: j_str(info.get("user")),
        rules,
        gpus: hpc_gpus(Some(info)),
        window_start: first.map(|w| w.start.clone()).unwrap_or_default(),
        window_end: first.map(|w| w.end.clone()).unwrap_or_default(),
        window_gpus: first.map(|w| w.gpus.clone()).unwrap_or_default(),
        windows,
        bookings,
        processes,
        window: None,
    }
}

/// Fold backend figures into the probe rows. Bookable VRAM, never raw free
/// VRAM, is what a fit decision on such a host must use.
fn apply_hpc(gpus: &mut [Gpu], procs: &mut [Proc], hpc: &HpcData) {
    for g in gpus.iter_mut() {
        let Some(eff) = hpc.gpu(g.index) else {
            continue;
        };
        let now = hpc.gpus.iter().find(|x| x.index == g.index);
        g.capacity_mib = eff.capacity_gb * 1024;
        g.bookable_mib = Some(eff.available_gb * 1024);
        g.bookable_now_mib = now.map(|x| x.available_gb * 1024);
        g.reserved_mib = eff.reserved_peak_gb * 1024;
        g.reservation_required = eff.needs_reservation;
        if eff.needs_reservation {
            g.min_reserve_mib = hpc.rules.min_for(g.index) * 1024;
            g.max_reserve_mib = hpc.rules.max_for(g.index) * 1024;
        }
    }

    let by_pid: HashMap<i64, &HpcProcess> = hpc.processes.iter().map(|p| (p.pid, p)).collect();
    for p in procs.iter_mut() {
        let Some(hp) = by_pid.get(&p.pid) else {
            continue;
        };
        if p.gpu < 0 {
            p.gpu = hp.gpu;
        }
        if (p.user == "-" || p.user.is_empty()) && !hp.user.is_empty() {
            p.user = hp.user.clone();
        }
        if (p.container_id == "-" || p.container_id.is_empty()) && !hp.container_id.is_empty() {
            p.container_id = hp.container_id.clone();
        }
        if (p.container == "-" || p.container.is_empty()) && !hp.container.is_empty() {
            p.container = hp.container.clone();
        }
    }
}

/// Run `ssh -O exit` for every host so no master outlives the UI.
pub fn close_masters(hosts: &[String], opts: &SshOpts) {
    let cp = match &opts.control_path {
        Some(p) => p.clone(),
        None => return,
    };
    let mut handles = Vec::new();
    let ssh = opts.ssh.clone();
    for h in hosts {
        let h = h.clone();
        let cp = cp.clone();
        let ssh = ssh.clone();
        handles.push(std::thread::spawn(move || {
            let mut cmd = Command::new(&ssh);
            cmd.arg("-o")
                .arg("BatchMode=yes")
                .arg("-o")
                .arg(format!("ControlPath={}", cp.display()))
                .arg("-O")
                .arg("exit")
                .arg(&h)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = cmd.status();
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{gpu_avail_mib, gpu_fits, Need};

    #[test]
    fn parses_records_and_strips_terminal_control_characters() {
        let text = "H\thost\x1b[2J\tLinux 6.1\t8\t0.5\t0.4\t0.3\t1000\n\
                    M\t16000000\t8000000\n\
                    G\t0\tNVIDIA A100\x1b[31m\t10\t40960\t81920\t50\t100.5\n\
                    G\t1\tNVIDIA H100\tN/A\tN/A\t81920\tN/A\tN/A\n\
                    U\t0\tGPU-aaa\n\
                    U\t1\tGPU-bbb\n\
                    D\tf8a0d5bc53bd474dc0d68eaf3813e9829396653ec02afb9609a1b21c6e695be2\ttrain-a\n\
                    P\t123\talice\t4096\tpython\x1b]0;x\x07\tGPU-aaa\tf8a0d5bc53bd474dc0d68eaf3813e9829396653ec02afb9609a1b21c6e695be2\n\
                    P\t123\talice\t2048\tpython duplicate\tGPU-aaa\t-\n\
                    P\t124\tbob\t512\tserve\tGPU-bbb\t-\n\
                    F\t/work\tnfs4\t192.0.2.10:/work\t1000\t500\t500\n";
        let o = parse(text);
        let info = o.info.expect("host info");
        assert_eq!(info.hostname, "host [2J");
        assert_eq!(info.nproc, 8);
        assert_eq!(o.gpus.len(), 2);
        assert_eq!(o.gpus[1].util, -1);
        assert_eq!(o.gpus[1].mem_used, -1);
        assert!(!o.gpus[0].name.contains('\x1b'));
        assert_eq!(o.procs.len(), 2, "one row per pid");
        assert_eq!(o.procs[0].mem, 4096);
        assert_eq!(o.procs[0].gpu, 0, "uuid maps to the card index");
        assert_eq!(o.procs[0].container, "train-a");
        assert!(o.procs[0].container_id.starts_with("f8a0"));
        assert_eq!(o.procs[0].owner_label(), "container train-a");
        assert_eq!(o.procs[1].gpu, 1);
        assert_eq!(o.procs[1].owner_label(), "user bob");
        assert!(!o.procs[0].cmd.contains('\x1b'));
        assert_eq!(o.fs[0].mount, "/work");
    }

    #[test]
    fn reservation_backend_marks_bookable_memory_and_enriches_owners() {
        let info = r#"{"user":"alice","reservation_required_gpus":[1],"no_reservation_needed_gpus":[0],"max_gpus_without_auth":2,"grace_period_minutes":15,"low_util_threshold_percent":50,"low_util_window_minutes":60,"min_reservation_memory":{"gpus":[1],"min_gb":40},"gpus":[{"index":0,"capacity_gb":80,"used_mem_mib":0,"free_mem_mib":81920,"reserved_peak_gb":0,"available_gb":80,"needs_reservation":false},{"index":1,"capacity_gb":80,"used_mem_mib":40960,"free_mem_mib":40960,"reserved_peak_gb":56,"available_gb":24,"needs_reservation":true}]}"#;
        let avail = r#"{"start_time":"2026-01-01T10:00:00+08:00","end_time":"2026-01-01T14:00:00+08:00","gpus":[{"index":0,"capacity_gb":80,"reserved_peak_gb":0,"available_gb":80,"needs_reservation":false},{"index":1,"capacity_gb":80,"reserved_peak_gb":80,"available_gb":0,"needs_reservation":true}]}"#;
        let status = r#"[{"index":0,"processes":[]},{"index":1,"processes":[{"pid":123,"name":"python","used_mem_mib":1024,"user":"alice","container_id":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff","container_name":"train-a"},{"pid":124,"name":"serve","used_mem_mib":2048,"user":"bob","container_name":"host"}]}]"#;
        let list = r#"[{"id":7,"user":"bob","gpu_id":1,"memory_gb":56,"start_time":"2026-01-01T00:00:00+08:00","end_time":"2026-01-02T00:00:00+08:00","created_at":"2025-12-31T20:00:00+08:00","reason":"training","state":"active"}]"#;
        let text = format!(
            "G\t0\tNVIDIA A100\t5\t0\t81920\t40\t100\n\
             G\t1\tNVIDIA A100\t90\t40960\t81920\t60\t200\n\
             U\t0\tGPU-aaa\nU\t1\tGPU-bbb\n\
             P\t123\t-\t1024\tpython\tGPU-bbb\t-\n\
             P\t124\tbob\t2048\tserve\tGPU-bbb\t-\n\
             R\tinfo\t{info}\nR\tavail\t{avail}\nR\tstatus\t{status}\nR\tlist\t{list}\n"
        );
        let o = parse(&text);
        let hpc = o.hpc.expect("reservation snapshot");
        assert_eq!(hpc.user, "alice");
        assert_eq!(hpc.rules.required, vec![1]);
        assert_eq!(hpc.rules.min_for(1), 40);
        assert_eq!(hpc.window_start, "2026-01-01T10:00:00+08:00");

        let need = Need {
            cards: 1,
            free_mib: 24 * 1024,
        };
        // 24G is available now (info) but the window is fully reserved.
        assert_eq!(o.gpus[1].bookable_now_mib, Some(24 * 1024));
        assert_eq!(o.gpus[1].bookable_mib, Some(0));
        assert_eq!(o.gpus[1].reserved_mib, 80 * 1024);
        assert_eq!(o.gpus[1].capacity_mib, 80 * 1024);
        assert!(o.gpus[1].reservation_required);
        assert_eq!(o.gpus[1].min_reserve_mib, 40 * 1024);
        assert!(
            gpu_fits(&o.gpus[1], &need, None).is_none(),
            "window is full"
        );
        // A card without backend data still falls back to hardware free VRAM.
        assert_eq!(gpu_avail_mib(&o.gpus[1]), Some(0));

        let p = o.procs.iter().find(|p| p.pid == 123).expect("proc 123");
        assert_eq!(p.user, "alice", "owner comes from hpc status");
        assert_eq!(p.container, "train-a");
        assert_eq!(hpc.bookings.len(), 1);
        assert_eq!(hpc.processes.len(), 2);
        assert!(hpc.processes.iter().any(|p| p.container == "train-a"));
        assert_eq!(hpc.windows.len(), 1);
        assert_eq!(hpc.windows[0].gpus[1].available_gb, 0);
    }

    #[test]
    fn parses_every_avail_record_as_a_window() {
        let info = r#"{"user":"alice","reservation_required_gpus":[1],"gpus":[]}"#;
        let a1 = r#"{"start_time":"2026-01-01T10:00:00+08:00","end_time":"2026-01-01T14:00:00+08:00","gpus":[{"index":1,"capacity_gb":80,"available_gb":0,"needs_reservation":true}]}"#;
        let a2 = r#"{"start_time":"2026-01-01T12:00:00+08:00","end_time":"2026-01-01T16:00:00+08:00","gpus":[{"index":1,"capacity_gb":80,"available_gb":40,"needs_reservation":true}]}"#;
        let text = format!("R\tinfo\t{info}\nR\tavail\t{a1}\nR\tavail\t{a2}\n");
        let hpc = parse(&text).hpc.expect("reservation snapshot");
        assert_eq!(hpc.windows.len(), 2);
        assert_eq!(hpc.windows[0].gpus[0].available_gb, 0);
        assert_eq!(hpc.windows[1].gpus[0].available_gb, 40);
        // The single-window views mirror the first queried window.
        assert_eq!(hpc.window_start, "2026-01-01T10:00:00+08:00");
        assert_eq!(hpc.window_gpus.len(), 1);
        assert_eq!(hpc.window_gpus[0].available_gb, 0);
    }

    #[test]
    fn classifies_pre_auth_refusals_as_retryable() {
        let fast = Duration::from_millis(140);
        let slow = Duration::from_secs(30);
        assert!(retryable_ssh_error(
            "kex_exchange_identification: banner line 0: Exceeded MaxStartups\n\
             Connection closed by 192.0.2.10 port 22",
            fast
        ));
        assert!(retryable_ssh_error(
            "Connection closed by 192.0.2.10 port 22",
            fast
        ));
        // A timeout or auth failure is a different problem, not a busy gateway.
        assert!(!retryable_ssh_error(
            "ssh: connect to host 192.0.2.10 port 22: Connection timed out",
            slow
        ));
        assert!(!retryable_ssh_error(
            "alice@192.0.2.10: Permission denied (publickey)",
            fast
        ));
        assert!(!retryable_ssh_error(
            "Connection closed by 192.0.2.10",
            slow
        ));
    }

    #[test]
    fn ssh_arguments_keep_forwarding_isolated() {
        let opts = |control_path| SshOpts {
            ssh: "ssh".into(),
            connect_timeout: 4,
            probe_timeout: 10,
            debug: false,
            control_path,
            gpu: true,
            procs: false,
            mem: false,
            reservations: Vec::new(),
            hpc_windows: Vec::new(),
            hpc_extra: true,
        };
        let one_shot = opts(None).args().join(" ");
        assert!(one_shot.contains("BatchMode=yes"));
        assert!(one_shot.contains("ClearAllForwardings=yes"));
        assert!(one_shot.contains("ForwardAgent=no"));
        assert!(one_shot.contains("ControlMaster=no"));
        assert!(one_shot.contains("ControlPath=none"));

        let watch = opts(Some(PathBuf::from("/tmp/rs/%C"))).args().join(" ");
        assert!(watch.contains("ClearAllForwardings=yes"));
        assert!(watch.contains("ControlMaster=auto"));
        assert!(watch.contains("ControlPersist=90"));
        assert!(!watch.contains("ControlMaster=no"));
    }

    #[test]
    fn jetson_rows_win_over_nvidia_smi_na_rows() {
        let text = "G\t0\tOrin (nvgpu)\tN/A\tN/A\tN/A\tN/A\tN/A\n\
                    J\t0\tOrin\t55\t3000\t8000\t45\t12000\n";
        let o = parse(text);
        assert_eq!(o.gpus.len(), 1);
        assert!(o.gpus[0].shared);
        assert_eq!(o.gpus[0].util, 55);
        assert_eq!(o.gpus[0].power, 12.0);
    }
}

// Remote probe: one read-only POSIX sh script per host over ssh.
// The script is self-contained; nothing needs to be installed remotely.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::model::{fnum, num, Fs, Gpu, HostInfo, Proc};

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
    let mut cmd = Command::new(&opts.ssh);
    cmd.args(opts.args())
        .arg(alias)
        .arg(format!(
            "RS_DISK={} RS_GPU={} RS_PROCS={} RS_MEM={} sh -s",
            if disk { 1 } else { 0 },
            if opts.gpu { 1 } else { 0 },
            if opts.procs { 1 } else { 0 },
            if opts.mem { 1 } else { 0 },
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

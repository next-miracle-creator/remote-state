// Remote probe: one read-only POSIX sh script per host over ssh.
// The script is self-contained; nothing needs to be installed remotely.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::ext::ExtData;
use crate::model::{
    fnum, num, Domain, DomainState, Fs, Gpu, HostInfo, ProbeStatus, ProbeWarning, Proc, WarningKind,
};

/// One extension record line (`<tag>\t<fields...>`) collected by the parser.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtraRecord {
    pub tag: String,
    pub fields: Vec<String>,
}

/// One extension domain state line (`S <domain> <state>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraDomain {
    pub name: String,
    pub state: DomainState,
}

pub const PROBE: &str = r#"#!/bin/sh
# remote-state read-only probe. Emits tab-separated typed records.
LC_ALL=C
export LC_ALL
TAB=$(printf '\t')
# `set -- $line` below splits df output; never let a glob in a mount name
# expand into local paths.
set -f

TMO=""
# GNU timeout gives a fast synchronous bound. BusyBox timeout lacks the same
# options, so anything else uses the /proc-based runner below.
if command -v timeout >/dev/null 2>&1 &&
    timeout --version 2>/dev/null | grep -q "GNU coreutils"; then
    TMO=timeout
fi

# Private scratch directory for bounded outputs.
TMPD=""
if command -v mktemp >/dev/null 2>&1; then
    TMPD=$(mktemp -d "${TMPDIR:-/tmp}/remote-state.XXXXXX" 2>/dev/null)
fi
if [ -z "$TMPD" ]; then
    TMPD="${TMPDIR:-/tmp}/remote-state.$$"
    (umask 077; mkdir "$TMPD" 2>/dev/null) || TMPD=""
fi
cleanup() {
    if [ -n "$TMPD" ] && [ -d "$TMPD" ]; then
        rm -rf "$TMPD"
    fi
}
trap cleanup 0 1 2 15

_rtf_ticks=0
_rtf_pid=
_rtf_out=
_rl_seq=0

# Return 0 once PID has exited (gone or zombie). Reads /proc directly so
# polling does not spawn a helper every tick. Sets pst in the current shell.
proc_done() {
    pst=Z
    [ -r "/proc/$1/status" ] || return 0
    while IFS= read -r _pd_line; do
        case $_pd_line in
            State:*)
                pst=${_pd_line#State:}
                pst=${pst#"${pst%%[![:space:]]*}"}
                pst=${pst%%[!A-Z]*}
                break
                ;;
        esac
    done < "/proc/$1/status" 2>/dev/null
    [ -z "$pst" ] || [ "$pst" = "Z" ]
}

# Run a command with output in FILE and a hard wall-clock bound. On timeout a
# process stuck in uninterruptible I/O may outlive every signal; this runner
# never blocks waiting for it, so one hung mount cannot stall the probe.
run_to_file() {
    _rtf_out=$1
    _rtf_secs=$2
    shift 2
    : > "$_rtf_out" 2>/dev/null || true
    "$@" >"$_rtf_out" 2>/dev/null </dev/null &
    _rtf_pid=$!
    _rtf_ticks=$((_rtf_secs * 20))
    while :; do
        if proc_done "$_rtf_pid"; then
            wait "$_rtf_pid" 2>/dev/null
            return $?
        fi
        [ "$_rtf_ticks" -gt 0 ] || break
        sleep 0.05
        _rtf_ticks=$((_rtf_ticks - 1))
    done
    kill -TERM "$_rtf_pid" 2>/dev/null
    _rtf_ticks=10
    while [ "$_rtf_ticks" -gt 0 ]; do
        if proc_done "$_rtf_pid"; then
            wait "$_rtf_pid" 2>/dev/null
            return 124
        fi
        sleep 0.05
        _rtf_ticks=$((_rtf_ticks - 1))
    done
    kill -KILL "$_rtf_pid" 2>/dev/null
    _rtf_ticks=4
    while [ "$_rtf_ticks" -gt 0 ]; do
        if proc_done "$_rtf_pid"; then
            wait "$_rtf_pid" 2>/dev/null
            return 124
        fi
        sleep 0.05
        _rtf_ticks=$((_rtf_ticks - 1))
    done
    return 124
}

# Portable bounded command. Output goes to stdout, status 124 on timeout.
run_limited() {
    _rl_secs=$1
    shift
    if [ -n "$TMO" ]; then
        "$TMO" -k 1 "$_rl_secs" "$@"
        return $?
    fi
    if [ -z "$TMPD" ]; then
        "$@"
        return $?
    fi
    _rl_seq=$((_rl_seq + 1))
    _rl_out="$TMPD/rl.$$.$_rl_seq"
    run_to_file "$_rl_out" "$_rl_secs" "$@"
    _rl_rc=$?
    [ -f "$_rl_out" ] && cat "$_rl_out"
    rm -f "$_rl_out"
    return $_rl_rc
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

# Seconds this pid has been running, from /proc/<pid>/stat field 22 (starttime
# in clock ticks since boot) and /proc/uptime. -1 when it cannot be read; the
# value is only a stable tie-break for equal-memory containers.
runtime_for_pid() {
    [ -r "/proc/$1/stat" ] && [ -r /proc/uptime ] || { printf '%s' '-1'; return 0; }
    _rf_st=$(awk '{n=split($0,a,")"); if (n>=2) {split(a[n],b," "); print b[20]}}' \
        "/proc/$1/stat" 2>/dev/null)
    case $_rf_st in ''|*[!0-9]*) printf '%s' '-1'; return 0 ;; esac
    _rf_up=$(cut -d. -f1 /proc/uptime 2>/dev/null)
    case $_rf_up in ''|*[!0-9]*) printf '%s' '-1'; return 0 ;; esac
    _rf_hz=$(getconf CLK_TCK 2>/dev/null)
    case $_rf_hz in ''|*[!0-9]*) _rf_hz=100 ;; esac
    _rf_rt=$((_rf_up - _rf_st / _rf_hz))
    [ "$_rf_rt" -ge 0 ] || _rf_rt=0
    printf '%s' "$_rf_rt"
}

emit_fs() {
    _ef_mnt=$1
    _ef_fst=$2
    _ef_src=$3
    set -- $4
    _ef_tot=${2:--1}
    _ef_used=${3:--1}
    _ef_avail=${4:--1}
    case $_ef_tot in ''|*[!0-9]*) return 0 ;; esac
    case $_ef_used in ''|*[!0-9]*) return 0 ;; esac
    case $_ef_avail in ''|*[!0-9]*) return 0 ;; esac
    if [ "$_ef_tot" -lt 1048576 ] && [ "$_ef_mnt" != / ]; then
        return 0
    fi
    printf 'F\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$_ef_mnt" "$_ef_fst" "$_ef_src" "$_ef_tot" "$_ef_used" "$_ef_avail"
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
printf 'S\tsystem\tok\n'

if [ "${RS_MEM:-1}" = "1" ] && [ -r /proc/meminfo ]; then
    awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} END{if (t) printf "M\t%s\t%s\n", t, a+0}' /proc/meminfo
fi

# Start disk jobs before the slow GPU/extension queries. They use only /proc/mounts
# and df, so overlapping them hides an unresponsive NFS mount under other work.
disk_parallel=0
dseq=0
if [ "${RS_DISK:-1}" = "1" ] && [ -r /proc/mounts ] && [ -n "$TMPD" ]; then
    disk_parallel=1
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
        dseq=$((dseq + 1))
        printf '%s\t%s\t%s\n' "$mnt" "$fst" "$src" > "$TMPD/dm.$dseq"
        (
            trap - 0 1 2 15
            _rl_seq=$((10000 + dseq))
            dout=$(run_limited 2 df -P -k "$mnt" 2>/dev/null)
            drc=$?
            if [ "$drc" -eq 124 ]; then
                : > "$TMPD/dt.$dseq"
            elif [ "$drc" -eq 0 ] && [ -n "$dout" ]; then
                printf '%s\n' "$dout" > "$TMPD/dr.$dseq"
            fi
            : > "$TMPD/dd.$dseq"
        ) >/dev/null 2>&1 </dev/null &
    done < /proc/mounts
fi

gpu_rc=-1
gpu_xml=""
ts=""
if [ "${RS_GPU:-1}" = "1" ] && command -v nvidia-smi >/dev/null 2>&1; then
    # One XML query carries both cards and compute apps. Two CSV queries cost
    # two slow driver round trips (about 18s on a slow host); the XML snapshot
    # is parsed here so only small G/U/P records cross the SSH session.
    have_docker=0
    if [ "${RS_PROCS:-1}" = "1" ] && command -v docker >/dev/null 2>&1; then
        have_docker=1
        if [ -n "$TMPD" ]; then
            (
                trap - 0 1 2 15
                _rl_seq=20000
                dout=$(run_limited 2 docker ps --no-trunc --format '{{.ID}} {{.Names}}' 2>/dev/null)
                drc=$?
                if [ "$drc" -eq 0 ] && [ -n "$dout" ]; then
                    printf '%s\n' "$dout" > "$TMPD/docker.out"
                fi
                : > "$TMPD/docker.done"
            ) >/dev/null 2>&1 </dev/null &
        fi
    fi
    gpu_xml=$(run_limited 10 nvidia-smi -q -x 2>/dev/null)
    gpu_rc=$?
    if [ "$gpu_rc" -eq 124 ]; then
        printf 'W\tgpu\ttimeout\t-\tnvidia-smi timed out after 10s\n'
    elif [ "$gpu_rc" -eq 0 ] && [ -n "$gpu_xml" ]; then
        printf '%s\n' "$gpu_xml" | awk -v procs="${RS_PROCS:-1}" '
BEGIN {
    in_gpu = 0; idx = -1; name = ""; uuid = "";
    util = -1; mem_used = -1; mem_total = -1; temp = -1;
    p_draw = -1; p_inst = -1; p_avg = -1;
    section = ""; in_proc = 0; np = 0;
}
function clean_tag(s) {
    sub(/^[ \t]*/, "", s)
    sub(/<[^>]*>/, "", s)
    sub(/<\/?[^>]*>.*/, "", s)
    return s
}
function numval(s) {
    if (match(s, /-?[0-9]+(\.[0-9]+)?/)) return substr(s, RSTART, RLENGTH)
    return -1
}
$0 ~ /^[ \t]*<gpu / {
    in_gpu = 1; idx = idx + 1
    name = ""; uuid = ""; util = -1; mem_used = -1; mem_total = -1; temp = -1
    p_draw = -1; p_inst = -1; p_avg = -1
    section = ""; in_proc = 0; np = 0
    next
}
$0 ~ /^[ \t]*<\/gpu>/ {
    if (in_gpu && name != "") {
        power = (p_inst != -1) ? p_inst : ((p_draw != -1) ? p_draw : p_avg)
        printf "G\t%d\t%s\t%s\t%s\t%s\t%s\t%s\n", idx, name, util, mem_used, mem_total, temp, power
        if (uuid != "") printf "U\t%d\t%s\n", idx, uuid
        if (procs == "1") {
            for (i = 1; i <= np; i++)
                printf "Q\t%s\t%s\t%s\t%s\n", ppid[i], pmem[i], pname[i], uuid
        }
    }
    in_gpu = 0; section = ""
    next
}
in_gpu && /^[ \t]*<product_name>/ && name == "" { name = clean_tag($0); next }
in_gpu && /^[ \t]*<uuid>/ && uuid == "" { v = clean_tag($0); if (v != "") uuid = v; next }
in_gpu && /^[ \t]*<fb_memory_usage>/ { section = "fb"; next }
in_gpu && /^[ \t]*<\/fb_memory_usage>/ { section = ""; next }
in_gpu && /^[ \t]*<utilization>/ { section = "util"; next }
in_gpu && /^[ \t]*<\/utilization>/ { section = ""; next }
in_gpu && /^[ \t]*<temperature>/ { section = "temp"; next }
in_gpu && /^[ \t]*<\/temperature>/ { section = ""; next }
in_gpu && /^[ \t]*<gpu_power_readings>/ { section = "power"; next }
in_gpu && /^[ \t]*<\/gpu_power_readings>/ { section = ""; next }
in_gpu && /^[ \t]*<power_readings>/ { section = "power"; next }
in_gpu && /^[ \t]*<\/power_readings>/ { section = ""; next }
in_gpu && /^[ \t]*<processes>/ { section = "proc"; next }
in_gpu && /^[ \t]*<\/processes>/ { section = ""; next }
in_gpu && /^[ \t]*<process_info>/ {
    if (section == "proc") { in_proc = 1; cpid = ""; ctype = ""; cpname = ""; cmem = -1 }
    next
}
in_gpu && /^[ \t]*<\/process_info>/ {
    if (in_proc) {
        if (ctype == "C" && cpid ~ /^[0-9]+$/) {
            np++; ppid[np] = cpid; pmem[np] = cmem
            gsub(/\t/, " ", cpname); pname[np] = cpname
        }
        in_proc = 0
    }
    next
}
in_proc && /^[ \t]*<pid>/ { cpid = clean_tag($0); next }
in_proc && /^[ \t]*<type>/ { ctype = clean_tag($0); next }
in_proc && /^[ \t]*<process_name>/ { cpname = clean_tag($0); next }
in_proc && /^[ \t]*<used_memory>/ { cmem = numval(clean_tag($0)); next }
section == "fb" && /^[ \t]*<total>/ { mem_total = numval(clean_tag($0)); next }
section == "fb" && /^[ \t]*<used>/ { mem_used = numval(clean_tag($0)); next }
section == "util" && /^[ \t]*<gpu_util>/ { util = numval(clean_tag($0)); next }
section == "temp" && /^[ \t]*<gpu_temp>/ { temp = numval(clean_tag($0)); next }
section == "power" && /^[ \t]*<power_draw>/ { p_draw = numval(clean_tag($0)); next }
section == "power" && /^[ \t]*<instant_power_draw>/ { p_inst = numval(clean_tag($0)); next }
section == "power" && /^[ \t]*<average_power_draw>/ { p_avg = numval(clean_tag($0)); next }
' | while IFS="$TAB" read -r tag f1 f2 f3 f4 f5 f6 f7; do
            case $tag in
                G)
                    printf 'G\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
                        "$f1" "$f2" "$f3" "$f4" "$f5" "$f6" "$f7"
                    ;;
                U)
                    printf 'U\t%s\t%s\n' "$f1" "$f2"
                    ;;
                Q)
                    cid=$(container_id_for "$f1")
                    if [ -n "$cid" ]; then
                        usr=-
                    else
                        usr=$(user_for_pid "$f1")
                    fi
                    [ -n "$cid" ] || cid=-
                    rt=$(runtime_for_pid "$f1")
                    printf 'P\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
                        "$f1" "${usr:--}" "$f2" "$f3" "$f4" "$cid" "$rt"
                    ;;
            esac
        done
    fi

    if [ "$have_docker" = "1" ]; then
        # One docker query per host, not per process. The id -> name pairs go
        # to the client, which joins them with the process rows. If Docker is
        # absent or the socket is not readable there are no D rows, and the
        # cgroup id is still shown, so no sudo is required.
        if [ -n "$TMPD" ]; then
            dt=50
            while [ ! -f "$TMPD/docker.done" ] && [ "$dt" -gt 0 ]; do
                sleep 0.05
                dt=$((dt - 1))
            done
            if [ -f "$TMPD/docker.out" ]; then
                while read -r cid cname; do
                    [ -n "$cid" ] && printf 'D\t%s\t%s\n' "$cid" "$cname"
                done < "$TMPD/docker.out"
            fi
        else
            run_limited 2 docker ps --no-trunc --format '{{.ID}} {{.Names}}' 2>/dev/null |
            while read -r cid cname; do
                [ -n "$cid" ] && printf 'D\t%s\t%s\n' "$cid" "$cname"
            done
        fi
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

# Close the GPU/process domains with an explicit state so the client never has
# to infer them from a warning string or a global "complete" flag.
if [ "${RS_GPU:-1}" != "1" ]; then
    printf 'S\tgpu\tskipped\n'
elif [ "$gpu_rc" -eq 0 ] && [ -n "$gpu_xml" ]; then
    printf 'S\tgpu\tok\n'
elif [ -n "$ts" ]; then
    printf 'S\tgpu\tok\n'
elif [ "$gpu_rc" -eq 124 ]; then
    printf 'S\tgpu\tunknown\n'
elif command -v nvidia-smi >/dev/null 2>&1 || command -v tegrastats >/dev/null 2>&1; then
    printf 'S\tgpu\tunknown\n'
else
    printf 'S\tgpu\tunsupported\n'
fi
if [ "${RS_PROCS:-1}" != "1" ]; then
    printf 'S\tprocesses\tskipped\n'
elif { [ "$gpu_rc" -eq 0 ] && [ -n "$gpu_xml" ]; } || [ -n "$ts" ]; then
    printf 'S\tprocesses\tok\n'
elif command -v nvidia-smi >/dev/null 2>&1 || command -v tegrastats >/dev/null 2>&1; then
    printf 'S\tprocesses\tunknown\n'
else
    printf 'S\tprocesses\tunsupported\n'
fi

# Disk stats change slowly; the client asks for them on a longer interval.
# Mounts are probed without stat()ing them first: `[ -d /nas0 ]` itself blocks
# when an NFS server is unresponsive. Jobs were launched above and only need
# their bounded results collected here.
if [ "${RS_DISK:-1}" = "1" ] && [ -r /proc/mounts ]; then
    if [ "$disk_parallel" = "1" ]; then
        if [ "$dseq" -gt 0 ]; then
            ticks=70
            while [ "$ticks" -gt 0 ]; do
                pending=0
                j=1
                while [ "$j" -le "$dseq" ]; do
                    [ -f "$TMPD/dd.$j" ] || pending=$((pending + 1))
                    j=$((j + 1))
                done
                [ "$pending" -eq 0 ] && break
                sleep 0.05
                ticks=$((ticks - 1))
            done
            j=1
            while [ "$j" -le "$dseq" ]; do
                if IFS="$TAB" read -r mnt fst src < "$TMPD/dm.$j" 2>/dev/null; then
                    if [ -f "$TMPD/dr.$j" ]; then
                        line=$(tail -n 1 "$TMPD/dr.$j" 2>/dev/null)
                        emit_fs "$mnt" "$fst" "$src" "$line"
                    elif [ -f "$TMPD/dt.$j" ] || [ ! -f "$TMPD/dd.$j" ]; then
                        printf 'W\tstorage\ttimeout\t%s\t%s probe timed out\n' "$mnt" "$mnt"
                    fi
                fi
                j=$((j + 1))
            done
        fi
    else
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
            dout=$(run_limited 2 df -P -k "$mnt" 2>/dev/null)
            drc=$?
            if [ "$drc" -eq 124 ]; then
                printf 'W\tstorage\ttimeout\t%s\t%s probe timed out\n' "$mnt" "$mnt"
                continue
            fi
            [ "$drc" -eq 0 ] || continue
            line=$(printf '%s\n' "$dout" | tail -n 1)
            emit_fs "$mnt" "$fst" "$src" "$line"
        done < /proc/mounts
    fi
    printf 'S\tstorage\tok\n'
else
    printf 'S\tstorage\tskipped\n'
fi
printf 'E\t1\n'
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
    /// Extension request payload (site-specific probe options).
    pub ext: ExtData,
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

    /// Arguments for an interactive remote TUI session: same isolated SSH
    /// options, but the `-o RequestTTY=no` pair is removed cleanly (never
    /// leave a dangling `-o`) and `-t` forces a remote pseudo-terminal.
    pub fn tty_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut it = self.args().into_iter().peekable();
        while let Some(arg) = it.next() {
            if arg == "-o" && it.peek().map(String::as_str) == Some("RequestTTY=no") {
                it.next();
                continue;
            }
            out.push(arg);
        }
        out.push("-t".into());
        out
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
    /// Extension-decoded probe payload.
    pub ext: Option<ExtData>,
    /// End-to-end probe time, including connection setup and the remote script.
    pub probe_ms: u64,
    /// The SSH transport was refused before authentication (for example a
    /// busy login node at its `MaxStartups` limit). Worth an immediate retry,
    /// and not evidence that the host itself went away.
    pub retryable: bool,
    /// Per-domain state and structured warnings for this snapshot. This
    /// replaces the old global `complete`/`disk_complete`/`warnings` trio:
    /// a storage failure no longer makes GPU completeness unknown.
    pub probe: ProbeStatus,
}

/// Number of SSH attempts for one probe. A shared login node can refuse a
/// brand-new connection while still running every existing session; the next
/// attempt a second later usually gets in.
const MAX_ATTEMPTS: u32 = 4;
/// A retryable failure that took seconds (for example a banner-exchange
/// timeout that waits out ConnectTimeout) is expensive; retry it once, not
/// three more times, so one silent gateway port cannot occupy a host for 18s.
const SLOW_RETRY_ATTEMPTS: u32 = 2;
const SLOW_RETRY_MS: u64 = 2_000;

pub fn run(alias: &str, opts: &SshOpts, disk: bool) -> Outcome {
    let started = Instant::now();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut o = run_once(alias, opts, disk);
        let attempt_ms = o.probe_ms;
        o.probe_ms = started.elapsed().as_millis() as u64;
        let max_attempts = if attempt_ms >= SLOW_RETRY_MS {
            SLOW_RETRY_ATTEMPTS
        } else {
            MAX_ATTEMPTS
        };
        if o.online || !o.retryable || attempt >= max_attempts {
            if !o.online && o.retryable {
                let msg = o.error.take().unwrap_or_else(|| "ssh failed".into());
                o.error = Some(format!(
                    "{msg} (pre-auth transport failure {attempt}×; busy gateway / MaxStartups)"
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
        || low.contains("banner exchange")
        || (elapsed < Duration::from_secs(5)
            && (low.contains("connection closed by") || low.contains("connection reset by peer")))
}

/// True once the remote script emitted its host-info record. That record is
/// printed immediately after the shell starts, so it proves SSH reached the
/// host even if a later subsystem stalls.
fn has_host_record(text: &str) -> bool {
    text.lines().any(|line| {
        let mut fields = line.split('\t');
        fields.next() == Some("H") && fields.count() >= 7
    })
}

/// Quote a probe environment value for a POSIX shell command line.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn run_once(alias: &str, opts: &SshOpts, disk: bool) -> Outcome {
    let started = Instant::now();
    let mut env_parts = vec![
        format!("RS_DISK={}", if disk { 1 } else { 0 }),
        format!("RS_GPU={}", if opts.gpu { 1 } else { 0 }),
        format!("RS_PROCS={}", if opts.procs { 1 } else { 0 }),
        format!("RS_MEM={}", if opts.mem { 1 } else { 0 }),
    ];
    for (key, value) in crate::ext::get().probe_env(alias, opts) {
        env_parts.push(format!("{key}={}", sh_quote(&value)));
    }
    let mut cmd = Command::new(&opts.ssh);
    cmd.args(opts.args())
        .arg(alias)
        .arg(format!("{} sh -s", env_parts.join(" ")))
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
        let extra = crate::ext::get().probe_script();
        let _ = si.write_all(PROBE.trim_end().as_bytes());
        if !extra.is_empty() {
            let _ = si.write_all(b"\n");
            let _ = si.write_all(extra.trim_end().as_bytes());
        }
        let _ = si.write_all(b"\n");
    }

    let (out_tx, out_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let mut out_pipe = child.stdout.take().unwrap();
    let out_h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match out_pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut err_pipe = child.stderr.take().unwrap();
    let err_h = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err_pipe.read_to_end(&mut v);
        v
    });

    let timeout = Duration::from_secs(opts.probe_timeout.max(1));
    // Once the host has started answering, reset the idle clock on every
    // chunk. A slow-but-progressing host (for example one nvidia-smi snapshot
    // taking ~9s) must not be killed at the same instant an unrelated host
    // that never connected would be. The small grace lets a remote command
    // that is finishing its own bounded timeout emit its warning record.
    let grace = if opts.probe_timeout >= 5 {
        Duration::from_secs(2)
    } else {
        Duration::ZERO
    };
    let mut deadline = started + timeout;
    let mut out: Vec<u8> = Vec::new();
    let mut timed_out = false;
    let status = loop {
        let mut got = false;
        while let Ok(chunk) = out_rx.try_recv() {
            out.extend_from_slice(&chunk);
            got = true;
        }
        if got {
            deadline = Instant::now() + timeout + grace;
        }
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

    let _ = out_h.join();
    while let Ok(chunk) = out_rx.try_recv() {
        out.extend_from_slice(&chunk);
    }
    let err = err_h.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err);
    let elapsed = started.elapsed();

    let ok = matches!(&status, Some(s) if s.success()) && !out.is_empty();
    let text = String::from_utf8_lossy(&out);
    let (mut outcome, stated) = parse_full(&text, Some(opts));
    if ok {
        outcome.online = true;
        let requested = Requested::from(opts, disk);
        outcome.probe = finalize_status(outcome.probe, stated, requested, true, opts, disk);
        crate::ext::get().post_probe(opts, alias, &mut outcome);
        outcome.probe_ms = elapsed.as_millis() as u64;
        return outcome;
    }

    // A timeout or dropped session after the H record is a partial sample, not
    // an unreachable host. Keep only what arrived; unreported domains stay
    // unknown and are never backfilled from a previous snapshot.
    if has_host_record(&text) {
        outcome.online = true;
        let requested = Requested::from(opts, disk);
        outcome.probe = finalize_status(outcome.probe, stated, requested, false, opts, disk);
        let reason = if timed_out {
            format!(
                "probe timed out after {}s; partial data",
                opts.probe_timeout
            )
        } else {
            format!(
                "{}; partial data",
                ssh_error(&stderr, status.as_ref().and_then(|s| s.code()))
            )
        };
        let already = outcome
            .probe
            .warnings
            .iter()
            .any(|w| w.domain == Domain::Transport || w.kind == WarningKind::Timeout);
        if !already {
            outcome.probe.warnings.insert(
                0,
                ProbeWarning::new(Domain::Transport, WarningKind::Partial, reason),
            );
        }
        outcome.retryable = false;
        outcome.error = None;
        crate::ext::get().post_probe(opts, alias, &mut outcome);
        outcome.probe_ms = elapsed.as_millis() as u64;
        return outcome;
    }

    let retryable = !timed_out && retryable_ssh_error(&stderr, elapsed);
    let mut msg = if timed_out {
        format!("timed out after {}s", opts.probe_timeout)
    } else {
        ssh_error(&stderr, status.as_ref().and_then(|s| s.code()))
    };
    if opts.debug && !stderr.trim().is_empty() {
        msg = format!("{} | {}", msg, stderr.trim().replace(['\t', '\n'], " "));
    }
    Outcome {
        online: false,
        error: Some(msg),
        probe_ms: elapsed.as_millis() as u64,
        retryable,
        ..Default::default()
    }
}

/// Which domains this probe asked the remote script to collect.
#[derive(Clone, Copy, Debug)]
struct Requested {
    gpu: bool,
    processes: bool,
    storage: bool,
}

impl Requested {
    fn from(opts: &SshOpts, disk: bool) -> Self {
        Self {
            gpu: opts.gpu,
            processes: opts.procs,
            storage: disk,
        }
    }
}

/// Normalize a parsed stream against what was requested. On a clean exit a
/// domain the script never closed (legacy stream) is `Ok`; an explicit
/// `unknown`/`unsupported` the script reported is preserved. Domains that were
/// never requested are `Skipped`, not unknown.
fn finalize_status(
    mut probe: ProbeStatus,
    stated: [bool; 4],
    req: Requested,
    clean_exit: bool,
    opts: &SshOpts,
    disk: bool,
) -> ProbeStatus {
    if !req.gpu {
        probe.gpu = DomainState::Skipped;
    } else if clean_exit && !stated[1] {
        probe.gpu = DomainState::Ok;
    }
    if !req.processes {
        probe.processes = DomainState::Skipped;
    } else if clean_exit && !stated[2] {
        probe.processes = DomainState::Ok;
    }
    if !req.storage {
        probe.storage = DomainState::Skipped;
    } else if clean_exit && !stated[3] {
        probe.storage = DomainState::Ok;
    }
    crate::ext::get().finalize_probe(opts, disk, &mut probe, clean_exit);
    probe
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
        "banner exchange",
        "kex_exchange_identification",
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

#[cfg(test)]
pub fn parse(text: &str) -> Outcome {
    parse_full(text, None).0
}

/// Parse plus which domains the stream stated explicitly (via `S` records). A
/// clean SSH exit can upgrade "not stated" domains to `Ok`, but must never
/// overwrite an explicit `unknown`/`unsupported` the script reported.
fn parse_full(text: &str, opts: Option<&SshOpts>) -> (Outcome, [bool; 4]) {
    let mut o = Outcome::default();
    let mut info = HostInfo::default();
    let mut have_info = false;
    let mut gpus: Vec<Gpu> = Vec::new();
    let mut procs: Vec<Proc> = Vec::new();
    let mut fs: Vec<Fs> = Vec::new();
    let mut gpu_by_uuid: HashMap<String, i64> = HashMap::new();
    let mut docker_names: HashMap<String, String> = HashMap::new();
    let mut warnings: Vec<ProbeWarning> = Vec::new();
    let mut extra_records: Vec<ExtraRecord> = Vec::new();
    let mut extra_domains: Vec<ExtraDomain> = Vec::new();
    // Explicit per-domain state from `S` section-closure records, in the order
    // system, gpu, processes, storage. `None` means "the script did not say",
    // which only happens for legacy streams and gets inferred below.
    let mut explicit: [Option<DomainState>; 4] = [None; 4];
    let mut complete = false;
    let mut legacy_disk = false;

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
                    usable_mib: None,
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
                    usable_mib: None,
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
                let runtime_secs = f.get(7).map(|s| num(s)).unwrap_or(-1);
                procs.push(Proc {
                    pid: num(f[1]),
                    user: clean(f[2]),
                    mem: num(f[3]),
                    cmd: clean(f[4]),
                    gpu: gpu_by_uuid.get(&uuid).copied().unwrap_or(-1),
                    container_id,
                    container: "-".into(),
                    runtime_secs,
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
            // Structured warning: W <domain> <kind> <target|-> <message>.
            Some("W") if f.len() >= 5 => {
                if let (Some(domain), Some(kind)) = (parse_domain(f[1]), parse_warning_kind(f[2])) {
                    let target = clean(f[3]);
                    let mut w = ProbeWarning {
                        domain,
                        kind,
                        target: if target.is_empty() || target == "-" {
                            None
                        } else {
                            Some(target)
                        },
                        message: clean(f[4]),
                    };
                    if w.message.is_empty() {
                        w.message = w.target.clone().unwrap_or_default();
                    }
                    warnings.push(w);
                } else {
                    warnings.push(legacy_warning(&clean(f[1]), clean(f[2])));
                }
            }
            // Legacy warning: W <domain> <message>.
            Some("W") if f.len() >= 3 => {
                warnings.push(legacy_warning(&clean(f[1]), clean(f[2])));
            }
            // Section closure: S <domain> <state>.
            Some("S") if f.len() >= 3 => {
                if let Some(idx) = domain_index(f[1]) {
                    if let Some(state) = parse_domain_state(f[2]) {
                        explicit[idx] = Some(state);
                    }
                } else if let Some(state) = parse_domain_state(f[2]) {
                    extra_domains.push(ExtraDomain {
                        name: clean(f[1]),
                        state,
                    });
                }
            }
            // Legacy disk sentinel: S disk.
            Some("S") if f.len() == 2 && f[1] == "disk" => {
                legacy_disk = true;
                explicit[3] = Some(DomainState::Ok);
            }
            Some("E") => {
                complete = true;
            }
            Some(tag) if crate::ext::get().probe_extra_tags().contains(&tag) => {
                extra_records.push(ExtraRecord {
                    tag: tag.to_string(),
                    fields: f[1..].iter().map(|s| clean(s)).collect(),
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

    // Fill any domain the script did not explicitly close. A complete legacy
    // stream with no GPU rows means "answered, no NVIDIA GPU"; a partial one
    // with rows means "some cards arrived"; anything else is unknown.
    let gpu_warned = warnings.iter().any(|w| w.domain == Domain::Gpu);
    let mut probe = ProbeStatus::default();
    probe.system = explicit[0].unwrap_or(if have_info {
        DomainState::Ok
    } else {
        DomainState::Unknown
    });
    probe.gpu = explicit[1].unwrap_or({
        if !gpus.is_empty() {
            if complete {
                DomainState::Ok
            } else {
                DomainState::Partial
            }
        } else if complete && !gpu_warned {
            DomainState::Ok
        } else {
            DomainState::Unknown
        }
    });
    probe.processes = explicit[2].unwrap_or(match probe.gpu {
        DomainState::Ok => DomainState::Ok,
        DomainState::Unsupported => DomainState::Unsupported,
        _ if !procs.is_empty() => DomainState::Partial,
        _ => DomainState::Unknown,
    });
    probe.storage = explicit[3].unwrap_or({
        if !fs.is_empty() {
            if complete {
                DomainState::Ok
            } else {
                DomainState::Partial
            }
        } else if complete || legacy_disk {
            DomainState::Ok
        } else {
            DomainState::Unknown
        }
    });
    probe.warnings = warnings;

    o.info = if have_info { Some(info) } else { None };
    o.gpus = gpus;
    o.procs = procs;
    o.fs = fs;
    o.probe = probe;
    crate::ext::get().parse_probe(opts, &extra_records, &extra_domains, complete, &mut o);
    let stated = explicit.map(|s| s.is_some());
    (o, stated)
}

fn domain_index(name: &str) -> Option<usize> {
    match name {
        "system" => Some(0),
        "gpu" | "gpus" => Some(1),
        "processes" | "proc" | "procs" => Some(2),
        "storage" | "disk" => Some(3),
        _ => None,
    }
}

fn parse_domain(name: &str) -> Option<Domain> {
    match name {
        "system" => Some(Domain::System),
        "gpu" | "gpus" => Some(Domain::Gpu),
        "processes" | "proc" | "procs" => Some(Domain::Processes),
        "storage" | "disk" => Some(Domain::Storage),
        "transport" => Some(Domain::Transport),
        _ => None,
    }
}

fn parse_domain_state(name: &str) -> Option<DomainState> {
    match name {
        "ok" => Some(DomainState::Ok),
        "partial" => Some(DomainState::Partial),
        "unsupported" => Some(DomainState::Unsupported),
        "skipped" => Some(DomainState::Skipped),
        "unknown" => Some(DomainState::Unknown),
        _ => None,
    }
}

fn parse_warning_kind(name: &str) -> Option<WarningKind> {
    match name {
        "timeout" => Some(WarningKind::Timeout),
        "partial" => Some(WarningKind::Partial),
        "error" => Some(WarningKind::Error),
        "unsupported" => Some(WarningKind::Unsupported),
        "warning" => Some(WarningKind::Other),
        _ => None,
    }
}

fn legacy_warning(domain: &str, message: String) -> ProbeWarning {
    let d = parse_domain(domain).unwrap_or(Domain::System);
    let kind = if message.contains("timed out") {
        WarningKind::Timeout
    } else if message.contains("partial") {
        WarningKind::Partial
    } else {
        WarningKind::Other
    };
    ProbeWarning {
        domain: d,
        kind,
        target: None,
        message: if message.is_empty() {
            domain.to_string()
        } else {
            message
        },
    }
}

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
        // Accepted TCP but no SSH banner in time: a loaded gateway, not a
        // dead host. Retry without waiting for the full probe timeout.
        assert!(retryable_ssh_error(
            "Connection timed out during banner exchange",
            slow
        ));
        assert!(retryable_ssh_error(
            "kex_exchange_identification: banner exchange: Connection from 192.0.2.10 timed out",
            slow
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
            ext: ExtData::default(),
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

        // TUI handoff removes the RequestTTY=no pair together and adds -t;
        // a dangling -o makes ssh print "no argument after keyword -o".
        for cp in [None, Some(PathBuf::from("/tmp/rs/%C"))] {
            let args = opts(cp).tty_args();
            assert!(args.iter().any(|a| a == "-t"), "{args:?}");
            assert!(!args.iter().any(|a| a == "RequestTTY=no"), "{args:?}");
            for (i, a) in args.iter().enumerate() {
                if a == "-o" {
                    assert!(
                        args.get(i + 1).is_some_and(|v| v.contains('=')),
                        "dangling -o in {args:?}"
                    );
                }
            }
        }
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
    fn probe_opts(ssh: &str, probe_timeout: u64) -> SshOpts {
        SshOpts {
            ssh: ssh.into(),
            connect_timeout: 2,
            probe_timeout,
            debug: false,
            control_path: None,
            gpu: true,
            procs: false,
            mem: true,
            ext: crate::ext::ExtData::default(),
        }
    }

    fn fake_ssh_script(dir: &std::path::Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("ssh");
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[test]
    fn parses_warning_and_completion_records() {
        let text = "H\thost\tLinux 6.1\t8\t0.1\t0.2\t0.3\t100\n\
                    G\t0\tNVIDIA A100\t5\t0\t81920\t40\t100\n\
                    W\tdisk\t/nas0 probe timed out\n\
                    W\tgpu\tnvidia-smi timed out after 10s\n\
                    S\tdisk\n\
                    E\t1\n";
        let o = parse(text);
        assert!(o.probe.system.is_ok());
        assert!(o.probe.storage.is_ok());
        let texts: Vec<String> = o.probe.warning_texts();
        assert_eq!(
            texts,
            vec![
                "storage: /nas0 probe timed out".to_string(),
                "gpu: nvidia-smi timed out after 10s".to_string()
            ]
        );
        // Synthetic records from older fake servers have no sentinels: the
        // system answered, but the other domains are unknown, not empty.
        let old = parse("H\thost\tLinux 6.1\t8\t0.1\t0.2\t0.3\t100\n");
        assert!(old.probe.system.is_ok());
        assert_eq!(old.probe.gpu, DomainState::Unknown);
        assert_eq!(old.probe.storage, DomainState::Unknown);
        assert!(!old.probe.complete());
    }

    #[test]
    fn timed_out_probe_with_host_record_stays_online_but_partial() {
        let dir = std::env::temp_dir().join(format!("rs-probe-partial-{}", std::process::id()));
        let script = "#!/bin/sh\n\
            cat >/dev/null\n\
            printf 'H\\tpartial\\tLinux 6.1\\t4\\t0.1\\t0.1\\t0.1\\t10\\n'\n\
            printf 'M\\t1024\\t512\\n'\n\
            printf 'F\\t/data\\text4\\t/dev/sda\\t1000000\\t10\\t990000\\n'\n\
            exec sleep 30\n";
        let ssh = fake_ssh_script(&dir, script);
        let opts = probe_opts(&ssh.display().to_string(), 1);
        let started = Instant::now();
        let o = run("partial", &opts, true);
        assert!(o.online, "H record proves the host answered");
        assert!(!o.probe.complete(), "probe was cut short");
        assert!(!o.probe.storage.is_ok(), "storage phase did not close");
        assert!(o.info.is_some());
        assert_eq!(o.fs.len(), 1);
        assert!(
            o.probe
                .warnings
                .iter()
                .any(|w| w.message.contains("timed out")),
            "{:?}",
            o.probe.warnings
        );
        assert!(!o.retryable);
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_session_after_host_record_is_partial_not_offline() {
        let dir = std::env::temp_dir().join(format!("rs-probe-drop-{}", std::process::id()));
        let script = "#!/bin/sh\n\
            cat >/dev/null\n\
            printf 'H\\tdropped\\tLinux 6.1\\t4\\t0.1\\t0.1\\t0.1\\t10\\n'\n\
            printf 'Connection closed by 192.0.2.10 port 22\\n' >&2\n\
            exit 255\n";
        let ssh = fake_ssh_script(&dir, script);
        let o = run("dropped", &probe_opts(&ssh.display().to_string(), 5), true);
        assert!(o.online);
        assert!(!o.probe.complete());
        assert!(
            o.probe
                .warnings
                .iter()
                .any(|w| w.message.contains("partial data")),
            "{:?}",
            o.probe.warnings
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn completed_probe_preserves_remote_warnings_and_disk_sentinel() {
        let dir = std::env::temp_dir().join(format!("rs-probe-warn-{}", std::process::id()));
        let script = "#!/bin/sh\n\
            cat >/dev/null\n\
            printf 'H\\twarned\\tLinux 6.1\\t4\\t0.1\\t0.1\\t0.1\\t10\\n'\n\
            printf 'W\\tdisk\\t/nas0 probe timed out\\n'\n\
            printf 'F\\t/data\\text4\\t/dev/sda\\t1000000\\t10\\t990000\\n'\n\
            printf 'S\\tdisk\\n'\n\
            printf 'E\\t1\\n'\n";
        let ssh = fake_ssh_script(&dir, script);
        let o = run("warned", &probe_opts(&ssh.display().to_string(), 5), true);
        assert!(o.online);
        assert!(o.probe.storage.is_ok());
        assert!(o.probe.storage.has_data());
        assert_eq!(
            o.probe.warning_texts(),
            vec!["storage: /nas0 probe timed out".to_string()]
        );
        assert_eq!(o.fs.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_script_uses_one_bounded_xml_snapshot_and_never_stats_mounts() {
        assert!(PROBE.contains("nvidia-smi -q -x"), "single XML snapshot");
        assert!(!PROBE.contains("--query-compute-apps"));
        assert!(!PROBE.contains("--query-gpu"));
        assert!(
            !PROBE.contains("[ -d \"$mnt\" ]"),
            "stat() before bounded df hangs on dead NFS mounts"
        );
        assert!(PROBE.contains("run_limited 2 df -P -k \"$mnt\""));
        assert!(PROBE.contains("W\\tstorage\\ttimeout"));
        assert!(PROBE.contains("S\\tstorage\\tok"));
        assert!(PROBE.contains("S\\tgpu\\t"));
        assert!(PROBE.contains("E\\t1"));
    }

    #[test]
    fn probe_script_is_valid_posix_shell() {
        use std::process::{Command, Stdio};
        let mut child = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run sh -n");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(PROBE.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "probe script syntax error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn xml_parser_emits_cards_and_compute_processes_only() {
        use std::process::Command;
        let start = PROBE
            .find("BEGIN {\n    in_gpu = 0;")
            .expect("awk program start");
        let tail = &PROBE[start..];
        let awk_end = tail
            .find("\n' | while IFS=\"$TAB\"")
            .expect("awk program end");
        let awk_program = &tail[..awk_end];
        let dir = std::env::temp_dir().join(format!("rs-probe-awk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let awk_file = dir.join("parse.awk");
        let xml_file = dir.join("smi.xml");
        std::fs::write(&awk_file, awk_program).unwrap();
        let xml = "<nvidia_smi_log>\n\
            \t<gpu id=\"00000000:01:00.0\">\n\
            \t\t<product_name>Test GPU</product_name>\n\
            \t\t<uuid>GPU-test</uuid>\n\
            \t\t<fb_memory_usage>\n\
            \t\t\t<total>81920 MiB</total>\n\
            \t\t\t<used>1024 MiB</used>\n\
            \t\t</fb_memory_usage>\n\
            \t\t<bar1_memory_usage>\n\
            \t\t\t<total>256 MiB</total>\n\
            \t\t\t<used>2 MiB</used>\n\
            \t\t</bar1_memory_usage>\n\
            \t\t<utilization>\n\
            \t\t\t<gpu_util>5 %</gpu_util>\n\
            \t\t</utilization>\n\
            \t\t<temperature>\n\
            \t\t\t<gpu_temp>40 C</gpu_temp>\n\
            \t\t</temperature>\n\
            \t\t<gpu_power_readings>\n\
            \t\t\t<average_power_draw>110.0 W</average_power_draw>\n\
            \t\t\t<instant_power_draw>120.5 W</instant_power_draw>\n\
            \t\t</gpu_power_readings>\n\
            \t\t<processes>\n\
            \t\t\t<process_info>\n\
            \t\t\t\t<pid>10</pid>\n\
            \t\t\t\t<type>G</type>\n\
            \t\t\t\t<process_name>xorg</process_name>\n\
            \t\t\t\t<used_memory>10 MiB</used_memory>\n\
            \t\t\t</process_info>\n\
            \t\t\t<process_info>\n\
            \t\t\t\t<pid>11</pid>\n\
            \t\t\t\t<type>C</type>\n\
            \t\t\t\t<process_name>python train</process_name>\n\
            \t\t\t\t<used_memory>2048 MiB</used_memory>\n\
            \t\t\t</process_info>\n\
            \t\t</processes>\n\
            \t</gpu>\n\
            </nvidia_smi_log>\n";
        std::fs::write(&xml_file, xml).unwrap();
        let out = Command::new("awk")
            .args(["-v", "procs=1", "-f"])
            .arg(&awk_file)
            .arg(&xml_file)
            .output()
            .expect("run awk");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("G\t0\tTest GPU\t5\t1024\t81920\t40\t120.5"),
            "{text}"
        );
        assert!(text.contains("U\t0\tGPU-test"), "{text}");
        assert!(
            text.contains("Q\t11\t2048\tpython train\tGPU-test"),
            "{text}"
        );
        assert!(!text.contains("xorg"), "graphics-only processes stay out");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

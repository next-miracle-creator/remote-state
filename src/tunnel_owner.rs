// Remote tunnel ownership (K1): every managed reverse tunnel runs a small
// POSIX helper on the remote host instead of `ssh -N`. The helper records the
// remote sshd session process (PID, boot id and /proc start time) that owns the
// forwarded port, and later lets remote-state terminate only that verified
// session when it becomes an orphan. It never searches by process name and
// never touches another user's process.
//
// State files live under `~/.local/state/remote-state/tunnels/` (0700 dir,
// 0600 file) and contain no secrets.

use crate::agent_ops::shell_quote;
use crate::net::NetChannel;

#[cfg(test)]
pub const OWNER_STATE_DIR_REL: &str = ".local/state/remote-state/tunnels";
pub const OWNER_ENV_MARKER: &str = "RS_TUNNEL_OWNER=1";

/// The remote command appended to the ssh argv in a LaunchAgent plist.
/// OpenSSH joins the remaining arguments and hands them to the remote login
/// shell, so the script is shell-quoted as one argument.
pub fn owner_command(channel: NetChannel, alias: &str, port: u16) -> String {
    format!(
        "RS_TUNNEL_OWNER=1 RS_OWNER_CHANNEL={} RS_OWNER_ALIAS={} RS_OWNER_PORT={} sh -c {}",
        shell_quote(channel.label()),
        shell_quote(alias),
        port,
        shell_quote(OWNER_SCRIPT)
    )
}

/// Whether parsed plist ProgramArguments carry the ownership helper instead
/// of the old `ssh -N` shape.
pub fn args_have_owner_helper<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter().any(|a| a.as_ref().contains(OWNER_ENV_MARKER))
}

const OWNER_SCRIPT: &str = r#"LC_ALL=C
export LC_ALL
umask 077
channel=${RS_OWNER_CHANNEL:-}
alias=${RS_OWNER_ALIAS:-}
port=${RS_OWNER_PORT:-}
case "$channel" in proxy|magpie) ;; *) exit 1 ;; esac
case "$alias" in ''|*[!A-Za-z0-9._-]*) exit 1 ;; esac
case "$port" in ''|*[!0-9]*) exit 1 ;; esac
[ -n "${HOME:-}" ] || exit 1
state_dir="$HOME/.local/state/remote-state/tunnels"
owner_file="$state_dir/$channel-$alias.owner"
tmp=""
wrote=0
target=""
target_start=""
uid=$(id -u 2>/dev/null || printf '')
boot=$(tr -d '\r\n' < /proc/sys/kernel/random/boot_id 2>/dev/null || printf '')
tab=$(printf '\t')

proc_field() {
  awk -v want="$2" '{
    i=0
    for (j=length($0); j>=1; j--) if (substr($0,j,1)==")") { i=j; break }
    if (!i) exit 1
    comm=substr($0, index($0,"(")+1, i-index($0,"(")-1)
    if (want == "comm") { print comm; exit 0 }
    rest=substr($0, i+2)
    n=split(rest, a, " ")
    if (want == "ppid") { if (n >= 2) print a[2]; exit 0 }
    if (want == "start") { if (n >= 20) print a[20]; exit 0 }
    exit 1
  }' "/proc/$1/stat" 2>/dev/null
}

read_owner() {
  [ -f "$owner_file" ] && [ ! -L "$owner_file" ] || return 1
  IFS="$tab" read -r o_ver o_ch o_al o_port o_pid o_start o_boot o_uid < "$owner_file" 2>/dev/null || return 1
  [ "$o_ver" = "1" ] || return 1
}

owner_alive() {
  [ "$o_ch" = "$channel" ] && [ "$o_al" = "$alias" ] || return 1
  [ "$o_uid" = "$uid" ] && [ "$o_boot" = "$boot" ] || return 1
  case "$o_pid$o_start" in ''|*[!0-9]*) return 1 ;; esac
  cur_start=$(proc_field "$o_pid" start) || return 1
  [ "$cur_start" = "$o_start" ] || return 1
  cur_comm=$(proc_field "$o_pid" comm) || return 1
  case "$cur_comm" in sshd|sshd-*|sshd:*) return 0 ;; *) return 1 ;; esac
}

cleanup() {
  if [ "$wrote" = 1 ] && read_owner; then
    if [ "$o_pid" = "$target" ] && [ "$o_start" = "$target_start" ] && [ "$o_boot" = "$boot" ]; then
      rm -f "$owner_file" 2>/dev/null || true
    fi
  fi
  [ -n "$tmp" ] && rm -f "$tmp" 2>/dev/null || true
}
trap cleanup 0
trap 'exit 0' HUP INT TERM

# Walk our own ancestry and find the first sshd session process. That process
# is the sshd child that owns the -R listener; it is what a later cleanup may
# signal after verifying PID, start time, boot id and UID.
p=$$
n=0
while [ -n "$p" ] && [ "$p" -gt 1 ] && [ "$n" -lt 16 ]; do
  comm=$(proc_field "$p" comm) || break
  case "$comm" in
    sshd|sshd-*|sshd:*)
      target=$p
      target_start=$(proc_field "$p" start) || { target=""; target_start=""; }
      break
      ;;
  esac
  p=$(proc_field "$p" ppid) || break
  n=$((n + 1))
done

mkdir -p "$state_dir" 2>/dev/null || true
chmod 700 "$state_dir" 2>/dev/null || true

# Do not overwrite an older still-valid owner that is holding the port: a new
# ssh whose -R bind failed must never steal the old ownership record. The
# failed ssh connection normally exits on its own; staying alive until then is
# harmless.
if [ -n "$target" ] && [ -n "$uid" ] && [ -n "$boot" ]; then
  keep_old=0
  if read_owner && owner_alive && [ "$o_pid" != "$target" ]; then
    keep_old=1
  fi
  if [ "$keep_old" = 0 ]; then
    tmp="$owner_file.tmp.$$"
    if printf '1\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$channel" "$alias" "$port" "$target" "$target_start" "$boot" "$uid" > "$tmp" 2>/dev/null \
      && chmod 600 "$tmp" 2>/dev/null \
      && mv -f "$tmp" "$owner_file" 2>/dev/null; then
      wrote=1
    fi
    rm -f "$tmp" 2>/dev/null || true
  fi
fi

if [ -n "$target" ] && [ -n "$target_start" ]; then
  while :; do
    cur=$(proc_field "$target" start) || break
    [ "$cur" = "$target_start" ] || break
    sleep 30
  done
else
  # /proc was unavailable: keep the session (and therefore the reverse
  # listener) alive without publishing an unverifiable owner record.
  while :; do sleep 30; done
fi
"#;

/// Build the remote cleanup script for one channel/alias. If `port` is given,
/// a record for a different port is left untouched.
pub fn cleanup_script(channel: NetChannel, alias: &str, port: Option<u16>) -> String {
    let port_s = port.map(|p| p.to_string()).unwrap_or_default();
    format!(
        "RS_OWNER_CHANNEL={}\nRS_OWNER_ALIAS={}\nRS_OWNER_PORT={}\n{}",
        shell_quote(channel.label()),
        shell_quote(alias),
        shell_quote(&port_s),
        CLEANUP_SCRIPT
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerCleanup {
    /// noowner | killed | stale_removed | unverified | mismatch | invalid |
    /// port_mismatch | alive | error
    pub status: String,
    pub pid: Option<u32>,
    pub detail: Option<String>,
}

impl OwnerCleanup {
    pub fn released(&self) -> bool {
        matches!(self.status.as_str(), "noowner" | "killed" | "stale_removed")
    }
}

pub fn parse_cleanup(text: &str) -> OwnerCleanup {
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.first().copied() != Some("OWNER") || f.len() < 2 {
            continue;
        }
        let status = f[1].trim().to_string();
        let pid = f.get(2).and_then(|s| s.trim().parse::<u32>().ok());
        let detail = f
            .get(2)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s.parse::<u32>().is_err());
        return OwnerCleanup {
            status,
            pid,
            detail,
        };
    }
    OwnerCleanup {
        status: "error".into(),
        pid: None,
        detail: Some("cleanup script produced no OWNER record".into()),
    }
}

const CLEANUP_SCRIPT: &str = r#"LC_ALL=C
export LC_ALL
channel=${RS_OWNER_CHANNEL:-}
alias=${RS_OWNER_ALIAS:-}
expected_port=${RS_OWNER_PORT:-}
case "$channel" in proxy|magpie) ;; *) printf 'OWNER\tinvalid\tbad channel\n'; exit 0 ;; esac
case "$alias" in ''|*[!A-Za-z0-9._-]*) printf 'OWNER\tinvalid\tbad alias\n'; exit 0 ;; esac
state_dir="$HOME/.local/state/remote-state/tunnels"
owner_file="$state_dir/$channel-$alias.owner"
tab=$(printf '\t')
emit() { printf 'OWNER\t%s\t%s\n' "$1" "$2"; }

if [ ! -f "$owner_file" ] || [ -L "$owner_file" ]; then
  emit noowner -
  exit 0
fi
if ! IFS="$tab" read -r o_ver o_ch o_al o_port o_pid o_start o_boot o_uid < "$owner_file" 2>/dev/null; then
  emit invalid unreadable
  exit 0
fi
if [ "$o_ver" != "1" ] || [ "$o_ch" != "$channel" ] || [ "$o_al" != "$alias" ]; then
  emit mismatch -
  exit 0
fi
if [ -n "$expected_port" ] && [ "$o_port" != "$expected_port" ]; then
  emit port_mismatch "$o_port"
  exit 0
fi
case "$o_pid$o_start$o_port$o_uid" in
  *[!0-9]*) emit invalid malformed; exit 0 ;;
esac
uid=$(id -u 2>/dev/null || printf '')
boot=${RS_OWNER_BOOT_OVERRIDE:-$(tr -d '\r\n' < /proc/sys/kernel/random/boot_id 2>/dev/null || printf '')}
if [ -z "$uid" ] || [ -z "$boot" ]; then
  emit unverified no-identity
  exit 0
fi

proc_field() {
  awk -v want="$2" '{
    i=0
    for (j=length($0); j>=1; j--) if (substr($0,j,1)==")") { i=j; break }
    if (!i) exit 1
    comm=substr($0, index($0,"(")+1, i-index($0,"(")-1)
    if (want == "comm") { print comm; exit 0 }
    rest=substr($0, i+2)
    n=split(rest, a, " ")
    if (want == "ppid") { if (n >= 2) print a[2]; exit 0 }
    if (want == "start") { if (n >= 20) print a[20]; exit 0 }
    exit 1
  }' "/proc/$1/stat" 2>/dev/null
}

if [ "$o_boot" != "$boot" ]; then
  rm -f "$owner_file" 2>/dev/null || true
  emit stale_removed boot
  exit 0
fi
cur_start=$(proc_field "$o_pid" start) || {
  rm -f "$owner_file" 2>/dev/null || true
  emit stale_removed gone
  exit 0
}
if [ "$cur_start" != "$o_start" ]; then
  rm -f "$owner_file" 2>/dev/null || true
  emit stale_removed reused
  exit 0
fi
cur_comm=$(proc_field "$o_pid" comm) || {
  rm -f "$owner_file" 2>/dev/null || true
  emit stale_removed comm
  exit 0
}
case "$cur_comm" in
  sshd|sshd-*|sshd:*) ;;
  *)
    rm -f "$owner_file" 2>/dev/null || true
    emit stale_removed not-sshd
    exit 0
    ;;
esac
proc_uid=$(awk '/^Uid:/{print $2; exit}' "/proc/$o_pid/status" 2>/dev/null)
if [ -n "$proc_uid" ] && [ "$proc_uid" != "$uid" ]; then
  emit unverified other-uid
  exit 0
fi
if [ "$o_uid" != "$uid" ]; then
  emit unverified owner-uid
  exit 0
fi
if [ "$o_pid" -le 1 ] || [ "$o_pid" = "$$" ]; then
  emit unverified bad-pid
  exit 0
fi

if ! kill -TERM "$o_pid" 2>/dev/null; then
  emit alive "$o_pid"
  exit 0
fi
i=0
while [ "$i" -lt 4 ]; do
  sleep 1
  cur=$(proc_field "$o_pid" start 2>/dev/null) || break
  [ "$cur" = "$o_start" ] || break
  i=$((i + 1))
done
cur=$(proc_field "$o_pid" start 2>/dev/null) || cur=""
if [ "$cur" = "$o_start" ]; then
  emit alive "$o_pid"
  exit 0
fi
# Remove only the exact record we verified and signalled.
if IFS="$tab" read -r v_ch v_al v_port v_pid v_start v_boot v_uid < "$owner_file" 2>/dev/null; then
  if [ "$v_pid" = "$o_pid" ] && [ "$v_start" = "$o_start" ] && [ "$v_boot" = "$o_boot" ]; then
    rm -f "$owner_file" 2>/dev/null || true
  fi
fi
emit killed "$o_pid"
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn run_sh(script: &str, envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new("sh");
        cmd.arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn syntax_ok(script: &str) {
        let mut child = Command::new("sh")
            .args(["-n", "-s"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "sh -n failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn scripts_are_valid_posix_shell_and_command_marks_ownership() {
        syntax_ok(OWNER_SCRIPT);
        syntax_ok(CLEANUP_SCRIPT);
        let cmd = owner_command(NetChannel::Proxy, "gpu-a", 27894);
        assert!(cmd.contains("RS_TUNNEL_OWNER=1"));
        assert!(cmd.contains("RS_OWNER_CHANNEL='proxy'"));
        assert!(cmd.contains("RS_OWNER_PORT=27894"));
        assert!(cmd.ends_with("sh -c '") || cmd.contains("sh -c '"));
        assert!(args_have_owner_helper(&["/bin/sh".to_string(), cmd,]));
        assert!(
            owner_command(NetChannel::Magpie, "gpu-a", 34250).contains("RS_OWNER_CHANNEL='magpie'")
        );
    }

    #[test]
    fn cleanup_without_state_file_reports_noowner() {
        let home = std::env::temp_dir().join(format!(
            "rs-owner-none-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let script = cleanup_script(NetChannel::Proxy, "gpu-a", Some(27894));
        let out = run_sh(&script, &[("HOME", home.to_str().unwrap())]);
        assert!(out.status.success());
        let parsed = parse_cleanup(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.status, "noowner");
        assert!(parsed.released());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cleanup_removes_stale_boot_record_without_signalling_anything() {
        let home = std::env::temp_dir().join(format!(
            "rs-owner-stale-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join(OWNER_STATE_DIR_REL);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("proxy-gpu-a.owner");
        struct Pid;
        // A live, unrelated PID that is definitely not sshd: the cleanup must
        // notice the PID is alive but its /proc start/comm doesn't match a
        // stale boot/start record and must not signal it.
        let _ = Pid;
        let me = std::process::id();
        std::fs::write(
            &file,
            format!("1\tproxy\tgpu-a\t27894\t{me}\t1\told-boot\t{}\n", 0),
        )
        .unwrap();
        let script = cleanup_script(NetChannel::Proxy, "gpu-a", Some(27894));
        let out = run_sh(
            &script,
            &[
                ("HOME", home.to_str().unwrap()),
                ("RS_OWNER_BOOT_OVERRIDE", "old-boot"),
            ],
        );
        let parsed = parse_cleanup(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.status, "stale_removed", "{parsed:?}");
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cleanup_refuses_port_mismatch_and_other_channel() {
        let home = std::env::temp_dir().join(format!(
            "rs-owner-mismatch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join(OWNER_STATE_DIR_REL);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("proxy-gpu-a.owner"),
            "1\tproxy\tgpu-a\t27894\t999999\t1\tboot\t1000\n",
        )
        .unwrap();
        let script = cleanup_script(NetChannel::Proxy, "gpu-a", Some(27895));
        let out = run_sh(&script, &[("HOME", home.to_str().unwrap())]);
        let parsed = parse_cleanup(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.status, "port_mismatch");
        let script = cleanup_script(NetChannel::Magpie, "gpu-a", Some(27894));
        let out = run_sh(&script, &[("HOME", home.to_str().unwrap())]);
        let parsed = parse_cleanup(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.status, "noowner");
        // A different channel's file is not touched.
        assert!(dir.join("proxy-gpu-a.owner").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_cleanup_outputs() {
        assert_eq!(parse_cleanup("OWNER\tkilled\t1234\n").status, "killed");
        assert_eq!(parse_cleanup("OWNER\tkilled\t1234\n").pid, Some(1234));
        assert_eq!(
            parse_cleanup("OWNER\tunverified\tother-uid\n")
                .detail
                .as_deref(),
            Some("other-uid")
        );
        assert_eq!(parse_cleanup("garbage\n").status, "error");
    }
}

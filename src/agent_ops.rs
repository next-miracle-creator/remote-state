// Active operations for the agent view. Every remote change is driven through
// a POSIX shell script executed over SSH. Proxy use is the default: when the
// net view last confirmed a usable remote proxy port, network-touching steps
// run through it first and retry directly only if the proxy route fails.
// Gateway key secrets travel on stdin only and are never stored or logged.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::agent::{self, AgentProbe, AgentRow, AGENT_IDS};
use crate::magpie::ProviderCheck;
use crate::probe::SshOpts;
use crate::proxy_ops::OpContext;

pub const RS_PREFIX: &str = "RS:\t";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CmdResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdResult {
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// Executes one script on a remote host. Production uses SSH; tests can run
/// the same scripts locally against fake commands.
pub trait RemoteExec {
    fn run_script(
        &self,
        alias: &str,
        script: &str,
        stdin_secret: Option<&str>,
        timeout: Duration,
    ) -> Result<CmdResult, String>;
}

pub struct SshExec<'a> {
    pub opts: &'a SshOpts,
    /// Set by the UI on Ctrl-X while an operation is running. The current
    /// SSH child is killed, its remote runner stops the remote process group
    /// when the control stdin closes, and later scripts are not started.
    pub cancel: Option<Arc<AtomicBool>>,
}

pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Remote-side runner for every `SshExec` script. It reads the script lines
/// from stdin up to a unique delimiter, keeps the rest of stdin open as a
/// control channel, runs the script in its own session/process group when
/// `setsid` (Linux) or `perl` (macOS) is available, and kills that whole group
/// on an explicit remote deadline, on EOF of the control channel (local SSH
/// client died, Ctrl-X cancel, app quit), or when the runner itself is
/// signalled. This prevents installers/curl from surviving as orphan remote
/// processes after the local client goes away. Script text is evaluated from a
/// shell variable and secret gateway keys are piped to the child on stdin, so
/// neither is placed in the local ssh argv.
const REMOTE_RUNNER: &str = r#"
RS_LIMIT=$1
RS_DISPLAY=$2
RS_HAS_SECRET=$3
RS_DELIM=$4
RS_SCRIPT=
while IFS= read -r rs_line; do
    if [ "$rs_line" = "$RS_DELIM" ]; then
        break
    fi
    RS_SCRIPT="${RS_SCRIPT}${rs_line}
"
done
RS_SECRET=
if [ "$RS_HAS_SECRET" = 1 ]; then
    IFS= read -r RS_SECRET || RS_SECRET=
fi
exec 4<&0
RS_JOB=
RS_TMON=
RS_EMON=
rs_stop_job() {
    [ -n "$RS_JOB" ] || return 0
    kill -TERM "-$RS_JOB" 2>/dev/null || kill -TERM "$RS_JOB" 2>/dev/null
    sleep 1
    kill -KILL "-$RS_JOB" 2>/dev/null || kill -KILL "$RS_JOB" 2>/dev/null
}
rs_abort() {
    rs_stop_job
    [ -n "$RS_TMON" ] && kill "$RS_TMON" 2>/dev/null
    [ -n "$RS_EMON" ] && kill "$RS_EMON" 2>/dev/null
    exit 143
}
trap 'rs_abort' HUP INT TERM
RS_EVAL='s=$RS_SCRIPT; unset RS_SCRIPT; eval "$s"'
RS_MODE=plain
if command -v setsid >/dev/null 2>&1; then
    RS_MODE=setsid
elif command -v perl >/dev/null 2>&1; then
    RS_MODE=perl
fi
if [ "$RS_HAS_SECRET" = 1 ]; then
    if [ "$RS_MODE" = setsid ]; then
        printf '%s\n' "$RS_SECRET" | RS_SCRIPT="$RS_SCRIPT" setsid sh -c "$RS_EVAL" sh &
    elif [ "$RS_MODE" = perl ]; then
        printf '%s\n' "$RS_SECRET" | RS_SCRIPT="$RS_SCRIPT" perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or die "exec: $!\n"' -- sh -c "$RS_EVAL" sh &
    else
        printf '%s\n' "$RS_SECRET" | RS_SCRIPT="$RS_SCRIPT" sh -c "$RS_EVAL" sh &
    fi
else
    if [ "$RS_MODE" = setsid ]; then
        RS_SCRIPT="$RS_SCRIPT" setsid sh -c "$RS_EVAL" sh </dev/null &
    elif [ "$RS_MODE" = perl ]; then
        RS_SCRIPT="$RS_SCRIPT" perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or die "exec: $!\n"' -- sh -c "$RS_EVAL" sh </dev/null &
    else
        RS_SCRIPT="$RS_SCRIPT" sh -c "$RS_EVAL" sh </dev/null &
    fi
fi
RS_JOB=$!
RS_SECRET=
(
    trap 'exit 0' TERM HUP INT
    while IFS= read -r rs_extra <&4; do :; done
    if kill -0 "$RS_JOB" 2>/dev/null; then
        kill -TERM "-$RS_JOB" 2>/dev/null || kill -TERM "$RS_JOB" 2>/dev/null
        sleep 1
        kill -KILL "-$RS_JOB" 2>/dev/null || kill -KILL "$RS_JOB" 2>/dev/null
    fi
) </dev/null >/dev/null 2>&1 &
RS_EMON=$!
# The timeout watcher must not hold the job's stdout/stderr open after the
# runner is gone, so it only signals via its exit status (42 = timed out).
(
    trap '' PIPE
    rs_sleep=
    trap 'if [ -n "$rs_sleep" ]; then kill "$rs_sleep" 2>/dev/null; fi; exit 0' TERM HUP INT
    sleep "$RS_LIMIT" </dev/null >/dev/null 2>&1 &
    rs_sleep=$!
    wait "$rs_sleep"
    trap '' TERM HUP INT
    kill -TERM "-$RS_JOB" 2>/dev/null || kill -TERM "$RS_JOB" 2>/dev/null
    sleep 1
    kill -KILL "-$RS_JOB" 2>/dev/null || kill -KILL "$RS_JOB" 2>/dev/null
    exit 42
) </dev/null >/dev/null 2>&1 &
RS_TMON=$!
wait "$RS_JOB"
RS_RC=$?
trap - HUP INT TERM
kill -TERM "$RS_TMON" "$RS_EMON" 2>/dev/null
wait "$RS_TMON" 2>/dev/null
RS_TRC=$?
wait "$RS_EMON" 2>/dev/null
if [ "$RS_TRC" = 42 ]; then
    printf 'RS:\ttimed out after %ss\n' "$RS_DISPLAY"
fi
exit "$RS_RC"
"#;

/// Seconds the local client waits after the remote deadline before killing
/// ssh itself. Keeping a small gap lets the remote runner print its timeout
/// line and clean up its process group first.
const REMOTE_TIMEOUT_GRACE_SECS: u64 = 5;

fn script_delimiter(script: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let token = format!("__RS_SCRIPT_END_{:x}_{:x}_{:x}__", t, std::process::id(), n);
        if !script.lines().any(|line| line == token) {
            return token;
        }
    }
}

fn remote_command(script: &str, stdin_secret: Option<&str>, timeout: Duration) -> (String, String) {
    let secs = timeout.as_secs().max(1);
    let limit = if secs > REMOTE_TIMEOUT_GRACE_SECS {
        secs.saturating_sub(REMOTE_TIMEOUT_GRACE_SECS).max(1)
    } else {
        secs
    };
    let delimiter = script_delimiter(script);
    let has_secret = if stdin_secret.is_some() { 1 } else { 0 };
    let remote_cmd = format!(
        "sh -c {} rs {} {} {} {}",
        shell_quote(REMOTE_RUNNER),
        limit,
        secs,
        has_secret,
        shell_quote(&delimiter)
    );
    let mut payload = String::with_capacity(script.len() + delimiter.len() + 32);
    payload.push_str(script);
    if !script.is_empty() && !script.ends_with('\n') {
        payload.push('\n');
    }
    payload.push_str(&delimiter);
    payload.push('\n');
    if let Some(secret) = stdin_secret {
        payload.push_str(secret);
        payload.push('\n');
    }
    (remote_cmd, payload)
}

impl<'a> RemoteExec for SshExec<'a> {
    fn run_script(
        &self,
        alias: &str,
        script: &str,
        stdin_secret: Option<&str>,
        timeout: Duration,
    ) -> Result<CmdResult, String> {
        let (remote_cmd, stdin_data) = remote_command(script, stdin_secret, timeout);
        let cancelled = || {
            self.cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Relaxed))
        };
        if cancelled() {
            return Err("cancelled by Ctrl-X".into());
        }
        let mut cmd = Command::new(&self.opts.ssh);
        cmd.args(self.opts.args())
            .arg(alias)
            .arg(&remote_cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("cannot run ssh: {e}"))?;
        // Keep the write end open while the remote runner is alive: EOF on
        // this pipe is the out-of-band signal that makes the remote wrapper
        // kill its process group when the local ssh client dies or is
        // cancelled. Closing it early would look like a client disconnect.
        let mut stdin_pipe = child.stdin.take();
        if let Some(si) = stdin_pipe.as_mut() {
            let _ = si.write_all(stdin_data.as_bytes());
            let _ = si.flush();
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
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let mut aborted = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if cancelled() {
                        aborted = true;
                        stdin_pipe = None;
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    if Instant::now() >= deadline {
                        timed_out = true;
                        stdin_pipe = None;
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break None,
            }
        };
        drop(stdin_pipe);
        let stdout = out_h.join().unwrap_or_default();
        let stderr = err_h.join().unwrap_or_default();
        if aborted {
            return Err("cancelled by Ctrl-X".into());
        }
        if timed_out {
            return Err(format!("timed out after {}s", timeout.as_secs()));
        }
        let status = status.and_then(|s| s.code()).unwrap_or(-1);
        Ok(CmdResult {
            status,
            stdout: String::from_utf8_lossy(&stdout).to_string(),
            stderr: String::from_utf8_lossy(&stderr).to_string(),
        })
    }
}

// ----------------------------------------------------------- shell scripts --

/// Shared POSIX prologue. `port` is `-` when no usable proxy was confirmed.
pub fn prelude(proxy_port: Option<u16>) -> String {
    let port = proxy_port
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".into());
    format!(
        r#"LC_ALL=C
export LC_ALL
# Non-login SSH shells often miss user-level package manager directories.
# Prepend the common ones so `magpie`, node/npm/bun/volta/fnm/asdf/mise are
# found without inheriting the login shell's proxy environment.
RS_USER_PATH="$HOME/.local/bin:$HOME/.bun/bin:$HOME/.volta/bin:$HOME/.local/share/pnpm:$HOME/.npm-global/bin:$HOME/.nvm/current/bin:$HOME/.local/share/fnm/aliases/default/bin:$HOME/.asdf/shims:$HOME/.local/share/mise/shims:$HOME/.cargo/bin"
PATH="$RS_USER_PATH:$PATH"
export PATH
rs_msg() {{ printf 'RS:\t%s\n' "$*"; }}
rs_fail() {{ printf 'RS:\t%s\n' "$*"; exit 1; }}
rs_tail() {{ printf '%s\n' "$1" | grep -v '^[[:space:]]*$' | tail -n 2 | tr '\n' ' '; }}
rs_try() {{ rs_out=$("$@" 2>&1); rs_rc=$?; if [ "$rs_rc" -ne 0 ]; then rs_msg "command failed: $(rs_tail "$rs_out")"; return "$rs_rc"; fi; }}
rs_tmpfile() {{
    tmp=""
    if tmp=$(mktemp "${{TMPDIR:-/tmp}}/rs-download.XXXXXX" 2>/dev/null) && [ -n "$tmp" ]; then
        chmod 600 "$tmp" 2>/dev/null || {{ rm -f "$tmp"; tmp=""; return 1; }}
        return 0
    fi
    __n=0
    while [ "$__n" -lt 20 ]; do
        __c="${{TMPDIR:-/tmp}}/rs-download.$$.$__n"
        if (umask 077; set -C; : > "$__c") 2>/dev/null; then
            tmp="$__c"
            return 0
        fi
        __n=$((__n + 1))
    done
    return 1
}}
PROXY_PORT='{port}'
USE_PROXY=0
[ "$PROXY_PORT" != "-" ] && USE_PROXY=1
PROXY_URL="http://127.0.0.1:$PROXY_PORT"
proxy_env() {{ env http_proxy="$PROXY_URL" https_proxy="$PROXY_URL" HTTP_PROXY="$PROXY_URL" HTTPS_PROXY="$PROXY_URL" all_proxy="$PROXY_URL" ALL_PROXY="$PROXY_URL" no_proxy="127.0.0.1,localhost,::1" NO_PROXY="127.0.0.1,localhost,::1" "$@"; }}
direct_env() {{ env -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY "$@"; }}
rs_run_net() {{
    if [ "$USE_PROXY" = 1 ]; then
        if proxy_env "$@"; then return 0; fi
        rs_msg "proxy failed; retrying directly"
    fi
    direct_env "$@"
}}
rs_proxy_or_direct() {{
    if [ "$USE_PROXY" = 1 ]; then proxy_env "$@"; else direct_env "$@"; fi
}}
rs_fetch() {{
    if [ "$USE_PROXY" = 1 ]; then
        if curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 --proxy "$PROXY_URL" "$1" -o "$2"; then return 0; fi
        rs_msg "proxy download failed; retrying directly"
    fi
    direct_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 "$1" -o "$2"
}}
MAGPIE="$HOME/.local/bin/magpie"
if [ ! -x "$MAGPIE" ]; then MAGPIE=$(command -v magpie 2>/dev/null || true); fi
rs_need_magpie() {{ [ -n "$MAGPIE" ] && [ -x "$MAGPIE" ] || rs_fail "magpie is not installed"; }}
rs_install_from_url() {{
    rs_url=$1
    rs_interp=$2
    shift 2
    rs_tmpfile || rs_fail "could not create a private temporary download file"
    trap 'rm -f "$tmp"' EXIT HUP INT TERM
    ok=0
    proxy_attempt=""
    if [ "$USE_PROXY" = 1 ]; then
        if proxy_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 --proxy "$PROXY_URL" "$rs_url" -o "$tmp"; then
            if proxy_out=$(proxy_env env CI=1 TERM=dumb NO_COLOR=1 "$@" "$rs_interp" "$tmp" </dev/null 2>&1); then
                ok=1
            else
                proxy_attempt="installer failed: $(rs_tail "$proxy_out")"
            fi
        else
            proxy_attempt="proxy download failed"
        fi
        [ "$ok" = 1 ] || rs_msg "$proxy_attempt; retrying directly"
    fi
    if [ "$ok" != 1 ]; then
        if direct_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 "$rs_url" -o "$tmp"; then
            if direct_out=$(direct_env env CI=1 TERM=dumb NO_COLOR=1 "$@" "$rs_interp" "$tmp" </dev/null 2>&1); then
                ok=1
            else
                rs_fail "installer failed: $(rs_tail "$direct_out")"
            fi
        else
            if [ -n "$proxy_attempt" ]; then
                rs_fail "$proxy_attempt; direct download also failed"
            else
                rs_fail "could not download the installer"
            fi
        fi
    fi
    rs_msg "installed"
}}
# Interactive installer variant: runs on a real remote tty with stdin/stdout
# attached, so vendor installers can show prompts and wait for answers.
rs_install_from_url_tty() {{
    rs_url=$1
    rs_interp=$2
    shift 2
    rs_tmpfile || rs_fail "could not create a private temporary download file"
    trap 'rm -f "$tmp"' EXIT HUP INT TERM
    use_proxy_here=0
    if [ "$USE_PROXY" = 1 ]; then
        if proxy_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 --proxy "$PROXY_URL" "$rs_url" -o "$tmp"; then
            use_proxy_here=1
        fi
    fi
    if [ "$use_proxy_here" != 1 ]; then
        direct_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 "$rs_url" -o "$tmp" || rs_fail "could not download the installer"
    fi
    if [ "$use_proxy_here" = 1 ]; then
        proxy_env env "$@" "$rs_interp" "$tmp" || rs_fail "installer failed"
    else
        direct_env env "$@" "$rs_interp" "$tmp" || rs_fail "installer failed"
    fi
    rs_msg "installed"
}}
"#
    )
}

pub fn script_install_magpie(proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_tmpfile || rs_fail "could not create a private temporary download file"
trap 'rm -f "$tmp"' EXIT HUP INT TERM
ok=0
if [ "$USE_PROXY" = 1 ]; then
    if proxy_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 --proxy "$PROXY_URL" https://usemagpie.ai/install.sh -o "$tmp"; then
        if rs_try proxy_env sh "$tmp" --tui --proxy "$PROXY_URL" </dev/null; then ok=1; fi
    fi
    [ "$ok" = 1 ] || rs_msg "proxy install failed; trying directly"
fi
if [ "$ok" != 1 ]; then
    direct_env curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 https://usemagpie.ai/install.sh -o "$tmp" || rs_fail "could not download the Magpie installer"
    rs_try direct_env sh "$tmp" --tui </dev/null || rs_fail "Magpie installer failed"
fi
if [ ! -x "$HOME/.local/bin/magpie" ] && ! command -v magpie >/dev/null 2>&1; then
    rs_fail "installer finished but magpie was not found in ~/.local/bin"
fi
rs_msg "Magpie installed"
"#,
        prelude = prelude(proxy_port)
    )
}

pub fn script_update_magpie(proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_need_magpie
ok=0
msg=""
if [ "$USE_PROXY" = 1 ]; then
    out=$(proxy_env "$MAGPIE" update --proxy "$PROXY_URL" 2>&1); rc=$?
    if [ "$rc" -eq 0 ]; then
        ok=1
        msg=$(rs_tail "$out")
    else
        rs_msg "proxy update failed; retrying directly"
        tailmsg=$(rs_tail "$out")
        [ -n "$tailmsg" ] && rs_msg "proxy update detail: $tailmsg"
    fi
fi
if [ "$ok" != 1 ]; then
    out=$(direct_env "$MAGPIE" update 2>&1); rc=$?
    if [ "$rc" -ne 0 ]; then rs_fail "magpie update failed: $(rs_tail "$out")"; fi
    msg=$(rs_tail "$out")
fi
if [ -n "$msg" ]; then rs_msg "Magpie updated: $msg"; else rs_msg "Magpie updated"; fi
"#,
        prelude = prelude(proxy_port)
    )
}

pub fn script_daemon_install(proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_need_magpie
case $MAGPIE in /*) ;; *) MAGPIE=$(command -v "$MAGPIE" 2>/dev/null || true) ;; esac
[ -n "$MAGPIE" ] && [ -x "$MAGPIE" ] || rs_fail "magpie is not installed"
mdir=$(dirname "$MAGPIE")
uid=$(id -u)
xrun="${{XDG_RUNTIME_DIR:-/run/user/$uid}}"
set -- env -i HOME="$HOME" USER="${{USER:-$(id -un)}}" LOGNAME="${{LOGNAME:-${{USER:-$(id -un)}}}}" SHELL="${{SHELL:-/bin/sh}}" LANG="${{LANG:-C.UTF-8}}" PATH="$mdir:$HOME/.local/bin:$HOME/.bun/bin:$HOME/.volta/bin:$HOME/.local/share/pnpm:$HOME/.npm-global/bin:$HOME/.nvm/current/bin:$HOME/.local/share/fnm/aliases/default/bin:$HOME/.asdf/shims:$HOME/.local/share/mise/shims:$HOME/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" XDG_RUNTIME_DIR="$xrun"
if [ "$USE_PROXY" = 1 ]; then
    set -- "$@" http_proxy="$PROXY_URL" https_proxy="$PROXY_URL" HTTP_PROXY="$PROXY_URL" HTTPS_PROXY="$PROXY_URL" all_proxy="$PROXY_URL" ALL_PROXY="$PROXY_URL" no_proxy="127.0.0.1,localhost,::1" NO_PROXY="127.0.0.1,localhost,::1"
fi
for k in DBUS_SESSION_BUS_ADDRESS XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_CACHE_HOME; do
    eval "v=\${{$k}}"
    [ -n "$v" ] && set -- "$@" "$k=$v"
done
out=$("$@" "$MAGPIE" daemon install 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then
    msg=$(printf '%s\n' "$out" | grep -v '^[[:space:]]*$' | tail -n 2 | tr '\n' ' ')
    rs_fail "magpie daemon install failed: $msg"
fi
rs_msg "daemon installed with deliberate PATH and proxy environment"
"#,
        prelude = prelude(proxy_port)
    )
}

pub fn script_provider_add(port: u16, proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_need_magpie
rs_key=$(cat)
[ -n "$rs_key" ] || rs_fail "no gateway key was provided"
out=$(printf '%s\n' "$rs_key" | rs_proxy_or_direct "$MAGPIE" provider add remote-magpie - url=http://127.0.0.1:{port} id=mac 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then
    # Never blindly re-run add: a duplicate id would create mac-2.
    rs_fail "provider add failed: $(printf '%s\n' "$out" | tail -n 2 | tr '\n' ' ')"
fi
rs_msg "provider mac added at http://127.0.0.1:{port}"
"#,
        prelude = prelude(proxy_port)
    )
}

pub fn script_provider_set_url(port: u16, proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_need_magpie
out=$(rs_proxy_or_direct "$MAGPIE" provider set mac url=http://127.0.0.1:{port} 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then rs_fail "provider set failed: $(printf '%s\n' "$out" | tail -n 2 | tr '\n' ' ')"; fi
rs_msg "provider mac now points at http://127.0.0.1:{port}"
"#,
        prelude = prelude(proxy_port)
    )
}

pub fn script_provider_key(proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_need_magpie
rs_key=$(cat)
[ -n "$rs_key" ] || rs_fail "no gateway key was provided"
out=$(printf '%s\n' "$rs_key" | rs_proxy_or_direct "$MAGPIE" provider key mac - 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then rs_fail "provider key update failed: $(printf '%s\n' "$out" | tail -n 2 | tr '\n' ' ')"; fi
rs_msg "gateway key updated for provider mac"
"#,
        prelude = prelude(proxy_port)
    )
}

pub fn script_provider_refresh(proxy_port: Option<u16>) -> String {
    format!(
        r#"{prelude}
rs_need_magpie
if [ "$USE_PROXY" = 1 ]; then
    out=$(proxy_env "$MAGPIE" provider refresh mac 2>&1); rc=$?
    if [ "$rc" -ne 0 ]; then
        rs_msg "proxy refresh failed; retrying directly"
        out=$(direct_env "$MAGPIE" provider refresh mac 2>&1); rc=$?
    fi
else
    out=$(direct_env "$MAGPIE" provider refresh mac 2>&1); rc=$?
fi
if [ "$rc" -ne 0 ]; then rs_fail "provider model refresh failed: $(printf '%s\n' "$out" | tail -n 2 | tr '\n' ' ')"; fi
rs_msg "provider models refreshed"
"#,
        prelude = prelude(proxy_port)
    )
}

fn script_install_agent_mode(
    id: &str,
    proxy_port: Option<u16>,
    interactive: bool,
) -> Result<String, String> {
    let pre = prelude(proxy_port);
    let install = if interactive {
        "rs_install_from_url_tty"
    } else {
        "rs_install_from_url"
    };
    let script = match id {
        "claude" => format!("{pre}\n{install} https://claude.ai/install.sh bash\n"),
        "codex" => format!(
            r#"{pre}
brew_bin=""
if [ "$(uname -s 2>/dev/null)" = "Darwin" ]; then
    if command -v brew >/dev/null 2>&1; then
        brew_bin=$(command -v brew)
    elif [ -x /opt/homebrew/bin/brew ]; then
        brew_bin=/opt/homebrew/bin/brew
    elif [ -x /usr/local/bin/brew ]; then
        brew_bin=/usr/local/bin/brew
    fi
fi
if [ -n "$brew_bin" ] && rs_run_net env HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_ENV_HINTS=1 "$brew_bin" install --cask codex </dev/null >/dev/null 2>&1; then
    rs_msg "installed with Homebrew"
else
    if [ -n "$brew_bin" ]; then
        rs_msg "Homebrew install failed; retrying with the Codex installer"
    fi
    {install} https://chatgpt.com/codex/install.sh sh CODEX_NON_INTERACTIVE=1
fi
"#
        ),
        "pi" => format!("{pre}\n{install} https://pi.dev/install.sh sh\n"),
        _ => return Err(format!("no automated installer for agent '{id}'")),
    };
    Ok(script)
}

pub fn script_install_agent(id: &str, proxy_port: Option<u16>) -> Result<String, String> {
    script_install_agent_mode(id, proxy_port, false)
}

/// Installer script for an interactive framed-terminal handoff: the same
/// official installer, but run with stdin/stdout on the remote tty and without
/// CI/TERM=dumb so prompts (for example Pi asking to install Node.js) work.
pub fn script_install_agent_interactive(
    id: &str,
    proxy_port: Option<u16>,
) -> Result<String, String> {
    script_install_agent_mode(id, proxy_port, true)
}

/// Static title for the framed interactive installer modal.
pub fn interactive_install_title(id: &str) -> &'static str {
    match id {
        "claude" => "install Claude Code",
        "pi" => "install Pi",
        "codex" => "install Codex",
        _ => "interactive installer",
    }
}

/// SSH arguments for an interactive installer handoff over a remote tty. The
/// install script carries no secrets (gateway secrets are only used in the
/// separate provider-key step), so it is safely passed as the remote command.
pub fn interactive_install_args(opts: &SshOpts, alias: &str, script: &str) -> Vec<String> {
    let remote_cmd = format!("sh -c {}", shell_quote(script));
    let mut args = opts.tty_args();
    args.push(alias.to_string());
    args.push(remote_cmd);
    args
}

/// Validate a model reference picked for wiring. Only mac/... models are
/// accepted here so the agent view cannot accidentally rewire to another
/// provider.
pub fn valid_model_ref(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 160
        && m.starts_with("mac/")
        && !m.starts_with('-')
        && m.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '/' | '.' | '_' | '-' | '[' | ']' | ':' | '@' | '+')
        })
}

/// Valid selector for `magpie <agent> <model>`: the four built-in ids or a
/// display name from an extra `magpie ls` row (for example `OpenCode` or
/// `VS Code`). Magpie accepts those display names directly; the value is
/// shell-quoted before use so spaces are safe.
pub fn valid_agent_selector(id: &str) -> bool {
    if AGENT_IDS.contains(&id) {
        return true;
    }
    !id.is_empty() && id.len() <= 64 && !id.starts_with('-') && !id.chars().any(char::is_control)
}

pub fn script_wire_agent(selector: &str, model: &str) -> Result<String, String> {
    if !valid_agent_selector(selector) || !valid_model_ref(model) {
        return Err("invalid agent or model".into());
    }
    let selector = shell_quote(selector);
    let model = shell_quote(model);
    Ok(format!(
        r#"{prelude}
rs_need_magpie
out=$(direct_env "$MAGPIE" {selector} {model} 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then rs_fail "wire failed: $(printf '%s\n' "$out" | tail -n 2 | tr '\n' ' ')"; fi
rs_msg "wired {selector} to {model}"
"#,
        prelude = prelude(None)
    ))
}

// ------------------------------------------------------------- op reports --

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub ok: bool,
    pub text: String,
}

/// A failed CLI install that can be retried interactively in a framed remote
/// tty so the user can answer vendor prompts (for example Pi offering to
/// install Node.js/npm). `script` contains no secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryInstall {
    pub id: String,
    pub label: String,
    pub script: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentReport {
    pub title: String,
    pub steps: Vec<Step>,
    /// Theoretical manual continuation shown only when a step failed. These
    /// are safe command templates (never secret values), so after a failure
    /// the user can read the error and finish by hand.
    pub manual: Vec<String>,
    /// Non-fatal follow-up notes (for example a stale daemon unit after an
    /// update). Shown in yellow, never counted as failed steps.
    pub notes: Vec<String>,
    /// Failed installer steps that can be retried interactively from the
    /// report modal (`i`), in the order they failed.
    pub retry_installs: Vec<RetryInstall>,
}

impl AgentReport {
    pub fn ok(&self) -> bool {
        self.steps.iter().all(|s| s.ok)
    }

    pub fn failures(&self) -> usize {
        self.steps.iter().filter(|s| !s.ok).count()
    }

    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        let mut out = format!("{}\n", self.title);
        for s in &self.steps {
            out.push_str(if s.ok { "  ✓ " } else { "  ✗ " });
            out.push_str(&s.text);
            out.push('\n');
        }
        if !self.ok() && !self.manual.is_empty() {
            out.push_str("Manual continuation:\n");
            for line in &self.manual {
                out.push_str("  - ");
                out.push_str(line);
                out.push('\n');
            }
        }
        for note in &self.notes {
            out.push_str("  ! ");
            out.push_str(note);
            out.push('\n');
        }
        out
    }
}

/// Key material for the provider. Kept deliberately without Debug so it
/// cannot be logged accidentally; `label` is safe to display.
pub struct KeyMaterial {
    pub label: String,
    pub secret: String,
}

fn clean_output(text: &str, secret: Option<&str>) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = agent::strip_ansi(raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let line = match secret {
            Some(s) if !s.is_empty() => line.replace(s, "[redacted]"),
            _ => line.to_string(),
        };
        lines.push(line.chars().take(200).collect());
    }
    lines.join(" / ")
}

fn failure_detail(res: &CmdResult, secret: Option<&str>) -> String {
    let mut msgs: Vec<String> = Vec::new();
    for line in res.stdout.lines().chain(res.stderr.lines()) {
        if let Some(rest) = line.strip_prefix(RS_PREFIX) {
            msgs.push(clean_output(rest, secret));
        }
    }
    msgs.retain(|m| !m.is_empty());
    if let Some(last) = msgs.last() {
        return last.clone();
    }
    let detail = clean_output(&res.stderr, secret);
    if detail.is_empty() {
        let out = clean_output(&res.stdout, secret);
        if out.is_empty() {
            format!("exit status {}", res.status)
        } else {
            out.chars().take(200).collect()
        }
    } else {
        detail.chars().take(200).collect()
    }
}

fn script_messages(res: &CmdResult, secret: Option<&str>) -> Vec<String> {
    res.stdout
        .lines()
        .chain(res.stderr.lines())
        .filter_map(|l| l.strip_prefix(RS_PREFIX))
        .map(|l| clean_output(l, secret))
        .filter(|l| !l.is_empty())
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_step(
    exec: &dyn RemoteExec,
    alias: &str,
    steps: &mut Vec<Step>,
    progress: &dyn Fn(&str),
    label: &str,
    script: &str,
    secret: Option<&str>,
    timeout: Duration,
) -> bool {
    progress(label);
    match exec.run_script(alias, script, secret, timeout) {
        Ok(res) if res.success() => {
            let msgs = script_messages(&res, secret);
            let detail = msgs.last().cloned().unwrap_or_else(|| "ok".into());
            steps.push(Step {
                ok: true,
                text: format!("{label}: {detail}"),
            });
            true
        }
        Ok(res) => {
            let detail = failure_detail(&res, secret);
            steps.push(Step {
                ok: false,
                text: format!("{label}: {detail}"),
            });
            false
        }
        Err(e) => {
            let detail = clean_output(&e, secret);
            steps.push(Step {
                ok: false,
                text: format!("{label}: {detail}"),
            });
            false
        }
    }
}

// --------------------------------------------------------------- apply -----

const T_INSTALL: Duration = Duration::from_secs(1200);
const T_UPDATE: Duration = Duration::from_secs(660);
const T_DAEMON: Duration = Duration::from_secs(90);
const T_PROVIDER: Duration = Duration::from_secs(90);
const T_REFRESH: Duration = Duration::from_secs(60);
const T_WIRE: Duration = Duration::from_secs(45);

/// Decide whether daemon install must be re-run so its captured PATH and
/// proxy env match the current route.
pub fn daemon_needs_install(probe: &AgentProbe, proxy_port: Option<u16>) -> bool {
    !probe.daemon_installed
        || !probe.daemon_active()
        || !probe.daemon_path_ok
        || probe.daemon_proxy_port != proxy_port
}

/// Apply idempotently: ensure Magpie, daemon env, provider `mac` + key, then
/// install/wire only the checked agents. Unchecked agents are untouched.
#[allow(clippy::too_many_arguments)]
pub fn apply_remote(
    exec: &dyn RemoteExec,
    alias: &str,
    tunnel_port: u16,
    proxy_port: Option<u16>,
    before: &AgentProbe,
    checked: &[String],
    models: &HashMap<String, String>,
    key: Option<&KeyMaterial>,
    fresh_probe: Option<&dyn Fn() -> Option<AgentProbe>>,
    progress: &dyn Fn(&str),
) -> AgentReport {
    let mut steps: Vec<Step> = Vec::new();
    let mut retry_installs: Vec<RetryInstall> = Vec::new();
    let root = agent::desired_root(tunnel_port);
    let pproxy = proxy_port;

    // 1. Magpie itself.
    let mut magpie_present = before.installed();
    if !magpie_present {
        let script = script_install_magpie(pproxy);
        magpie_present = run_step(
            exec,
            alias,
            &mut steps,
            progress,
            "Magpie install",
            &script,
            None,
            T_INSTALL,
        );
    } else {
        steps.push(Step {
            ok: true,
            text: format!(
                "Magpie {} already installed",
                before.version().unwrap_or("present")
            ),
        });
    }

    // 2. Daemon with a deliberate environment. Without Magpie installed the
    // daemon cannot be configured; record why and still try the rest.
    if magpie_present {
        if daemon_needs_install(before, pproxy) && before.installed() {
            let script = script_daemon_install(pproxy);
            run_step(
                exec,
                alias,
                &mut steps,
                progress,
                "Magpie daemon",
                &script,
                None,
                T_DAEMON,
            );
        } else if !before.installed() {
            // Freshly installed: always install the daemon.
            let script = script_daemon_install(pproxy);
            run_step(
                exec,
                alias,
                &mut steps,
                progress,
                "Magpie daemon",
                &script,
                None,
                T_DAEMON,
            );
        } else {
            steps.push(Step {
                ok: true,
                text: "Magpie daemon already active with matching PATH and proxy env".into(),
            });
        }
    } else {
        steps.push(Step {
            ok: false,
            text: "Magpie daemon: skipped because Magpie is not installed".into(),
        });
    }

    // 3. Provider `mac`, key and model list.
    let provider_existed = before.provider_exists();
    let mut provider_touched = false;
    let mut provider_ok = false;
    if magpie_present {
        let desired_points = before.provider_root.as_deref() == Some(root.as_str());
        let mut key_applied = false;
        if !provider_existed {
            provider_touched = true;
            match key {
                Some(k) if !k.secret.is_empty() => {
                    let script = script_provider_add(tunnel_port, pproxy);
                    let ok = run_step(
                        exec,
                        alias,
                        &mut steps,
                        progress,
                        &format!("Provider mac ({})", k.label),
                        &script,
                        Some(&k.secret),
                        T_PROVIDER,
                    );
                    if ok {
                        key_applied = true;
                        provider_ok = true;
                    } else {
                        // `provider add` can persist the provider and key and
                        // still exit non-zero (for example when the model
                        // fetch times out). Re-probe before giving up so we
                        // never re-add and create `mac-2`.
                        let recovered = fresh_probe
                            .and_then(|f| f())
                            .filter(|p| p.ssh_error.is_none() && p.provider_exists());
                        if let Some(p) = recovered {
                            if let Some(last) = steps.last_mut() {
                                if !last.ok {
                                    last.ok = true;
                                    last.text.push_str(
                                        " — provider exists after the add error; not re-adding",
                                    );
                                }
                            }
                            provider_ok = true;
                            key_applied = p.provider_key_set;
                            if !p.provider_key_set {
                                let script = script_provider_key(pproxy);
                                let ok = run_step(
                                    exec,
                                    alias,
                                    &mut steps,
                                    progress,
                                    &format!("Provider mac key ({})", k.label),
                                    &script,
                                    Some(&k.secret),
                                    T_PROVIDER,
                                );
                                if ok {
                                    key_applied = true;
                                } else {
                                    provider_ok = false;
                                }
                            }
                        }
                    }
                }
                _ => {
                    steps.push(Step {
                        ok: false,
                        text: "Provider mac: a gateway key is required".into(),
                    });
                }
            }
        } else {
            provider_ok = true;
            if !desired_points {
                provider_touched = true;
                let script = script_provider_set_url(tunnel_port, pproxy);
                let ok = run_step(
                    exec,
                    alias,
                    &mut steps,
                    progress,
                    "Provider mac URL",
                    &script,
                    None,
                    T_PROVIDER,
                );
                if !ok {
                    provider_ok = false;
                }
            }
            if !before.provider_key_set || key.is_some() {
                match key {
                    Some(k) if !k.secret.is_empty() => {
                        provider_touched = true;
                        let script = script_provider_key(pproxy);
                        let ok = run_step(
                            exec,
                            alias,
                            &mut steps,
                            progress,
                            &format!("Provider mac key ({})", k.label),
                            &script,
                            Some(&k.secret),
                            T_PROVIDER,
                        );
                        if ok {
                            key_applied = true;
                        } else {
                            provider_ok = false;
                        }
                    }
                    _ => {
                        steps.push(Step {
                            ok: false,
                            text: "Provider mac key: gateway key is not set and none was provided"
                                .into(),
                        });
                        provider_ok = false;
                    }
                }
            }
        }
        if provider_ok && (provider_touched || key_applied || before.provider_models.is_empty()) {
            let script = script_provider_refresh(pproxy);
            let ok = run_step(
                exec,
                alias,
                &mut steps,
                progress,
                "Provider mac models",
                &script,
                None,
                T_REFRESH,
            );
            if !ok {
                provider_ok = false;
            }
        } else if provider_ok {
            steps.push(Step {
                ok: true,
                text: format!(
                    "Provider mac already points at {root} with a key and {} model(s)",
                    before.provider_models.len()
                ),
            });
        }
    } else {
        steps.push(Step {
            ok: false,
            text: "Provider mac: skipped because Magpie is not installed".into(),
        });
    }

    // Fresh state after adding/refreshing the provider or installing Magpie:
    // the earlier probe can have no models and may not know which agent CLIs
    // already exist. Never fall back to stale models after a provider change.
    let fresh_state: Option<AgentProbe> = if provider_touched {
        progress("Refreshing agent state");
        fresh_probe
            .and_then(|f| f())
            .filter(|p| p.ssh_error.is_none())
    } else {
        None
    };
    let fresh_models: Vec<String> = if provider_touched {
        match &fresh_state {
            Some(p) if !p.provider_models.is_empty() => p.provider_models.clone(),
            _ => {
                steps.push(Step {
                    ok: false,
                    text: "Provider mac models: fresh probe after the provider change returned no mac/... models".into(),
                });
                provider_ok = false;
                Vec::new()
            }
        }
    } else {
        before.provider_models.clone()
    };
    let active_probe = fresh_state.as_ref().unwrap_or(before);
    let default_model = fresh_models
        .iter()
        .find(|m| m.starts_with("mac/auto/"))
        .or_else(|| fresh_models.iter().find(|m| m.starts_with("mac/")))
        .cloned();

    // 4. Checked agents only. Do not touch agent CLIs or wiring when Magpie
    // or provider mac did not converge; a partial provider would wire agents
    // to the wrong (or no) model list.
    let agents_ready = magpie_present && provider_ok;
    if !agents_ready {
        steps.push(Step {
            ok: false,
            text: "Agents: skipped because Magpie / provider mac is not ready".into(),
        });
    }
    // Iterate the explicit selection, deduplicated. Detection is not
    // connection: a row that was not explicitly checked must never be
    // installed or wired here, even when the probe rows change after the
    // Magpie/provider steps.
    let mut selected_rows = Vec::new();
    if agents_ready {
        for id in checked {
            if selected_rows.iter().any(|r: &AgentRow| r.id == *id) {
                continue;
            }
            selected_rows.push(active_probe.row(id));
        }
    }
    for row in &selected_rows {
        let id = row.id.as_str();
        let mut installed = row.installed;
        if !installed {
            if id == "agy" || !agent::is_core_agent(id) {
                steps.push(Step {
                    ok: false,
                    text: format!(
                        "{}: no automated installer is provided by Magpie; install it manually and refresh",
                        row.display_name()
                    ),
                });
                continue;
            }
            let script = match script_install_agent(id, pproxy) {
                Ok(s) => s,
                Err(e) => {
                    steps.push(Step {
                        ok: false,
                        text: format!("{}: {e}", row.display_name()),
                    });
                    continue;
                }
            };
            let install_label = format!("Install {}", row.display_name());
            installed = run_step(
                exec,
                alias,
                &mut steps,
                progress,
                &install_label,
                &script,
                None,
                T_INSTALL,
            );
            if !installed {
                if let Ok(retry_script) = script_install_agent_interactive(id, pproxy) {
                    retry_installs.push(RetryInstall {
                        id: id.to_string(),
                        label: row.display_name(),
                        script: retry_script,
                    });
                }
                continue;
            }
        }
        let chosen = models.get(id).cloned();
        let model = match chosen {
            Some(m) if valid_model_ref(&m) => Some(m),
            Some(_) => {
                steps.push(Step {
                    ok: false,
                    text: format!(
                        "{}: selected model is not a mac/... model; choose a model with m",
                        row.display_name()
                    ),
                });
                continue;
            }
            None => default_model.clone(),
        };
        let Some(model) = model else {
            steps.push(Step {
                ok: false,
                text: format!(
                    "{}: no mac/... model is available from provider mac",
                    row.display_name()
                ),
            });
            continue;
        };
        let script = match script_wire_agent(row.magpie_selector(), &model) {
            Ok(s) => s,
            Err(e) => {
                steps.push(Step {
                    ok: false,
                    text: format!("{}: {e}", row.display_name()),
                });
                continue;
            }
        };
        run_step(
            exec,
            alias,
            &mut steps,
            progress,
            &format!("Wire {}", row.display_name()),
            &script,
            None,
            T_WIRE,
        );
    }
    let any_checked = !selected_rows.is_empty();
    if agents_ready && !any_checked {
        steps.push(Step {
            ok: true,
            text: "No agents checked; installations and agent wiring left untouched".into(),
        });
    }

    let ok = steps.iter().all(|s| s.ok);
    let notes = if ok {
        Vec::new()
    } else {
        vec!["Apply is not transactional: steps that already succeeded remain applied; retry Apply (idempotent) or use the manual guide".into()]
    };
    AgentReport {
        title: format!("Apply · {alias}"),
        steps,
        manual: manual_apply_guide(tunnel_port, pproxy, checked, models, Some(before)),
        notes,
        retry_installs,
    }
}

/// Safe, secret-free manual continuation for a failed Apply. Shown only when
/// at least one step failed, so the user can inspect the error, leave the
/// TUI and finish the remaining work directly in a shell. `$KEY` is a
/// placeholder for a gateway secret; no secret value is ever embedded here.
pub fn manual_apply_guide(
    tunnel_port: u16,
    proxy_port: Option<u16>,
    checked: &[String],
    models: &HashMap<String, String>,
    probe: Option<&AgentProbe>,
) -> Vec<String> {
    let root = format!("http://127.0.0.1:{tunnel_port}");
    let route = match proxy_port {
        Some(p) => format!("127.0.0.1:{p} proxy first, direct retry if it fails"),
        None => "direct with inherited *_proxy variables unset".into(),
    };
    let mut out = vec![
        format!("tunnel: ensure host Magpie via `remote-state net` -> {root} (network: {route})"),
        "magpie: curl -fsSL --proto '=https' --tlsv1.2 https://usemagpie.ai/install.sh | sh -s -- --tui; magpie daemon install; magpie daemon status".into(),
    ];
    let provider = match probe.map(|p| &p.provider) {
        Some(ProviderCheck::Missing) | None => format!(
            "printf '%s\\n' \"$KEY\" | magpie provider add remote-magpie - url={root} id=mac"
        ),
        Some(ProviderCheck::Mismatch(_)) => format!("magpie provider set mac url={root}"),
        Some(ProviderCheck::Points) | Some(ProviderCheck::Unknown) => {
            "magpie provider show mac".into()
        }
    };
    let mut provider_line = format!("provider: {provider}");
    if probe.is_none_or(|p| !p.provider_key_set) {
        provider_line.push_str("; printf '%s\\n' \"$KEY\" | magpie provider key mac -");
    }
    provider_line.push_str("; magpie provider refresh mac");
    out.push(provider_line);
    if checked.is_empty() {
        out.push("agents: none checked; leave existing agent wiring untouched".into());
    } else {
        let mut wires = Vec::new();
        let default = probe.and_then(|p| p.default_model());
        let mut entries: Vec<(String, String, String, bool)> = Vec::new();
        if let Some(p) = probe {
            for row in p.rows_or_core() {
                if checked.contains(&row.id) {
                    entries.push((
                        row.id.clone(),
                        row.magpie_selector().to_string(),
                        row.display_name(),
                        row.installed,
                    ));
                }
            }
            for id in checked {
                if !entries.iter().any(|(eid, _, _, _)| eid == id) {
                    let row = p.row(id);
                    let selector = row.magpie_selector().to_string();
                    entries.push((id.clone(), selector, row.display_name(), row.installed));
                }
            }
        } else {
            for id in checked {
                let name = agent::core_agent_name(id).unwrap_or(id).to_string();
                entries.push((id.clone(), id.clone(), name, false));
            }
        }
        for (id, selector, name, installed) in entries {
            let model = models
                .get(&id)
                .cloned()
                .or_else(|| default.clone())
                .unwrap_or_else(|| "mac/...".into());
            let needs_install = probe.is_some() && !installed;
            let prefix = if needs_install && (id == "agy" || !agent::is_core_agent(&id)) {
                format!("install {name} manually first; ")
            } else if needs_install {
                "install CLI first; ".into()
            } else {
                String::new()
            };
            let shown_selector = if selector.chars().any(char::is_whitespace) {
                format!("'{selector}'")
            } else {
                selector
            };
            wires.push(format!("{prefix}magpie {shown_selector} {model}"));
        }
        out.push(format!("agents: {}", wires.join("; ")));
    }
    out.push(
        "local key: if a new key was created here and not delivered, retry Apply in the TUI while its secret is retained in memory; for manual use create a fresh key (`magpie gateway-key add <new-name>`) and remove unused local keys from the key menu".into(),
    );
    out.push(
        "partial changes: Apply is not transactional and does not roll back completed steps".into(),
    );
    out.push("verify: magpie ls; magpie provider show mac".into());
    out
}

pub fn manual_update_guide(proxy_port: Option<u16>) -> Vec<String> {
    let mut out = Vec::new();
    match proxy_port {
        Some(p) => {
            out.push(format!(
                "magpie update --proxy http://127.0.0.1:{p}  (if the proxy fails: env -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY magpie update)"
            ));
        }
        None => out.push(
            "env -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY magpie update".into(),
        ),
    }
    out.push("magpie daemon status; magpie status --json; magpie ls".into());
    out
}

/// Tunnel step delegated to the existing Magpie channel planner/executor.
/// The returned outcome carries the fresh local LaunchAgent state and remote
/// Magpie probe so the UI can apply them directly.
pub fn ensure_tunnel(
    ctx: &OpContext,
    idx: usize,
    state: Option<&crate::magpie::MagpieState>,
) -> Result<crate::proxy_ops::OpOutcome, String> {
    let alias = ctx.names.get(idx).cloned().unwrap_or_default();
    let local = state
        .map(|s| s.local.clone())
        .unwrap_or_else(|| crate::proxy::LocalService::missing(ctx.magpie.label.clone()));
    crate::proxy_ops::plan_magpie_action(
        crate::proxy_ops::NetAction::Ensure,
        &alias,
        &local,
        state,
        &ctx.magpie,
        &ctx.wrapper_dir,
    )?;
    Ok(crate::proxy_ops::execute_magpie(
        ctx,
        idx,
        crate::proxy_ops::NetAction::Ensure,
        state,
    ))
}

/// Remote command for the interactive handoff. With a confirmed proxy the TUI
/// starts with the same proxy-first environment as our daemon configuration;
/// without one it starts clean (no proxy variables) so any service it starts
/// on exit does not inherit a stale proxy.
pub fn tui_remote_command(program: Option<&str>, proxy_port: Option<u16>) -> String {
    let base = match program {
        Some(p) if p.starts_with('/') => format!("{} tui", shell_quote(p)),
        _ => "\"$HOME/.local/bin/magpie\" tui".to_string(),
    };
    match proxy_port {
        Some(port) => {
            let url = format!("http://127.0.0.1:{port}");
            format!(
                "env -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY http_proxy={u} https_proxy={u} HTTP_PROXY={u} HTTPS_PROXY={u} all_proxy={u} ALL_PROXY={u} no_proxy=127.0.0.1,localhost,::1 NO_PROXY=127.0.0.1,localhost,::1 {base}",
                u = shell_quote(&url)
            )
        }
        None => format!(
            "env -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY {base}"
        ),
    }
}

/// SSH arguments for the embedded `magpie tui` modal: isolated SSH options
/// with a remote pseudo-terminal (`-t`), the alias, then the remote command.
pub fn magpie_tui_args(
    opts: &SshOpts,
    alias: &str,
    program: Option<&str>,
    proxy_port: Option<u16>,
) -> Vec<String> {
    let remote_cmd = tui_remote_command(program, proxy_port);
    let mut args = opts.tty_args();
    args.push(alias.to_string());
    args.push(remote_cmd);
    args
}

pub fn update_remote(
    exec: &dyn RemoteExec,
    alias: &str,
    proxy_port: Option<u16>,
    progress: &dyn Fn(&str),
) -> AgentReport {
    let mut steps = Vec::new();
    let script = script_update_magpie(proxy_port);
    run_step(
        exec,
        alias,
        &mut steps,
        progress,
        "Magpie update",
        &script,
        None,
        T_UPDATE,
    );
    AgentReport {
        retry_installs: Vec::new(),
        title: format!("Update Magpie · {alias}"),
        steps,
        manual: manual_update_guide(proxy_port),
        notes: Vec::new(),
    }
}

/// Follow-up steps and notes after an `update_remote` run, derived from the
/// before/after probe. The old version is recorded before the job starts, so
/// the report can show `old -> new`; an unchanged version is called out instead
/// of claiming an update happened, and a stale daemon proxy env is flagged as a
/// non-fatal note (Apply refreshes the daemon).
pub fn update_verification(
    old_version: Option<&str>,
    update_ok: bool,
    after: &AgentProbe,
    proxy_port: Option<u16>,
) -> (Vec<Step>, Vec<String>) {
    let mut steps = Vec::new();
    let mut notes = Vec::new();
    if let Some(e) = &after.ssh_error {
        steps.push(Step {
            ok: false,
            text: format!("Verify Magpie: probe failed: {e}"),
        });
        return (steps, notes);
    }
    let old = old_version.unwrap_or("unknown");
    let new = after.version().unwrap_or("unknown");
    if old != new {
        steps.push(Step {
            ok: true,
            text: format!("Magpie version: {old} → {new}"),
        });
    } else if update_ok {
        steps.push(Step {
            ok: true,
            text: format!(
                "Magpie version: {old} (unchanged; already the newest release or the running instance was not replaced)"
            ),
        });
    } else {
        steps.push(Step {
            ok: true,
            text: format!("Magpie version: still {old}"),
        });
    }
    if update_ok && !after.running() {
        steps.push(Step {
            ok: false,
            text: "Magpie running: not running after update; start it from the net channel or `magpie tui`".into(),
        });
    }
    if after.daemon_installed {
        if !after.daemon_active() {
            notes.push(format!(
                "daemon is {}; press a (Apply) or run `magpie daemon install` to repair",
                after.daemon_state
            ));
        }
        if let Some(p) = proxy_port {
            match after.daemon_proxy_port {
                Some(d) if d != p => notes.push(format!(
                    "daemon env proxy 127.0.0.1:{d} ≠ current proxy 127.0.0.1:{p}; press a (Apply) to refresh the daemon unit"
                )),
                None => notes.push(format!(
                    "daemon env has no proxy port; current proxy is 127.0.0.1:{p}; press a (Apply) to refresh the daemon unit"
                )),
                _ => {}
            }
        }
    }
    (steps, notes)
}

// --------------------------------------------------------- local key ops ----

pub fn valid_key_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.len() <= 64
        && !n.starts_with('-')
        && !n.chars().any(|c| c.is_control() || c == '\t' || c == '\n')
}

pub fn create_local_key(name: &str) -> Result<String, String> {
    let name = name.trim();
    if !valid_key_name(name) {
        return Err("key name must be 1–64 printable characters and not start with '-'".into());
    }
    let program = agent::local_magpie_program();
    agent::local_key_secret(&program, "add", name, Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::magpie::ProviderCheck;

    struct LocalExec {
        home: std::path::PathBuf,
        bin: std::path::PathBuf,
        calls: std::cell::RefCell<Vec<(String, Option<String>)>>,
    }

    impl RemoteExec for LocalExec {
        fn run_script(
            &self,
            _alias: &str,
            script: &str,
            stdin_secret: Option<&str>,
            _timeout: Duration,
        ) -> Result<CmdResult, String> {
            self.calls
                .borrow_mut()
                .push((script.to_string(), stdin_secret.map(str::to_string)));
            let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display());
            let mut cmd = if stdin_secret.is_some() {
                let mut c = Command::new("sh");
                c.arg("-c").arg(script);
                c
            } else {
                let mut c = Command::new("sh");
                c.arg("-s");
                c
            };
            cmd.env_clear()
                .env("HOME", &self.home)
                .env("PATH", &path)
                .env("USER", "tester")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn sh");
            {
                let mut si = child.stdin.take().unwrap();
                if let Some(sec) = stdin_secret {
                    let _ = si.write_all(sec.as_bytes());
                    let _ = si.write_all(b"\n");
                } else {
                    let _ = si.write_all(script.as_bytes());
                }
            }
            let out = child.wait_with_output().expect("wait sh");
            Ok(CmdResult {
                status: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            })
        }
    }

    fn sample_probe(overrides: &str) -> AgentProbe {
        let text = format!(
            "GB\t1\nGM\t1\t0.1.6896\nGP\tpoints\t127.0.0.1:34250\nAX\t/h/.local/bin/magpie\nAR\tserve\n\
             AL\t  Claude Code   mac/auto/x  ·  ~/.claude/settings.json\nAL\t  Pi   magpie/group/demo  ·  ~/.pi/agent/settings.json\n\
             AM\tclaude\t0\tClaude Code model mac/auto/x\nAM\tpi\t0\tPi model magpie/group/demo\n\
             PX\t0\tRemote magpie mac\nPV\t  chat       http://127.0.0.1:34250/v1\nPV\t  key        sk-…abcd\n\
             PV\t  models     2 exposed · fetched 2m ago\nPV\t             mac/auto/x  X\nPV\t             mac/auto/y  Y\n\
             AD\t1\tactive\t7897\t1\nAI\tno\n{overrides}"
        );
        agent::parse_agent_probe(&text, 34250)
    }

    fn unique_base(tag: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("agent-ops-{tag}-{}-{n}", std::process::id()))
    }

    fn fake_home() -> (std::path::PathBuf, std::path::PathBuf) {
        let base = unique_base("fake-home");
        let bin = base.join("bin");
        let home = base.join("home");
        std::fs::create_dir_all(bin.join("x")).unwrap();
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        // Fake magpie: logs args and stdin length, mimics the handful of
        // subcommands the scripts use.
        let log = base.join("magpie.log");
        let fake = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
case "$1" in
  provider)
    case "$2" in
      add) cat >/dev/null; echo "added $4"; exit 0 ;;
      set) echo "saved"; exit 0 ;;
      key) n=$(cat | wc -c | tr -d ' '); echo "key set bytes=$n"; exit 0 ;;
      refresh) echo "refreshed"; exit 0 ;;
    esac ;;
  claude|pi|codex|agy) echo "wired $1 $2"; exit 0 ;;
esac
exit 0
"#,
            log = shell_quote(&log.display().to_string())
        );
        let m = home.join(".local/bin/magpie");
        std::fs::write(&m, fake).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (home, bin)
    }

    #[test]
    fn all_operation_scripts_are_valid_posix_shell() {
        let mut scripts = vec![
            script_install_magpie(Some(7897)),
            script_install_magpie(None),
            script_update_magpie(Some(7897)),
            script_daemon_install(Some(7897)),
            script_daemon_install(None),
            script_provider_add(34250, Some(7897)),
            script_provider_set_url(34250, Some(7897)),
            script_provider_key(Some(7897)),
            script_provider_refresh(Some(7897)),
            script_wire_agent("claude", "mac/auto/x").unwrap(),
        ];
        for id in ["claude", "codex", "pi"] {
            scripts.push(script_install_agent(id, Some(7897)).unwrap());
            scripts.push(script_install_agent(id, None).unwrap());
            scripts.push(script_install_agent_interactive(id, Some(7897)).unwrap());
            scripts.push(script_install_agent_interactive(id, None).unwrap());
        }
        scripts.push(REMOTE_RUNNER.to_string());
        for s in scripts {
            let out = Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&s)
                .output()
                .expect("sh -n");
            assert!(
                out.status.success(),
                "invalid script: {}\n{}",
                String::from_utf8_lossy(&out.stderr),
                s
            );
        }
        assert!(script_install_agent("agy", None).is_err());
        assert!(script_install_agent_interactive("agy", None).is_err());
    }

    #[test]
    fn interactive_installer_scripts_use_tty_variant_and_args_force_remote_tty() {
        let pi = script_install_agent_interactive("pi", Some(7897)).unwrap();
        assert!(
            pi.contains("rs_install_from_url_tty https://pi.dev/install.sh sh"),
            "{pi}"
        );
        assert!(pi.contains("rs_install_from_url_tty() {"), "{pi}");
        let call_line = pi
            .lines()
            .find(|l| l.contains("https://pi.dev/install.sh"))
            .unwrap();
        assert!(!call_line.contains("</dev/null"), "{call_line}");
        assert!(!call_line.contains("CI=1"), "{call_line}");
        let claude = script_install_agent_interactive("claude", None).unwrap();
        assert!(
            claude.contains("rs_install_from_url_tty https://claude.ai/install.sh bash"),
            "{claude}"
        );
        let codex = script_install_agent_interactive("codex", None).unwrap();
        assert!(
            codex.contains(
                "rs_install_from_url_tty https://chatgpt.com/codex/install.sh sh CODEX_NON_INTERACTIVE=1"
            ),
            "{codex}"
        );

        let opts = SshOpts {
            ssh: "ssh".into(),
            connect_timeout: 2,
            probe_timeout: 2,
            debug: false,
            control_path: None,
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        };
        let args = interactive_install_args(&opts, "alpha", "echo 'hi there'\nexit 0\n");
        assert_eq!(args[args.len() - 2], "alpha");
        assert!(args.contains(&"-t".to_string()), "{args:?}");
        assert!(
            !args
                .windows(2)
                .any(|w| w[0] == "-o" && w[1] == "RequestTTY=no"),
            "{args:?}"
        );
        // The remote command quoting round-trips through a shell.
        let out = Command::new("sh")
            .arg("-c")
            .arg(args.last().unwrap())
            .output()
            .expect("sh -c");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hi there\n");
    }

    #[test]
    fn installer_failure_detail_survives_a_failed_direct_download() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("installer-detail");
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_curl = bin.join("curl");
        std::fs::write(
            &fake_curl,
            r#"#!/bin/sh
case " $* " in *" --proxy "*) ;; *) exit 22 ;; esac
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
[ -n "$out" ] || exit 3
printf 'payload' > "$out"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake_curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_bash = bin.join("bash");
        std::fs::write(
            &fake_bash,
            "#!/bin/sh\necho 'No terminal detected; install Node.js 22.19.0 or newer and npm' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_bash, std::fs::Permissions::from_mode(0o755)).unwrap();

        let script = format!(
            "{}\nrs_install_from_url https://example.test/install.sh bash\n",
            prelude(Some(7897))
        );
        let (rc, out, err) = run_shell_with_env(
            &script,
            &base,
            &[
                ("PATH", &format!("{}:/usr/bin:/bin", bin.display())),
                ("TMPDIR", base.to_str().unwrap()),
            ],
        );
        assert_ne!(rc, 0, "out={out}\nerr={err}");
        let all = format!("{out}\n{err}");
        assert!(all.contains("retrying directly"), "{all}");
        assert!(
            all.contains("installer failed: No terminal detected"),
            "installer output must not be hidden by the failed direct download: {all}"
        );
        assert!(all.contains("direct download also failed"), "{all}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn prelude_uses_proxy_first_and_unset_direct_fallback() {
        let p = prelude(Some(7897));
        assert!(p.contains("PROXY_PORT='7897'"));
        assert!(p.contains("http_proxy=\"$PROXY_URL\""));
        assert!(p.contains("no_proxy=\"127.0.0.1,localhost,::1\""));
        assert!(p.contains("direct_env() { env -u http_proxy"));
        assert!(p.contains("rs_tmpfile() {"));
        assert!(p.contains("--proto '=https' --tlsv1.2"));
        assert!(p.contains("set -C"));
        let d = prelude(None);
        assert!(d.contains("PROXY_PORT='-'"));
        let magpie = script_install_magpie(Some(7897));
        assert!(magpie.contains("rs_tmpfile ||"), "{magpie}");
        assert!(
            magpie.contains("curl -fsSL --proto '=https' --tlsv1.2"),
            "{magpie}"
        );
        assert!(
            !magpie.contains("rs-magpie-install.$$"),
            "predictable temp fallback removed: {magpie}"
        );
        assert!(p.contains("rs_install_from_url() {"), "{p}");
        assert!(p.contains("CI=1 TERM=dumb NO_COLOR=1"), "{p}");
        assert!(p.contains("</dev/null"), "{p}");
        for id in ["claude", "codex", "pi"] {
            let s = script_install_agent(id, Some(7897)).unwrap();
            assert!(s.contains("rs_tmpfile ||"), "{id}: {s}");
            assert!(s.contains("--proto '=https' --tlsv1.2"), "{id}: {s}");
            assert!(!s.contains("mktemp 2>/dev/null ||"), "{id}: {s}");
        }
    }

    #[test]
    fn install_agents_use_official_curl_installers_noninteractively() {
        let claude = script_install_agent("claude", Some(7897)).unwrap();
        assert!(
            claude.contains("rs_install_from_url https://claude.ai/install.sh bash"),
            "{claude}"
        );
        let pi = script_install_agent("pi", None).unwrap();
        assert!(
            pi.contains("rs_install_from_url https://pi.dev/install.sh sh"),
            "{pi}"
        );
        for old in [
            "@earendil-works/pi-coding-agent",
            "bun add",
            "yarn global add",
            "pnpm add",
            "npm install -g",
        ] {
            assert!(
                !pi.contains(old),
                "Pi must use the official installer, not {old}: {pi}"
            );
        }
        let codex = script_install_agent("codex", Some(7897)).unwrap();
        assert!(
            codex.contains("rs_install_from_url https://chatgpt.com/codex/install.sh sh CODEX_NON_INTERACTIVE=1"),
            "{codex}"
        );
        assert!(codex.contains("HOMEBREW_NO_AUTO_UPDATE=1"), "{codex}");
        assert!(codex.contains("--cask codex </dev/null"), "{codex}");
        assert!(
            script_install_agent("pi", None)
                .unwrap()
                .contains("rs_tmpfile ||"),
            "Pi installer download must use the private temp file helper"
        );
    }

    #[test]
    fn rs_tmpfile_creates_private_file_with_or_without_mktemp() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("tmpfile");
        std::fs::create_dir_all(&base).unwrap();
        let tmpdir = base.join("tmp");
        std::fs::create_dir_all(&tmpdir).unwrap();
        let script = format!(
            "{}\nrs_tmpfile || exit 1\nprintf '%s' \"$tmp\"\n",
            prelude(None)
        );
        // Normal path: mktemp succeeds and the file is mode 600.
        let (rc, out, err) =
            run_shell_with_env(&script, &base, &[("TMPDIR", tmpdir.to_str().unwrap())]);
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        let p = std::path::PathBuf::from(out.trim());
        assert!(p.starts_with(&tmpdir), "{}", p.display());
        assert!(p.is_file());
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_file(&p).unwrap();

        // Fallback path: mktemp is unavailable/failing; noclobber under umask
        // 077 still creates a fresh private file.
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("mktemp");
        std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let (rc, out, err) = run_shell_with_env(
            &script,
            &base,
            &[("TMPDIR", tmpdir.to_str().unwrap()), ("PATH", &path)],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        let p = std::path::PathBuf::from(out.trim());
        assert!(p.starts_with(&tmpdir), "{}", p.display());
        assert!(p.is_file());
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn daemon_env_is_deliberate_and_respects_proxy_availability() {
        let s = script_daemon_install(Some(7897));
        assert!(s.contains("env -i HOME=\"$HOME\""));
        assert!(s.contains("http_proxy=\"$PROXY_URL\""));
        assert!(s.contains("XDG_RUNTIME_DIR"));
        assert!(s.contains("PATH=\"$mdir:$HOME/.local/bin:"));
        let none = script_daemon_install(None);
        // The env is rebuilt from scratch and only adds proxy vars inside the
        // `if [ "$USE_PROXY" = 1 ]` branch.
        assert!(none.contains("env -i HOME=\"$HOME\""));
        assert!(none.contains("if [ \"$USE_PROXY\" = 1 ]; then\n    set -- \"$@\" http_proxy"));
    }

    #[test]
    fn model_validation_rejects_shell_and_non_mac_models() {
        assert!(valid_model_ref("mac/auto/demo-fast[1m]"));
        assert!(valid_model_ref("mac/group/demo"));
        assert!(!valid_model_ref("other/model"));
        assert!(!valid_model_ref("mac/auto/x; rm -rf /"));
        assert!(!valid_model_ref("mac/auto/$(id)"));
        assert!(!valid_model_ref(""));
        assert!(!valid_model_ref("-mac/x"));
    }

    #[test]
    fn apply_is_idempotent_when_everything_matches() {
        let (home, bin) = fake_home();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let probe = sample_probe("");
        let mut models = HashMap::new();
        models.insert("claude".to_string(), "mac/auto/x".to_string());
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["claude".to_string()],
            &models,
            None,
            None,
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        // Only the wiring command should have run.
        assert_eq!(exec.calls.borrow().len(), 1);
        let log = std::fs::read_to_string(exec.home.parent().unwrap().join("magpie.log")).unwrap();
        assert_eq!(log.trim(), "claude mac/auto/x");
        assert!(report.plain_text().contains("already installed"));
    }

    #[test]
    fn apply_adds_provider_with_secret_on_stdin_never_argv() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home: home.clone(),
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let mut probe = sample_probe("");
        probe.provider = ProviderCheck::Missing;
        probe.provider_root = None;
        probe.provider_key_set = false;
        probe.provider_models.clear();
        probe.daemon_installed = false;
        probe.daemon_state = "none".into();
        // No fake systemctl: daemon step will fail, but provider add must
        // still carry the secret on stdin only.
        let secret = ["test", "key", "000"].join("-");
        let key = KeyMaterial {
            label: "new key 'h'".into(),
            secret: secret.clone(),
        };
        let report = apply_remote(
            &exec,
            "h",
            34250,
            None,
            &probe,
            &[],
            &HashMap::new(),
            Some(&key),
            None,
            &|_| {},
        );
        let calls = exec.calls.borrow();
        let add = calls
            .iter()
            .find(|(s, _)| s.contains("provider add remote-magpie"))
            .expect("provider add script ran");
        assert_eq!(add.1.as_deref(), Some(secret.as_str()));
        assert!(
            !add.0.contains(secret.as_str()),
            "secret must not be in script"
        );
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(
            !log.contains(secret.as_str()),
            "secret must not reach argv: {log}"
        );
        assert!(log.contains("provider add remote-magpie - url=http://127.0.0.1:34250 id=mac"));
        assert!(log.contains("provider refresh mac"));
        let text = report.plain_text();
        assert!(
            !text.contains(secret.as_str()),
            "secret must not be in report"
        );
        assert!(text.contains("Provider mac (new key 'h')"));
        // No agent checked: leave agents untouched.
        assert!(!log.contains("claude "));
    }

    #[test]
    fn apply_key_rotation_for_existing_provider_uses_stdin() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let mut probe = sample_probe("");
        probe.provider_key_set = false;
        let secret = "sk-existing-SECRET-abc";
        let key = KeyMaterial {
            label: "existing key 'laptop'".into(),
            secret: secret.into(),
        };
        let fresh = probe.clone();
        let fresh_cb = || Some(fresh.clone());
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &[],
            &HashMap::new(),
            Some(&key),
            Some(&fresh_cb),
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(!log.contains(secret));
        assert!(log.contains("provider key mac -"));
        assert!(!log.contains("provider add"));
        assert!(report
            .plain_text()
            .contains("Provider mac key (existing key 'laptop')"));
    }

    #[test]
    fn apply_skips_unchecked_and_reports_agy_manual() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let probe = sample_probe("");
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["agy".to_string()],
            &HashMap::new(),
            None,
            None,
            &|_| {},
        );
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap_or_default();
        // agy cannot be installed automatically; unchecked agents are not
        // touched at all.
        let text = report.plain_text();
        assert!(text.contains("agy: no automated installer"));
        assert!(!log.contains("claude "));
        assert!(!log.contains("pi "));
    }

    #[test]
    fn apply_never_wires_unchecked_harnesses_by_default() {
        // Codex, agy and an extra harness are all detected, but detection is
        // not connection: with nothing checked Apply must not touch any
        // harness route, and with only claude checked it must not touch the
        // other rows either.
        let detections = "AL\t  Codex   native-codex-model  ·  ~/.codex/config.toml\n\
             AL\t  Antigravity CLI   —  ·  ~/.gemini/antigravity-cli/settings.json\n\
             AL\t  OpenCode   native/opencode-model  ·  ~/.config/opencode/opencode.jsonc\n";
        let probe = sample_probe(detections);
        assert!(probe.agent("opencode").is_some());
        assert!(probe.agent("codex").unwrap().installed);

        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &[],
            &HashMap::new(),
            None,
            None,
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap_or_default();
        assert!(log.trim().is_empty(), "no harness should be wired: {log}");
        assert!(report.plain_text().contains("No agents checked"));

        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["claude".to_string()],
            &HashMap::new(),
            None,
            None,
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert_eq!(log.trim(), "claude mac/auto/x", "{log}");
        for untouched in ["codex", "agy", "OpenCode", "Pi"] {
            assert!(!log.contains(untouched), "{untouched} was wired: {log}");
        }
    }

    #[test]
    fn apply_installs_and_wires_only_checked_agents_even_after_failed_installs() {
        let detections = "AL\t  Codex   native-codex-model  ·  ~/.codex/config.toml\n\
             AL\t  Antigravity CLI   —  ·  ~/.gemini/antigravity-cli/settings.json\n";
        let mut probe = sample_probe(detections);
        for row in &mut probe.agents {
            match row.id.as_str() {
                "claude" | "pi" => {
                    row.installed = false;
                    row.cli_missing = false;
                    row.model = None;
                }
                "codex" | "agy" => row.installed = true,
                _ => {}
            }
        }
        assert!(probe.agent("claude").is_some_and(|r| !r.installed));
        assert!(probe.agent("pi").is_some_and(|r| !r.installed));
        assert!(probe.agent("codex").is_some_and(|r| r.installed));
        assert!(probe.agent("agy").is_some_and(|r| r.installed));

        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let curl_log = base.join("curl.log");
        let curl = bin.join("curl");
        std::fs::write(
            &curl,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 22\n",
                shell_quote(&curl_log.display().to_string())
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let fresh_probe = probe.clone();
        let fresh = || Some(fresh_probe.clone());
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["claude".to_string(), "pi".to_string()],
            &HashMap::new(),
            None,
            Some(&fresh),
            &|_| {},
        );
        assert!(!report.ok(), "{}", report.plain_text());
        let text = report.plain_text();
        assert!(text.contains("Install Claude Code"), "{text}");
        assert!(text.contains("Install Pi"), "{text}");
        assert!(!text.contains("Wire "), "{text}");
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap_or_default();
        for line in log.lines() {
            let first = line.split_whitespace().next().unwrap_or("");
            assert!(
                !matches!(first, "claude" | "pi" | "codex" | "agy"),
                "unexpected agent wiring/command: {line}"
            );
        }
    }

    #[test]
    fn apply_wires_extra_harnesses_with_display_name_selectors() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let probe = sample_probe(
            "AL\t  OpenCode   magpie/auto/demo  ·  small x  ·  effort —  ~/.config/opencode/opencode.jsonc\n\
             AL\t  VS Code   —   ~/Library/Application Support/Code/User/settings.json\n\
             AL\t  Sparse   not detected\n",
        );
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["opencode".to_string(), "vs-code".to_string()],
            &HashMap::new(),
            None,
            None,
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(log.contains("OpenCode mac/auto/x"), "{log}");
        assert!(log.contains("VS Code mac/auto/x"), "{log}");
        assert!(!log.contains("sparse"), "{log}");
        // The manual continuation shows the same quoted selector.
        let manual = report.manual.join("\n");
        assert!(manual.contains("magpie 'VS Code' mac/auto/x"), "{manual}");
    }

    #[test]
    fn wire_selector_validation_and_quoting() {
        assert!(valid_agent_selector("VS Code"));
        assert!(valid_agent_selector("opencode"));
        assert!(!valid_agent_selector("-bad"));
        assert!(!valid_agent_selector("bad\nname"));
        assert!(!valid_agent_selector(""));
        let script = script_wire_agent("VS Code", "mac/auto/x").unwrap();
        assert!(script.contains("'VS Code' 'mac/auto/x'"), "{script}");
        assert!(script_wire_agent("VS Code", "mac/auto/$(id)").is_err());
        let injected = script_wire_agent("a'; rm -rf x; echo '", "mac/auto/x").ok();
        if let Some(script) = injected {
            let out = Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
    }

    #[test]
    fn failure_messages_redact_secret() {
        let res = CmdResult {
            status: 1,
            stdout: "RS:\tprovider add failed: bad key sk-LEAK\ntrailing\n".into(),
            stderr: "".into(),
        };
        let msg = failure_detail(&res, Some("sk-LEAK"));
        assert!(!msg.contains("sk-LEAK"));
        assert!(msg.contains("[redacted]"));
    }

    fn env_map(text: &str) -> HashMap<String, String> {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn run_shell_with_env(
        script: &str,
        home: &std::path::Path,
        extra: &[(&str, &str)],
    ) -> (i32, String, String) {
        let mut cmd = Command::new("sh");
        cmd.arg("-s")
            .env_clear()
            .env("HOME", home)
            .env("USER", "tester")
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn sh");
        {
            use std::io::Write;
            let mut si = child.stdin.take().unwrap();
            let _ = si.write_all(script.as_bytes());
        }
        let out = child.wait_with_output().expect("wait sh");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    #[test]
    fn daemon_install_env_is_deliberate_in_proxy_and_direct_modes() {
        use std::os::unix::fs::PermissionsExt;
        let make = |label: &str| {
            let base = unique_base(&format!("env-{label}"));
            let home = base.join("home");
            std::fs::create_dir_all(home.join(".local/bin")).unwrap();
            let m = home.join(".local/bin/magpie");
            std::fs::write(
                &m,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" > {args}\nenv > {env}\nexit 0\n",
                    args = shell_quote(&home.join("args.txt").display().to_string()),
                    env = shell_quote(&home.join("env.txt").display().to_string())
                ),
            )
            .unwrap();
            std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o755)).unwrap();
            (base, home)
        };

        // Proxy available: stale inherited proxy vars are replaced with the
        // confirmed remote proxy port and NO_PROXY keeps loopback local.
        let (base, home) = make("proxy");
        let (rc, out, err) = run_shell_with_env(
            &script_daemon_install(Some(7897)),
            &home,
            &[
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("HTTP_PROXY", "http://stale.invalid:1"),
                ("http_proxy", "http://stale.invalid:1"),
                ("https_proxy", "http://stale.invalid:2"),
                ("ALL_PROXY", "socks5://stale.invalid:3"),
                ("NO_PROXY", "stale.invalid"),
                ("STALE_ONLY", "leak"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        let env = env_map(&std::fs::read_to_string(home.join("env.txt")).unwrap());
        assert_eq!(
            env.get("http_proxy").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            env.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            env.get("https_proxy").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            env.get("all_proxy").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            env.get("ALL_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            env.get("no_proxy").map(String::as_str),
            Some("127.0.0.1,localhost,::1")
        );
        assert_eq!(
            env.get("NO_PROXY").map(String::as_str),
            Some("127.0.0.1,localhost,::1")
        );
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/run/user/1000")
        );
        assert_eq!(env.get("USER").map(String::as_str), Some("tester"));
        assert!(
            !env.contains_key("STALE_ONLY"),
            "parent env leaked: {env:?}"
        );
        let path = env.get("PATH").unwrap();
        let home_bin = format!("{}/.local/bin", home.display());
        assert!(
            path.starts_with(&format!("{home_bin}:{home_bin}:")),
            "{path}"
        );
        assert!(!path.contains("stale"), "{path}");
        assert!(std::fs::read_to_string(home.join("args.txt"))
            .unwrap()
            .contains("daemon install"));
        let _ = std::fs::remove_dir_all(&base);

        // No usable proxy: no proxy variables at all and no inherited ones.
        let (base, home) = make("direct");
        let (rc, out, err) = run_shell_with_env(
            &script_daemon_install(None),
            &home,
            &[
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("HTTP_PROXY", "http://stale.invalid:1"),
                ("http_proxy", "http://stale.invalid:1"),
                ("https_proxy", "http://stale.invalid:2"),
                ("ALL_PROXY", "socks5://stale.invalid:3"),
                ("NO_PROXY", "stale.invalid"),
                ("STALE_ONLY", "leak"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        let env = env_map(&std::fs::read_to_string(home.join("env.txt")).unwrap());
        for k in [
            "http_proxy",
            "https_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NO_PROXY",
            "STALE_ONLY",
        ] {
            assert!(!env.contains_key(k), "{k} should be absent: {env:?}");
        }
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/run/user/1000")
        );
        assert!(env
            .get("PATH")
            .unwrap()
            .starts_with(&format!("{}/.local/bin:", home.display())));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn proxy_first_runtime_prefers_proxy_then_falls_back_direct() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("fallback");
        std::fs::create_dir_all(&base).unwrap();
        let log = base.join("probe.log");
        let probe = base.join("probe");
        std::fs::write(
            &probe,
            format!(
                r#"#!/bin/sh
printf 'http_proxy=%s|https_proxy=%s|HTTP_PROXY=%s|NO_PROXY=%s\n' "${{http_proxy:-none}}" "${{https_proxy:-none}}" "${{HTTP_PROXY:-none}}" "${{NO_PROXY:-none}}" >> {log}
if [ -n "${{http_proxy:-}}" ]; then
    if [ "${{FAIL_PROXY:-0}}" = 1 ]; then exit 7; fi
    echo proxy
else
    echo direct
fi
"#,
                log = shell_quote(&log.display().to_string())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = shell_quote(&probe.display().to_string());
        let stale = "http://stale.invalid:9";

        // Proxy confirmed: first attempt uses it, a failed proxy request
        // retries with every proxy variable unset.
        let script = format!(
            "{}\nFAIL_PROXY=1 rs_run_net {p} || rs_fail run_failed\necho done\n",
            prelude(Some(7897))
        );
        let (rc, out, err) = run_shell_with_env(
            &script,
            &base,
            &[
                ("HTTP_PROXY", stale),
                ("http_proxy", stale),
                ("NO_PROXY", "stale.invalid"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        assert!(out.contains("proxy failed; retrying directly"), "{out}");
        assert!(out.contains("direct"), "{out}");
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "http_proxy=http://127.0.0.1:7897|https_proxy=http://127.0.0.1:7897|HTTP_PROXY=http://127.0.0.1:7897|NO_PROXY=127.0.0.1,localhost,::1"
        );
        assert_eq!(
            lines[1],
            "http_proxy=none|https_proxy=none|HTTP_PROXY=none|NO_PROXY=none"
        );
        let _ = std::fs::remove_file(&log);

        // No proxy confirmed: goes direct at once and clears stale parent vars.
        let script = format!("{}\nrs_run_net {p} || rs_fail run_failed\nrs_proxy_or_direct {p} >/dev/null || rs_fail pod_failed\n", prelude(None));
        let (rc, out, err) = run_shell_with_env(
            &script,
            &base,
            &[
                ("HTTP_PROXY", stale),
                ("http_proxy", stale),
                ("HTTPS_PROXY", stale),
                ("NO_PROXY", "stale.invalid"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        assert!(out.contains("direct"), "{out}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        for line in text.lines() {
            assert_eq!(
                line,
                "http_proxy=none|https_proxy=none|HTTP_PROXY=none|NO_PROXY=none"
            );
        }
        assert!(!text.contains("stale"), "{text}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fetch_downloads_through_proxy_first_then_direct_without_stale_env() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("fetch");
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = base.join("curl.log");
        let fake = bin.join("curl");
        std::fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
printf '%s|env=%s\n' "$*" "${{http_proxy:-none}}" >> {log}
case " $* " in
  *" --proxy "*) exit 22 ;;
esac
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
[ -n "$out" ] || exit 3
printf 'payload' > "$out"
"#,
                log = shell_quote(&log.display().to_string())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out_file = base.join("install.sh");
        let script = format!(
            "{}\nrs_fetch https://example.test/install.sh {} || rs_fail fetch_failed\necho fetched\n",
            prelude(Some(7897)),
            shell_quote(&out_file.display().to_string())
        );
        let (rc, out, err) = run_shell_with_env(
            &script,
            &base,
            &[
                ("PATH", &format!("{}:/usr/bin:/bin", bin.display())),
                ("HTTP_PROXY", "http://stale.invalid:9"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        assert!(
            out.contains("proxy download failed; retrying directly"),
            "{out}"
        );
        assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "payload");
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("--proxy http://127.0.0.1:7897"),
            "{lines:?}"
        );
        assert!(!lines[1].contains("--proxy"), "{lines:?}");
        assert!(
            lines[1].contains("env=none"),
            "direct download must not inherit a proxy env: {lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("stale")), "{lines:?}");

        // No proxy: one direct download, stale environment removed.
        std::fs::remove_file(&log).unwrap();
        let script = format!(
            "{}\nrs_fetch https://example.test/install.sh {} || rs_fail fetch_failed\n",
            prelude(None),
            shell_quote(&out_file.display().to_string())
        );
        let (rc, out, err) = run_shell_with_env(
            &script,
            &base,
            &[
                ("PATH", &format!("{}:/usr/bin:/bin", bin.display())),
                ("HTTP_PROXY", "http://stale.invalid:9"),
                ("http_proxy", "http://stale.invalid:9"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(!text.contains("--proxy"), "{text}");
        assert!(text.contains("env=none"), "{text}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_uses_fresh_probe_models_after_adding_provider() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let mut before = sample_probe("");
        before.provider = ProviderCheck::Missing;
        before.provider_root = None;
        before.provider_key_set = false;
        before.provider_models.clear();
        let mut fresh = before.clone();
        fresh.provider = ProviderCheck::Points;
        fresh.provider_root = Some("http://127.0.0.1:34250".into());
        fresh.provider_key_set = true;
        fresh.provider_models = vec!["mac/group/demo".into(), "mac/auto/new".into()];
        let calls = std::cell::Cell::new(0);
        let fresh_cb = || {
            calls.set(calls.get() + 1);
            Some(fresh.clone())
        };
        let secret = ["test", "key", "fresh"].join("-");
        let key = KeyMaterial {
            label: "new key 'h'".into(),
            secret: secret.clone(),
        };
        let mut models = HashMap::new();
        models.insert("pi".to_string(), "mac/group/demo".to_string());
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &before,
            &["claude".to_string(), "pi".to_string()],
            &models,
            Some(&key),
            Some(&fresh_cb),
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        assert_eq!(
            calls.get(),
            1,
            "fresh probe should run once after provider change"
        );
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(
            log.contains("provider add remote-magpie - url=http://127.0.0.1:34250 id=mac"),
            "{log}"
        );
        assert!(log.contains("provider refresh mac"), "{log}");
        // Claude had no explicit pick: default prefers mac/auto/... from the
        // fresh model list. Pi uses its explicit selection.
        assert!(log.contains("claude mac/auto/new"), "{log}");
        assert!(log.contains("pi mac/group/demo"), "{log}");
        assert!(!log.contains(&secret));
    }

    #[test]
    fn apply_fixes_mismatched_provider_url_and_refreshes() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let before = sample_probe("");
        let mut fresh = before.clone();
        fresh.provider_root = Some("http://127.0.0.1:34251".into());
        fresh.provider_models = vec!["mac/auto/only-fresh".into()];
        let calls = std::cell::Cell::new(0);
        let fresh_cb = || {
            calls.set(calls.get() + 1);
            Some(fresh.clone())
        };
        let report = apply_remote(
            &exec,
            "h",
            34251,
            Some(7897),
            &before,
            &["claude".to_string()],
            &HashMap::new(),
            None,
            Some(&fresh_cb),
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        assert_eq!(calls.get(), 1);
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(
            log.contains("provider set mac url=http://127.0.0.1:34251"),
            "{log}"
        );
        assert!(log.contains("provider refresh mac"), "{log}");
        assert!(!log.contains("provider add"), "{log}");
        assert!(log.contains("claude mac/auto/only-fresh"), "{log}");
    }

    #[test]
    fn daemon_install_refreshes_when_proxy_env_or_path_differs() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let probe = sample_probe("");
        // Probe says daemon is active on 7897; Apply without a usable proxy
        // must rebuild the unit environment without proxy vars.
        let report = apply_remote(
            &exec,
            "h",
            34250,
            None,
            &probe,
            &[],
            &HashMap::new(),
            None,
            None,
            &|_| {},
        );
        assert!(report.ok(), "{}", report.plain_text());
        let calls = exec.calls.borrow();
        assert!(
            calls.iter().any(|(s, _)| s.contains("daemon install")),
            "daemon should be reinstalled when its proxy env differs"
        );
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(log.contains("daemon install"), "{log}");
    }

    #[test]
    fn magpie_tui_handoff_uses_valid_tty_args_without_dangling_option() {
        let opts = SshOpts {
            ssh: "/usr/bin/ssh".into(),
            connect_timeout: 4,
            probe_timeout: 10,
            debug: false,
            control_path: Some(std::path::PathBuf::from("/tmp/rs/%C")),
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        };
        let args = magpie_tui_args(&opts, "h", Some("/home/u/.local/bin/magpie"), Some(7897));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert!(args.contains(&"-t"), "{args:?}");
        assert!(!args.contains(&"RequestTTY=no"), "{args:?}");
        for pair in args.windows(2) {
            if pair[0] == "-o" {
                assert!(pair[1].contains('='), "dangling -o in {args:?}");
            }
        }
        let t_pos = args.iter().position(|a| *a == "-t").unwrap();
        let alias_pos = args.iter().position(|a| *a == "h").unwrap();
        assert!(t_pos < alias_pos, "{args:?}");
        assert_eq!(alias_pos, args.len() - 2, "{args:?}");
        let remote = args.last().unwrap();
        assert!(
            remote.contains("magpie") && remote.contains("tui"),
            "{remote}"
        );
    }

    #[test]
    fn tui_remote_command_sets_or_clears_proxy_env() {
        let direct = tui_remote_command(Some("/home/u/.local/bin/magpie"), None);
        assert!(
            direct.starts_with("env -u http_proxy -u https_proxy"),
            "{direct}"
        );
        assert!(!direct.contains("http_proxy=http"), "{direct}");
        assert!(
            direct.ends_with("'/home/u/.local/bin/magpie' tui"),
            "{direct}"
        );
        let proxied = tui_remote_command(Some("/home/u/my magpie"), Some(7897));
        assert!(
            proxied.contains("http_proxy='http://127.0.0.1:7897'"),
            "{proxied}"
        );
        assert!(
            proxied.contains("HTTPS_PROXY='http://127.0.0.1:7897'"),
            "{proxied}"
        );
        assert!(
            proxied.contains("no_proxy=127.0.0.1,localhost,::1"),
            "{proxied}"
        );
        assert!(proxied.ends_with("'/home/u/my magpie' tui"), "{proxied}");
        let fallback = tui_remote_command(None, None);
        assert!(
            fallback.ends_with("\"$HOME/.local/bin/magpie\" tui"),
            "{fallback}"
        );
        for cmd in [direct, proxied, fallback] {
            let out = Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&cmd)
                .output()
                .expect("sh -n");
            assert!(out.status.success(), "invalid command: {cmd}");
        }
    }

    #[test]
    fn update_script_tries_proxy_first_then_direct_and_clears_stale_env() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("update");
        let bin = base.join("bin");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let log = base.join("update.log");
        let fake = home.join(".local/bin/magpie");
        std::fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
printf '%s|http_proxy=%s|https_proxy=%s\n' "$*" "${{http_proxy:-none}}" "${{https_proxy:-none}}" >> {log}
if [ -n "${{http_proxy:-}}" ]; then exit 1; fi
exit 0
"#,
                log = shell_quote(&log.display().to_string())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |proxy_port: Option<u16>, extra: &[(&str, &str)]| {
            let mut cmd = Command::new("sh");
            cmd.arg("-s")
                .env_clear()
                .env("HOME", &home)
                .env("USER", "tester")
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (k, v) in extra {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().expect("spawn sh");
            {
                use std::io::Write;
                let mut si = child.stdin.take().unwrap();
                let _ = si.write_all(script_update_magpie(proxy_port).as_bytes());
            }
            let out = child.wait_with_output().expect("wait sh");
            (
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )
        };

        // Proxy confirmed: proxy attempt fails (non-zero), direct retry wins.
        let (rc, out, err) = run(Some(7897), &[("HTTP_PROXY", "http://stale.invalid:9")]);
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        assert!(
            out.contains("proxy update failed; retrying directly"),
            "{out}"
        );
        assert!(out.contains("Magpie updated"), "{out}");
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "update --proxy http://127.0.0.1:7897|http_proxy=http://127.0.0.1:7897|https_proxy=http://127.0.0.1:7897"
        );
        assert_eq!(lines[1], "update|http_proxy=none|https_proxy=none");
        assert!(!lines.iter().any(|l| l.contains("stale")), "{lines:?}");

        // No proxy: single direct call with stale inherited vars removed.
        std::fs::remove_file(&log).unwrap();
        let (rc, out, err) = run(
            None,
            &[
                ("HTTP_PROXY", "http://stale.invalid:9"),
                ("http_proxy", "http://stale.invalid:9"),
                ("HTTPS_PROXY", "http://stale.invalid:9"),
            ],
        );
        assert_eq!(rc, 0, "out={out}\nerr={err}");
        assert!(out.contains("Magpie updated"), "{out}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert_eq!(text.trim(), "update|http_proxy=none|https_proxy=none");
        let _ = bin;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_skips_agent_changes_when_provider_did_not_converge() {
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        // Provider exists but has no key and none was supplied: the key step
        // fails, so agents must stay untouched even though claude is checked.
        let mut probe = sample_probe("");
        probe.provider_key_set = false;
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["claude".to_string()],
            &HashMap::new(),
            None,
            None,
            &|_| {},
        );
        assert!(!report.ok());
        let text = report.plain_text();
        assert!(
            text.contains("Agents: skipped because Magpie / provider mac is not ready"),
            "{text}"
        );
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap_or_default();
        assert!(!log.contains("claude"), "agent must not be wired: {log}");
    }

    #[test]
    fn failed_report_includes_error_and_secret_free_manual_continuation() {
        let (home, bin) = fake_home();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let mut probe = sample_probe("");
        probe.provider = ProviderCheck::Missing;
        probe.provider_root = None;
        probe.provider_key_set = false;
        probe.provider_models.clear();
        let secret = "sk-manual-guide-secret";
        let key = KeyMaterial {
            label: "new key 'h'".into(),
            secret: secret.into(),
        };
        let mut models = HashMap::new();
        models.insert("claude".to_string(), "mac/auto/x".to_string());
        // No fresh callback: the apply stops at the provider verification and
        // must still explain the intended manual sequence without the secret.
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &probe,
            &["claude".to_string()],
            &models,
            Some(&key),
            None,
            &|_| {},
        );
        assert!(!report.ok());
        let text = report.plain_text();
        assert!(!text.contains(secret), "{text}");
        assert!(
            text.contains("fresh probe after the provider change"),
            "{text}"
        );
        assert!(text.contains("Manual continuation:"), "{text}");
        assert!(
            text.contains("magpie provider add remote-magpie - url=http://127.0.0.1:34250 id=mac"),
            "{text}"
        );
        assert!(text.contains("printf '%s\\n' \"$KEY\""), "{text}");
        assert!(text.contains("magpie claude mac/auto/x"), "{text}");
        assert!(
            text.contains("local key: if a new key was created here and not delivered"),
            "{text}"
        );
        assert!(!text.contains("sk-live-secret"), "{text}");
        assert!(text.contains("Apply is not transactional"), "{text}");
        assert!(
            text.contains("verify: magpie ls; magpie provider show mac"),
            "{text}"
        );
        assert!(
            report.notes.iter().any(|n| n.contains("not transactional")),
            "{:?}",
            report.notes
        );
    }

    #[test]
    fn key_names_are_validated() {
        assert!(valid_key_name("gpu-a"));
        assert!(valid_key_name("my-laptop"));
        assert!(!valid_key_name(""));
        assert!(!valid_key_name("-rf"));
        assert!(!valid_key_name("a\nb"));
        assert!(!valid_key_name(&"x".repeat(65)));
    }

    #[test]
    fn provider_add_error_after_persisting_provider_recovers_without_readd() {
        use std::os::unix::fs::PermissionsExt;
        let (home, bin) = fake_home();
        let base = home.parent().unwrap().to_path_buf();
        let log = base.join("magpie.log");
        let fake = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
case "$1 $2" in
  "provider add") cat >/dev/null; echo "provider saved but model fetch failed"; exit 1 ;;
  "provider key") cat >/dev/null; echo "key saved"; exit 0 ;;
  "provider refresh") echo "refreshed"; exit 0 ;;
esac
exit 0
"#,
            log = shell_quote(&log.display().to_string())
        );
        let m = home.join(".local/bin/magpie");
        std::fs::write(&m, fake).unwrap();
        std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exec = LocalExec {
            home,
            bin,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let mut before = sample_probe("");
        before.provider = ProviderCheck::Missing;
        before.provider_root = None;
        before.provider_key_set = false;
        before.provider_models.clear();
        // Add persisted the provider but not the key; the fresh probe shows
        // the provider so Apply must not add it again and should finish the key.
        let mut fresh = sample_probe("");
        fresh.provider_key_set = false;
        let fresh_cb = || Some(fresh.clone());
        let secret = ["test", "key", "recover"].join("-");
        let key = KeyMaterial {
            label: "new key 'h'".into(),
            secret: secret.clone(),
        };
        let report = apply_remote(
            &exec,
            "h",
            34250,
            Some(7897),
            &before,
            &[],
            &HashMap::new(),
            Some(&key),
            Some(&fresh_cb),
            &|_| {},
        );
        let text = report.plain_text();
        assert!(report.ok(), "{text}");
        assert!(
            text.contains("provider exists after the add error; not re-adding"),
            "{text}"
        );
        assert!(text.contains("Provider mac key (new key 'h')"), "{text}");
        assert!(!text.contains(&secret), "{text}");
        let calls = exec.calls.borrow();
        let adds = calls
            .iter()
            .filter(|(s, _)| s.contains("provider add remote-magpie"))
            .count();
        assert_eq!(adds, 1, "provider add must not run twice");
        let keys: Vec<_> = calls
            .iter()
            .filter(|(s, _)| s.contains("provider key mac -"))
            .collect();
        assert_eq!(keys.len(), 1, "key completion runs once");
        assert_eq!(keys[0].1.as_deref(), Some(secret.as_str()));
        assert!(calls
            .iter()
            .any(|(s, _)| s.contains("provider refresh mac")));
        let log = std::fs::read_to_string(base.join("magpie.log")).unwrap();
        assert!(!log.contains(&secret), "secret must stay off argv: {log}");
        assert!(!log.contains(
            "provider add remote-magpie - url=http://127.0.0.1:34250 id=mac\nprovider add"
        ));
    }

    #[test]
    fn update_verification_reports_version_change_and_daemon_drift() {
        let mut after = sample_probe("");
        after.magpie.running = true;
        after.magpie.version = Some("0.1.7000".into());
        after.daemon_installed = true;
        after.daemon_state = "active".into();
        after.daemon_proxy_port = Some(7897);

        let (steps, notes) = update_verification(Some("0.1.6900"), true, &after, Some(7897));
        assert!(steps
            .iter()
            .any(|s| s.ok && s.text.contains("0.1.6900 → 0.1.7000")));
        assert!(notes.is_empty(), "{notes:?}");

        let (steps, notes) = update_verification(Some("0.1.7000"), true, &after, Some(7897));
        assert!(steps
            .iter()
            .any(|s| s.ok && s.text.contains("unchanged; already the newest release")));
        assert!(notes.is_empty(), "{notes:?}");

        let mut drifted = after.clone();
        drifted.daemon_state = "inactive".into();
        drifted.daemon_proxy_port = Some(7880);
        let (_, notes) = update_verification(Some("0.1.7000"), true, &drifted, Some(7897));
        assert!(
            notes.iter().any(|n| n.contains("daemon is inactive")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("127.0.0.1:7880 ≠ current proxy 127.0.0.1:7897")),
            "{notes:?}"
        );
        drifted.daemon_proxy_port = None;
        let (_, notes) = update_verification(Some("0.1.7000"), true, &drifted, Some(7897));
        assert!(
            notes.iter().any(|n| n.contains("no proxy port")),
            "{notes:?}"
        );

        let mut stopped = after.clone();
        stopped.magpie.running = false;
        let (steps, _) = update_verification(Some("0.1.6900"), true, &stopped, Some(7897));
        assert!(
            steps
                .iter()
                .any(|s| !s.ok && s.text.contains("not running after update")),
            "{steps:?}"
        );
        let (steps, _) = update_verification(Some("0.1.7000"), false, &stopped, Some(7897));
        assert!(steps
            .iter()
            .any(|s| s.ok && s.text.contains("still 0.1.7000")));
        assert!(steps.iter().all(|s| s.ok), "{steps:?}");

        let mut broken = after.clone();
        broken.ssh_error = Some("timed out".into());
        let (steps, _) = update_verification(Some("0.1.7000"), false, &broken, Some(7897));
        assert_eq!(steps.len(), 1);
        assert!(!steps[0].ok);
        assert!(steps[0].text.contains("probe failed: timed out"));
    }

    #[test]
    fn prelude_finds_magpie_in_common_user_bin_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("user-path");
        let home = base.join("home");
        let bdir = home.join(".bun/bin");
        std::fs::create_dir_all(&bdir).unwrap();
        let m = bdir.join("magpie");
        std::fs::write(&m, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = format!("{}\nprintf '%s\\n' \"$MAGPIE\"\n", prelude(None));
        let (rc, out, err) = run_shell_with_env(&script, &home, &[]);
        assert_eq!(rc, 0, "out={out} err={err}");
        assert!(
            out.trim().ends_with(".bun/bin/magpie"),
            "prelude did not find magpie in ~/.bun/bin: {out:?}"
        );
        let d = script_daemon_install(Some(7897));
        for dir in [
            "$HOME/.local/bin",
            "$HOME/.bun/bin",
            "$HOME/.cargo/bin",
            "$HOME/.local/share/mise/shims",
        ] {
            assert!(prelude(Some(7897)).contains(dir), "prelude missing {dir}");
            assert!(d.contains(dir), "daemon PATH missing {dir}");
        }
    }

    #[test]
    fn ssh_exec_cancellation_kills_child_and_skips_later_scripts() {
        use std::os::unix::fs::PermissionsExt;
        let base = unique_base("cancel-ssh");
        std::fs::create_dir_all(&base).unwrap();
        let fake = base.join("ssh");
        let marker = base.join("started");
        let script = format!(
            "#!/bin/sh\nprintf started > {}\nexec sleep 30\n",
            shell_quote(&marker.display().to_string())
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = SshOpts {
            ssh: fake.display().to_string(),
            connect_timeout: 1,
            probe_timeout: 1,
            debug: false,
            control_path: None,
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        };

        // Already cancelled: the child is never spawned.
        let pre = Arc::new(AtomicBool::new(true));
        let exec = SshExec {
            opts: &opts,
            cancel: Some(pre),
        };
        let res = exec.run_script("h", "echo hi", None, Duration::from_secs(5));
        assert_eq!(res, Err("cancelled by Ctrl-X".to_string()));
        assert!(!marker.exists(), "pre-cancelled script must not start");

        // Cancel while the child is running: it is killed promptly and the
        // call returns the cancellation error rather than a timeout.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let opts_thread = opts.clone();
        let marker_thread = marker.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let exec = SshExec {
                opts: &opts_thread,
                cancel: Some(cancel_thread),
            };
            let res = exec.run_script("h", "echo hi", None, Duration::from_secs(10));
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker_thread.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker_thread.exists(), "fake ssh did not start");
        cancel.store(true, Ordering::Relaxed);
        let res = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cancelled ssh child returned promptly");
        assert_eq!(res, Err("cancelled by Ctrl-X".to_string()));
        let _ = std::fs::remove_file(&marker);
        let exec = SshExec {
            opts: &opts,
            cancel: Some(cancel),
        };
        assert_eq!(
            exec.run_script("h", "echo next", None, Duration::from_secs(5)),
            Err("cancelled by Ctrl-X".to_string())
        );
        assert!(
            !marker.exists(),
            "later scripts must not start after cancel"
        );
    }
    fn local_ssh_opts(base: &std::path::Path) -> (SshOpts, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let fake = base.join("ssh");
        let log = base.join("ssh-args.log");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {log}\nfor last in \"$@\"; do :; done\nexec sh -c \"$last\"\n",
            log = shell_quote(&log.display().to_string())
        );
        std::fs::write(&fake, body).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = SshOpts {
            ssh: fake.display().to_string(),
            connect_timeout: 1,
            probe_timeout: 1,
            debug: false,
            control_path: None,
            gpu: false,
            procs: false,
            mem: false,
            ext: crate::ext::ExtData::default(),
        };
        (opts, log)
    }

    fn wait_pid_gone(pid: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let alive = Command::new("sh")
                .arg("-c")
                .arg(format!("kill -0 {pid} 2>/dev/null"))
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn remote_runner_executes_scripts_and_pipes_secret_without_argv() {
        let base = unique_base("runner-ok");
        std::fs::create_dir_all(&base).unwrap();
        let (opts, log) = local_ssh_opts(&base);
        let exec = SshExec {
            opts: &opts,
            cancel: None,
        };
        let ok = exec
            .run_script(
                "h",
                "printf 'RS:\\thello\\n'\n",
                None,
                Duration::from_secs(5),
            )
            .unwrap();
        assert!(ok.success(), "{ok:?}");
        assert!(ok.stdout.contains("RS:\thello"), "{ok:?}");
        // A script without a trailing newline is still delivered completely.
        let ok2 = exec
            .run_script(
                "h",
                "printf 'RS:\\tno-newline\\n'",
                None,
                Duration::from_secs(5),
            )
            .unwrap();
        assert!(ok2.success(), "{ok2:?}");
        assert!(ok2.stdout.contains("RS:\tno-newline"), "{ok2:?}");

        let secret = "sk-test-secret-123";
        let script = "rs_key=$(cat)\nprintf 'RS:\\tkeylen=%s\\n' \"${#rs_key}\"\n";
        let ok3 = exec
            .run_script("h", script, Some(secret), Duration::from_secs(5))
            .unwrap();
        assert!(ok3.success(), "{ok3:?}");
        assert!(ok3.stdout.contains("RS:\tkeylen=18"), "{ok3:?}");
        assert!(
            !ok3.stdout.contains(secret),
            "secret leaked to output: {ok3:?}"
        );
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(
            !logged.contains(secret),
            "secret must stay off ssh argv: {logged}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn remote_runner_times_out_and_kills_process_group() {
        let base = unique_base("runner-timeout");
        std::fs::create_dir_all(&base).unwrap();
        let (opts, _log) = local_ssh_opts(&base);
        let pidfile = base.join("child.pid");
        let script = format!(
            "sleep 20 & echo $! > {}\nwait\n",
            shell_quote(&pidfile.display().to_string())
        );
        let exec = SshExec {
            opts: &opts,
            cancel: None,
        };
        let started = Instant::now();
        let res = exec
            .run_script("h", &script, None, Duration::from_secs(6))
            .expect("runner should return a timeout result");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout took {:?}",
            started.elapsed()
        );
        assert!(!res.success());
        let combined = format!("{}\n{}", res.stdout, res.stderr);
        assert!(combined.contains("RS:\ttimed out after 6s"), "{combined}");
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        assert!(wait_pid_gone(&pid), "sleep child {pid} survived timeout");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn remote_runner_cancel_kills_remote_process_group() {
        let base = unique_base("runner-cancel");
        std::fs::create_dir_all(&base).unwrap();
        let (opts, _log) = local_ssh_opts(&base);
        let pidfile = base.join("child.pid");
        let script = format!(
            "sleep 20 & echo $! > {}\nwait\n",
            shell_quote(&pidfile.display().to_string())
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let opts_thread = opts.clone();
        let pidfile_thread = pidfile.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let exec = SshExec {
                opts: &opts_thread,
                cancel: Some(cancel_thread),
            };
            let res = exec.run_script("h", &script, None, Duration::from_secs(20));
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(4);
        while !pidfile_thread.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pidfile_thread.exists(), "remote script did not start");
        let pid = std::fs::read_to_string(&pidfile_thread)
            .unwrap()
            .trim()
            .to_string();
        cancel.store(true, Ordering::Relaxed);
        let res = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cancelled script returned promptly");
        assert_eq!(res, Err("cancelled by Ctrl-X".to_string()));
        assert!(
            wait_pid_gone(&pid),
            "sleep child {pid} survived cancellation"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

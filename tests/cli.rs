//! End-to-end tests for the CLI. A fake `ssh` executable on
//! `REMOTE_STATE_SSH` prints a canned probe record stream, so the test suite
//! never needs a real host. It also logs the arguments so the forwarding
//! isolation flags are asserted from the outside.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("remote-state-cli-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write a fake ssh that logs its arguments and emits one host. `free_mib` is
/// the free VRAM of a single 80G A100.
fn fake_ssh(dir: &Path, free_mib: i64) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let log = dir.join("ssh.log");
    let script = dir.join("ssh");
    let used = 81_920 - free_mib;
    let body = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
printf 'H\tfake-node\tLinux 6.1\t8\t0.10\t0.20\t0.30\t100\n'
printf 'G\t0\tNVIDIA A100-SXM4-80GB\t0\t{used}\t81920\t40\t100\n'
printf 'U\t0\tGPU-fake\n'
printf 'D\tf8a0d5bc53bd474dc0d68eaf3813e9829396653ec02afb9609a1b21c6e695be2\ttrain-a\n'
printf 'P\t123\talice\t4096\tpython\tGPU-fake\tf8a0d5bc53bd474dc0d68eaf3813e9829396653ec02afb9609a1b21c6e695be2\n'
printf 'F\t/data\tnfs4\t192.0.2.10:/data\t1000000\t500000\t500000\n'
"#,
        log = log.display(),
        used = used
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

/// A fake ssh that refuses the first `failures` connections the way a login
/// node at its MaxStartups limit does, then behaves normally.
fn fake_ssh_flaky(dir: &Path, failures: u32) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let log = dir.join("ssh.log");
    let count = dir.join("ssh.count");
    let script = dir.join("ssh");
    let body = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
n=$(cat "{count}" 2>/dev/null || echo 0)
n=$((n + 1))
printf '%s\n' "$n" > "{count}"
if [ "$n" -le {failures} ]; then
    printf 'kex_exchange_identification: banner line 0: Exceeded MaxStartups\n' >&2
    printf 'Connection closed by 192.0.2.10 port 22\n' >&2
    exit 255
fi
printf 'H\tfake-node\tLinux 6.1\t8\t0.10\t0.20\t0.30\t100\n'
printf 'G\t0\tNVIDIA A100-SXM4-80GB\t0\t40960\t81920\t40\t100\n'
"#,
        log = log.display(),
        count = count.display(),
        failures = failures
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

fn run_with_env(
    dir: &Path,
    ssh: &Path,
    args: &[&str],
    config: Option<&Path>,
    extra_env: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_remote-state"));
    cmd.args(args)
        .env("REMOTE_STATE_SSH", ssh)
        .env(
            "REMOTE_STATE_SSH_CONFIG",
            config.unwrap_or(&dir.join("missing-config")),
        )
        .env("REMOTE_STATE_ROLES", dir.join("missing-roles"))
        .env("REMOTE_STATE_CONFIG", dir.join("missing-display-config"))
        // Never read the developer's real LaunchAgents/launchctl in tests.
        .env(
            "REMOTE_STATE_LAUNCH_AGENTS",
            dir.join("missing-launch-agents"),
        )
        .env("REMOTE_STATE_LAUNCHCTL", dir.join("missing-launchctl"))
        .env("NO_COLOR", "1");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run remote-state")
}

fn run(dir: &Path, ssh: &Path, args: &[&str], config: Option<&Path>) -> Output {
    run_with_env(dir, ssh, args, config, &[])
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON: {e}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn json_includes_summary_gpu_fields_and_probe_time() {
    let dir = workdir("json");
    let (ssh, _log) = fake_ssh(&dir, 49_152);

    let out = run(&dir, &ssh, &["--json", "fake1"], None);
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let v = json(&out);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["summary"]["hosts_total"], 1);
    assert_eq!(v["summary"]["hosts_online"], 1);
    assert_eq!(v["summary"]["gpu_count"], 1);
    assert_eq!(v["summary"]["idle_gpus"], 1);
    assert_eq!(v["summary"]["max_free_mib"], 49_152);
    assert_eq!(v["hosts"][0]["alias"], "fake1");
    assert_eq!(v["hosts"][0]["hostname"], "fake-node");
    assert_eq!(v["hosts"][0]["gpus"][0]["free_mib"], 49_152);
    assert_eq!(v["hosts"][0]["gpus"][0]["headroom"], "idle");
    assert!(v["hosts"][0]["probe_ms"].as_u64().is_some());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn retries_a_pre_auth_refusal_until_the_host_answers() {
    let dir = workdir("retry");
    let (ssh, _log) = fake_ssh_flaky(&dir, 2);

    let out = run(&dir, &ssh, &["--once", "--json", "fake1"], None);
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let v = json(&out);
    assert_eq!(v["summary"]["hosts_online"], 1);
    assert_eq!(v["hosts"][0]["online"], true);
    let attempts = fs::read_to_string(dir.join("ssh.count")).unwrap();
    assert_eq!(attempts.trim(), "3", "two refusals, then the real probe");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn exhausted_retries_report_the_busy_gateway() {
    let dir = workdir("retry-exhausted");
    let (ssh, _log) = fake_ssh_flaky(&dir, 99);

    let out = run(&dir, &ssh, &["--once", "--json", "fake1"], None);
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let v = json(&out);
    assert_eq!(v["summary"]["hosts_online"], 0);
    assert_eq!(v["hosts"][0]["online"], false);
    let err = v["hosts"][0]["error"].as_str().unwrap_or("");
    assert!(err.contains("MaxStartups"), "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ssh_is_isolated_from_user_forwarding_and_masters() {
    let dir = workdir("ssh-args");
    let (ssh, log) = fake_ssh(&dir, 49_152);

    let out = run(&dir, &ssh, &["--once", "fake1"], None);
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let args = fs::read_to_string(log).unwrap();
    for needle in [
        "BatchMode=yes",
        "ClearAllForwardings=yes",
        "ForwardAgent=no",
        "RequestTTY=no",
        "ControlMaster=no",
        "ControlPath=none",
    ] {
        assert!(args.contains(needle), "missing {needle} in {args}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn check_uses_the_same_fit_predicate_and_exit_code() {
    let dir = workdir("check");
    let (ssh, _log) = fake_ssh(&dir, 49_152); // 48G free

    let fit = run(&dir, &ssh, &["--check", "--need=40G", "fake1"], None);
    assert_eq!(fit.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&fit.stdout).contains("fit  40G"));

    let no_fit = run(&dir, &ssh, &["--check", "--need=64G", "fake1"], None);
    assert_eq!(no_fit.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&no_fit.stdout).contains("no fit"));

    // A total that exceeds one card's free VRAM is still short.
    let short = run(&dir, &ssh, &["--check", "--total=80G", "fake1"], None);
    assert_eq!(short.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&short.stdout).contains("total 80G on 0 host"),
        "{}",
        String::from_utf8_lossy(&short.stdout)
    );

    let quiet = run(
        &dir,
        &ssh,
        &["--check", "--need=40G", "--quiet", "fake1"],
        None,
    );
    assert_eq!(quiet.status.code(), Some(0));
    assert!(quiet.stdout.is_empty());

    // Usage error: --check without a constraint.
    let bad = run(&dir, &ssh, &["--check", "fake1"], None);
    assert_eq!(bad.status.code(), Some(2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn filter_and_pin_work_through_the_cli() {
    let dir = workdir("filter-pin");
    let (ssh, _log) = fake_ssh(&dir, 49_152);
    let config = dir.join("ssh_config");
    fs::write(
        &config,
        "Host beta\n  HostName beta.example\nHost alpha\n  HostName alpha.example\n",
    )
    .unwrap();

    let filtered = run(&dir, &ssh, &["--once", "--filter=zzz", "fake1"], None);
    assert!(filtered.status.success());
    assert!(String::from_utf8_lossy(&filtered.stdout).contains("no host matches \"zzz\""));

    let pinned = run(&dir, &ssh, &["--json", "--pin=alpha"], Some(&config));
    assert!(pinned.status.success());
    let v = json(&pinned);
    assert_eq!(v["hosts"][0]["alias"], "alpha");
    assert_eq!(v["hosts"][1]["alias"], "beta");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn top_names_the_container_under_its_card() {
    let dir = workdir("top");
    let (ssh, _log) = fake_ssh(&dir, 49_152);

    // The all view shows the per-card owner by default.
    let out = run(&dir, &ssh, &["--once", "fake1"], None);
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("top 4.0G"), "{text}");
    assert!(text.contains("container train-a"), "{text}");
    assert!(text.contains("pid 123"), "{text}");

    let without = run(&dir, &ssh, &["--once", "--no-top", "fake1"], None);
    assert!(without.status.success());
    assert!(!String::from_utf8_lossy(&without.stdout).contains("container train-a"));

    let v = json(&run(&dir, &ssh, &["--json", "fake1"], None));
    assert_eq!(v["hosts"][0]["procs"][0]["gpu"], 0);
    assert_eq!(v["hosts"][0]["procs"][0]["container"], "train-a");

    let _ = fs::remove_dir_all(&dir);
}

/// A self-contained proxy fixture: LaunchAgent plists, a fake `launchctl`,
/// and a fake `ssh` that answers both the GPU probe and the proxy probe.
fn fake_net_fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let agents = dir.join("agents");
    fs::create_dir_all(&agents).unwrap();
    let plist = |host: &str, port: u16| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>com.example.remote_proxy.{host}</string>
<key>ProgramArguments</key><array>
<string>/tmp/ssh-{host}</string>
<string>-R</string><string>127.0.0.1:{port}:127.0.0.1:7897</string>
<string>{host}</string>
</array>
<key>StandardErrorPath</key><string>{dir}/com.example.remote_proxy.{host}.err.log</string>
</dict></plist>
"#,
            dir = dir.display()
        )
    };
    for (host, port) in [
        ("net-ok", 27894),
        ("net-bad", 27895),
        ("net-stopped", 27896),
    ] {
        fs::write(
            agents.join(format!("com.example.remote_proxy.{host}.plist")),
            plist(host, port),
        )
        .unwrap();
    }
    fs::write(
        dir.join("com.example.remote_proxy.net-stopped.err.log"),
        "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
         Error: remote port forwarding failed for listen port 27896\n\
         ** The server may need to be upgraded.\n",
    )
    .unwrap();

    let launchctl = dir.join("launchctl");
    fs::write(
        &launchctl,
        "#!/bin/sh\n\
         printf 'PID\\tStatus\\tLabel\\n\
         111\\t0\\tcom.example.remote_proxy.net-ok\\n\
         222\\t0\\tcom.example.remote_proxy.net-bad\\n\
         -\\t0\\tcom.example.remote_proxy.net-stopped\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();

    let ssh = dir.join("ssh");
    let log = dir.join("ssh.log");
    fs::write(
        &ssh,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
case "$*" in
  *RS_PROXY_ENV=*)
    alias=""
    for a in "$@"; do
      case "$a" in net-ok|net-bad|net-stopped|net-none) alias="$a" ;; esac
    done
    case "$alias" in
      net-ok)      printf 'E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n' ;;
      net-bad)     printf 'E\t1\t27895\nL\t27895\t127.0.0.1\nC\t27895\t000\t8.0\t28\n' ;;
      net-stopped) printf 'E\t1\t27896\nL\t27896\t127.0.0.1\nC\t27896\t204\t0.031\t0\n' ;;
      *)           printf 'E\t0\t-\nC\t-\t000\t0\t-1\n' ;;
    esac
    ;;
  *)
    printf 'H\tfake-node\tLinux 6.1\t8\t0.10\t0.20\t0.30\t100\n'
    printf 'G\t0\tNVIDIA A100-SXM4-80GB\t0\t40960\t81920\t40\t100\n'
    printf 'U\t0\tGPU-fake\n'
    ;;
esac
"#,
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();

    let display = dir.join("display-config");
    fs::write(&display, "proxy label com.example.remote_proxy\n").unwrap();
    (agents, launchctl, ssh, display)
}

#[test]
fn net_view_uses_proxy_usability_and_checks_installed_services_including_stopped() {
    let dir = workdir("net");
    let (agents, launchctl, ssh, display) = fake_net_fixture(&dir);
    let agents_s = agents.display().to_string();
    let launchctl_s = launchctl.display().to_string();
    let cfg_arg = format!("--config={}", display.display());
    let out = run_with_env(
        &dir,
        &ssh,
        &[
            "--once",
            "--width=140",
            &cfg_arg,
            "net",
            "net-ok",
            "net-bad",
            "net-stopped",
            "net-none",
        ],
        None,
        &[
            ("REMOTE_STATE_LAUNCH_AGENTS", &agents_s),
            ("REMOTE_STATE_LAUNCHCTL", &launchctl_s),
        ],
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    let title = text.lines().next().unwrap_or("");
    // net-stopped's LaunchAgent is stopped with a bind error, but its older
    // tunnel still makes proxy_on work, so it counts as ok, not stopped.
    assert!(title.contains("ok 2") && title.contains("fail 1"), "{text}");
    assert!(
        !title.contains("stopped 2") && title.contains("none 1"),
        "{text}"
    );
    assert!(
        text.contains("local running") && text.contains(" → ") && text.contains("remote env"),
        "{text}"
    );
    assert!(
        text.lines().filter(|l| l.contains("net-ok")).count() == 1,
        "host name should appear once as its heading:\n{text}"
    );
    assert!(text.contains("27894→127.0.0.1:7897"), "{text}");
    assert!(text.contains("ok 204 14ms"), "{text}");
    assert!(text.contains(":27894"), "{text}");
    assert!(text.contains("127.0.0.1:27894"), "{text}");
    assert!(text.contains("timeout"), "{text}");
    assert!(
        text.lines().any(|l| l.starts_with("▌ net-stopped")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.contains("proxy ✓")
            && l.contains("off local stopped")
            && l.contains("ok 204 31ms")),
        "{text}"
    );
    assert!(text.contains("net-none"), "{text}");
    assert!(
        text.contains("! last launch error: remote port forwarding failed for listen port 27896"),
        "{text}"
    );

    // Installed services, including a stopped one, get a remote check so an
    // existing tunnel can be observed; a host without a plist is not probed.
    let log = fs::read_to_string(dir.join("ssh.log")).unwrap();
    assert_eq!(log.lines().count(), 3, "proxy probes:\n{log}");
    assert!(
        log.contains("net-ok") && log.contains("net-bad") && log.contains("net-stopped"),
        "{log}"
    );
    assert!(!log.contains("net-none"), "{log}");
    assert!(log.contains("RS_PROXY_PORT='27896'"), "{log}");
    assert!(log.contains("ClearAllForwardings=yes"), "{log}");
    assert!(log.contains("RS_PROXY_ENV='.config/proxy.env'"), "{log}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn all_view_and_json_carry_proxy_state_without_verbose_details() {
    let dir = workdir("net-all");
    let (agents, launchctl, ssh, display) = fake_net_fixture(&dir);
    let agents_s = agents.display().to_string();
    let launchctl_s = launchctl.display().to_string();
    let cfg_arg = format!("--config={}", display.display());
    let extra = [
        ("REMOTE_STATE_LAUNCH_AGENTS", agents_s.as_str()),
        ("REMOTE_STATE_LAUNCHCTL", launchctl_s.as_str()),
    ];

    let out = run_with_env(
        &dir,
        &ssh,
        &[
            "--once",
            "--width=150",
            &cfg_arg,
            "net-ok",
            "net-bad",
            "net-none",
        ],
        None,
        &extra,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("proxy ✓"), "{text}");
    assert!(text.contains("proxy ✗"), "{text}");
    assert!(text.contains("proxy –"), "{text}");
    assert!(
        !text.contains("204") && !text.contains("27894"),
        "compact heading must not repeat net-view diagnostics:\n{text}"
    );

    let out = run_with_env(
        &dir,
        &ssh,
        &["--json", &cfg_arg, "net", "net-ok", "net-bad", "net-none"],
        None,
        &extra,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let v = json(&out);
    assert_eq!(v["hosts"][0]["proxy"]["health"], "ok");
    assert_eq!(v["hosts"][0]["proxy"]["service"]["pid"], 111);
    assert_eq!(v["hosts"][0]["proxy"]["env"]["present"], true);
    assert_eq!(v["hosts"][0]["proxy"]["reach"]["state"], "ok");
    assert_eq!(v["hosts"][0]["proxy"]["reach"]["http_code"], 204);
    assert_eq!(v["hosts"][1]["proxy"]["health"], "fail");
    assert_eq!(v["hosts"][1]["proxy"]["reach"]["state"], "timeout");
    assert_eq!(v["hosts"][2]["proxy"]["health"], "missing");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn display_config_pins_hosts_and_labels_paths() {
    let dir = workdir("display-config");
    let (ssh, _log) = fake_ssh(&dir, 49_152);
    let ssh_config = dir.join("ssh_config");
    fs::write(
        &ssh_config,
        "Host beta\n  HostName beta.example\nHost alpha\n  HostName alpha.example\n",
    )
    .unwrap();
    let display = dir.join("display-config");
    fs::write(&display, "pin alpha\nlayout alpha A100 projects=/data\n").unwrap();

    let out = run(
        &dir,
        &ssh,
        &[
            "--once",
            "--width=200",
            &format!("--config={}", display.display()),
        ],
        Some(&ssh_config),
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    let alpha = text.find("alpha").expect("alpha in output");
    let beta = text.find("beta").expect("beta in output");
    assert!(alpha < beta, "config pin should put alpha first:\n{text}");
    assert!(text.contains("paths  A100"), "{text}");
    assert!(text.contains("projects /data"), "{text}");

    // An explicit --pin wins over the file.
    let overridden = run(
        &dir,
        &ssh,
        &[
            "--json",
            "--pin=beta",
            &format!("--config={}", display.display()),
        ],
        Some(&ssh_config),
    );
    assert!(overridden.status.success());
    let v = json(&overridden);
    assert_eq!(v["hosts"][0]["alias"], "beta");

    let _ = fs::remove_dir_all(&dir);
}

/// Multi-channel fixture: proxy and Magpie services coexist, the combined
/// read-only probe answers both channels in one SSH session, and two local
/// mock gateways give deterministic gateway checks.
fn fake_multi_channel_fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    let proxy_gateway = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = proxy_gateway.local_addr().unwrap().port();
    std::thread::spawn(move || for _stream in proxy_gateway.incoming().flatten() {});
    let magpie_gateway = TcpListener::bind("127.0.0.1:0").unwrap();
    let magpie_port = magpie_gateway.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for mut stream in magpie_gateway.incoming().flatten() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = r#"{"name":"magpie","version":"0.1.6776"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let agents = dir.join("agents");
    fs::create_dir_all(&agents).unwrap();
    let plist = |label: &str, wrapper: &str, host: &str, port: u16, upstream_port: u16| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array>
<string>{wrapper}</string>
<string>-R</string><string>127.0.0.1:{port}:127.0.0.1:{upstream_port}</string>
<string>{host}</string>
</array>
<key>StandardErrorPath</key><string>{dir}/{label}.err.log</string>
</dict></plist>
"#,
            label = label,
            wrapper = wrapper,
            host = host,
            port = port,
            upstream_port = upstream_port,
            dir = dir.display()
        )
    };
    fs::write(
        agents.join("com.example.remote_proxy.net-ok.plist"),
        plist(
            "com.example.remote_proxy.net-ok",
            "/tmp/ssh-net-ok",
            "net-ok",
            27894,
            proxy_port,
        ),
    )
    .unwrap();
    fs::write(
        agents.join("com.example.remote_proxy.mag-ok.plist"),
        plist(
            "com.example.remote_proxy.mag-ok",
            "/tmp/ssh-mag-ok",
            "mag-ok",
            27894,
            proxy_port,
        ),
    )
    .unwrap();
    fs::write(
        agents.join("com.example.remote_magpie.mag-ok.plist"),
        plist(
            "com.example.remote_magpie.mag-ok",
            "/tmp/ssh-magpie-mag-ok",
            "mag-ok",
            34250,
            magpie_port,
        ),
    )
    .unwrap();
    fs::write(
        agents.join("com.example.remote_magpie.mag-warn.plist"),
        plist(
            "com.example.remote_magpie.mag-warn",
            "/tmp/ssh-magpie-mag-warn",
            "mag-warn",
            34250,
            magpie_port,
        ),
    )
    .unwrap();

    let launchctl = dir.join("launchctl");
    fs::write(
        &launchctl,
        "#!/bin/sh\n\
         printf 'PID\\tStatus\\tLabel\\n\
         111\\t0\\tcom.example.remote_proxy.net-ok\\n\
         222\\t0\\tcom.example.remote_proxy.mag-ok\\n\
         333\\t0\\tcom.example.remote_magpie.mag-ok\\n\
         334\\t0\\tcom.example.remote_magpie.mag-warn\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();

    let ssh = dir.join("ssh");
    let log = dir.join("ssh.log");
    fs::write(
        &ssh,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
case "$*" in
  *RS_PROXY_ENV=*)
    alias=""
    for a in "$@"; do
      case "$a" in net-ok|mag-ok|mag-warn|mag-none) alias="$a" ;; esac
    done
    case "$alias" in
      net-ok|mag-ok) printf 'E\t1\t27894\nL\t27894\t127.0.0.1\nC\t27894\t204\t0.014\t0\n' ;;
      *)             printf 'E\t0\t-\nC\t-\t000\t0\t-1\n' ;;
    esac
    case "$alias" in
      mag-ok)   printf 'GL\t34250\t127.0.0.1\nGC\t34250\t200\t0.012\t0\t1\nGB\t1\nGM\t1\t0.1.6776\nGP\tpoints\t127.0.0.1:34250\n' ;;
      mag-warn) printf 'GL\t34250\t0.0.0.0\nGC\t34250\t200\t0.020\t0\t1\nGB\t1\nGM\t0\t-\nGP\tmissing\t-\n' ;;
      *)        printf 'GB\t0\nGM\t0\t-\nGP\tunknown\t-\n' ;;
    esac
    ;;
  *)
    printf 'H\tfake-node\tLinux 6.1\t8\t0.10\t0.20\t0.30\t100\n'
    printf 'G\t0\tNVIDIA A100-SXM4-80GB\t0\t40960\t81920\t40\t100\n'
    printf 'U\t0\tGPU-fake\n'
    ;;
esac
"#,
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();

    let display = dir.join("display-config");
    fs::write(
        &display,
        format!(
            "proxy label com.example.remote_proxy\n\
             proxy upstream 127.0.0.1:{proxy_port}\n\
             magpie label com.example.remote_magpie\n\
             magpie upstream 127.0.0.1:{magpie_port}\n"
        ),
    )
    .unwrap();
    (agents, launchctl, ssh, display)
}

#[test]
fn net_view_shows_both_channels_with_magpie_readiness_and_local_gateways() {
    let dir = workdir("net-magpie");
    let (agents, launchctl, ssh, display) = fake_multi_channel_fixture(&dir);
    let agents_s = agents.display().to_string();
    let launchctl_s = launchctl.display().to_string();
    let cfg_arg = format!("--config={}", display.display());
    let extra = [
        ("REMOTE_STATE_LAUNCH_AGENTS", agents_s.as_str()),
        ("REMOTE_STATE_LAUNCHCTL", launchctl_s.as_str()),
    ];

    let out = run_with_env(
        &dir,
        &ssh,
        &[
            "--once",
            "--width=150",
            &cfg_arg,
            "net",
            "net-ok",
            "mag-ok",
            "mag-warn",
            "mag-none",
        ],
        None,
        &extra,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    let title = text.lines().next().unwrap_or("");
    assert!(
        title.contains("proxy ok 2") && title.contains("none 2"),
        "{title}"
    );
    assert!(
        title.contains("magpie ok 1") && title.contains("warn 1") && title.contains("none 2"),
        "{title}"
    );

    // Local gateway line: proxy TCP is reachable, Magpie /api/hello returns
    // its identity and version.
    let gateway_line = text
        .lines()
        .find(|l| l.trim_start().starts_with("local"))
        .unwrap_or("");
    assert!(gateway_line.contains("proxy 127.0.0.1:"), "{gateway_line}");
    assert!(gateway_line.contains("✓"), "{gateway_line}");
    assert!(gateway_line.contains("magpie 127.0.0.1:"), "{gateway_line}");
    assert!(gateway_line.contains("0.1.6776"), "{gateway_line}");

    // Each host appears once as a heading, with two channel cards below it:
    // proxy first, then magpie, with prominent channel names.
    assert!(
        text.contains("local running") && text.contains(" → ") && text.contains("remote env"),
        "{text}"
    );
    for alias in ["net-ok", "mag-ok", "mag-warn", "mag-none"] {
        assert!(
            text.lines().any(|l| l.starts_with(&format!("▌ {alias}"))),
            "{text}"
        );
        assert_eq!(
            text.lines().filter(|l| l.contains(alias)).count(),
            1,
            "{alias} should appear once as its heading:\n{text}"
        );
    }
    assert!(
        text.lines()
            .any(|l| l.contains("proxy ✓") && l.contains("ok 204 14ms")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.contains("magpie ✓")
            && l.contains("34250→127.0.0.1:")
            && l.contains("0.1.6776")
            && l.contains("127.0.0.1:34250")
            && l.contains("ok 200 12ms")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.contains("magpie !")
            && l.contains("stopped")
            && l.contains("0.0.0.0:34250")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.contains("magpie –") && l.contains("off local stopped")),
        "{text}"
    );
    assert!(text.contains("remote magpie is not running"), "{text}");
    assert!(
        text.contains("remote provider 'mac' is not configured"),
        "{text}"
    );
    assert!(
        text.contains("! listener exposed on 0.0.0.0:34250"),
        "{text}"
    );

    // One combined probe per host with an installed service; none for mag-none.
    let log = fs::read_to_string(dir.join("ssh.log")).unwrap();
    assert_eq!(log.lines().count(), 3, "combined probes:\n{log}");
    assert!(!log.contains("mag-none"), "{log}");
    assert!(log.contains("ClearAllForwardings=yes"), "{log}");
    assert!(log.contains("RS_MAGPIE_PORT='34250'"), "{log}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn all_view_badges_and_json_carry_both_independent_channels() {
    let dir = workdir("all-magpie");
    let (agents, launchctl, ssh, display) = fake_multi_channel_fixture(&dir);
    let agents_s = agents.display().to_string();
    let launchctl_s = launchctl.display().to_string();
    let cfg_arg = format!("--config={}", display.display());
    let extra = [
        ("REMOTE_STATE_LAUNCH_AGENTS", agents_s.as_str()),
        ("REMOTE_STATE_LAUNCHCTL", launchctl_s.as_str()),
    ];

    let out = run_with_env(
        &dir,
        &ssh,
        &[
            "--once",
            "--width=150",
            &cfg_arg,
            "net-ok",
            "mag-ok",
            "mag-warn",
            "mag-none",
        ],
        None,
        &extra,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    let heading = |alias: &str| -> String {
        text.lines()
            .find(|l| l.contains(alias) && l.contains("proxy"))
            .unwrap_or_default()
            .to_string()
    };
    let ok_line = heading("mag-ok");
    assert!(ok_line.contains("proxy ✓"), "{ok_line}");
    assert!(ok_line.contains("magpie ✓"), "{ok_line}");
    let warn_line = heading("mag-warn");
    assert!(warn_line.contains("proxy –"), "{warn_line}");
    assert!(warn_line.contains("magpie !"), "{warn_line}");
    let none_line = heading("mag-none");
    assert!(none_line.contains("proxy –"), "{none_line}");
    assert!(none_line.contains("magpie –"), "{none_line}");
    // Compact headings must not leak net-view diagnostics.
    assert!(
        !text.contains("0.1.6776") && !text.contains("34250"),
        "all view should only show glyphs:\n{text}"
    );

    let out = run_with_env(
        &dir,
        &ssh,
        &[
            "--json", &cfg_arg, "net", "net-ok", "mag-ok", "mag-warn", "mag-none",
        ],
        None,
        &extra,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let v = json(&out);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["local"]["checked"], true);
    assert_eq!(v["local"]["proxy"]["reachable"], true);
    assert_eq!(v["local"]["magpie"]["reachable"], true);
    assert_eq!(v["local"]["magpie"]["version"], "0.1.6776");

    // Existing proxy schema is preserved alongside the new channel.
    assert_eq!(v["hosts"][0]["proxy"]["health"], "ok");
    assert_eq!(v["hosts"][1]["proxy"]["health"], "ok");
    assert_eq!(v["hosts"][2]["proxy"]["health"], "missing");

    assert_eq!(v["hosts"][1]["magpie"]["health"], "ok");
    assert_eq!(v["hosts"][1]["magpie"]["tunnel_port"], 34250);
    assert_eq!(v["hosts"][1]["magpie"]["service"]["running"], true);
    assert_eq!(v["hosts"][1]["magpie"]["reach"]["state"], "ok");
    assert_eq!(v["hosts"][1]["magpie"]["remote"]["installed"], true);
    assert_eq!(v["hosts"][1]["magpie"]["remote"]["running"], true);
    assert_eq!(v["hosts"][1]["magpie"]["remote"]["version"], "0.1.6776");
    assert_eq!(v["hosts"][1]["magpie"]["remote"]["provider"], "points");
    assert_eq!(
        v["hosts"][1]["magpie"]["warnings"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    assert_eq!(v["hosts"][2]["magpie"]["health"], "warn");
    assert_eq!(v["hosts"][2]["magpie"]["remote"]["running"], false);
    assert_eq!(v["hosts"][2]["magpie"]["remote"]["provider"], "missing");
    let warnings = v["hosts"][2]["magpie"]["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("listener exposed")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("not running")),
        "{warnings:?}"
    );
    assert_eq!(v["hosts"][3]["magpie"]["health"], "missing");

    let _ = fs::remove_dir_all(&dir);
}

/// Fake ssh for the read-only agent probe: logs args, counts calls and emits a
/// combined Magpie + agent record stream.
fn fake_ssh_agent(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let log = dir.join("ssh.log");
    let script = dir.join("ssh");
    let body = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
printf 'GL\t34250\t127.0.0.1\n'
printf 'GC\t34250\t200\t0.012\t0\t1\n'
printf 'GB\t1\n'
printf 'GM\t1\t0.1.6896\n'
printf 'GP\tpoints\t127.0.0.1:34250\n'
printf 'AX\t/home/tester/.local/bin/magpie\n'
printf 'AR\tserve\n'
printf 'AL\t  Claude Code   mac/auto/demo-fast[1m]  ·  ~/.claude/settings.json\n'
printf 'AL\t  Codex   demo-current  ·  ~/.codex/config.toml\n'
printf 'AL\t  Antigravity CLI   —  ·  ~/.gemini/antigravity-cli/settings.json\n'
printf 'AL\t  Pi   CLI not found   ~/.pi/agent/settings.json\n'
printf 'AM\tclaude\t0\tClaude Code model mac/auto/demo-fast[1m]\n'
printf 'AM\tpi\t0\tPi model default\n'
printf 'AM\tcodex\t0\tCodex model demo-current\n'
printf 'AM\tagy\t0\tAntigravity CLI model default\n'
printf 'PX\t0\tRemote magpie  mac\n'
printf 'PV\t  chat       http://127.0.0.1:34250/v1\n'
printf 'PV\t  key        sk-…abcd\n'
printf 'PV\t  models     2 exposed · fetched 2m ago\n'
printf 'PV\t             mac/auto/demo-fast[1m]  DeepSeek\n'
printf 'PV\t             mac/group/demo  demo\n'
printf 'AD\t1\tactive\t7897\t1\n'
printf 'AI\tno\n'
"#,
        log = log.display()
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

#[test]
fn agent_view_once_shows_board_and_keeps_probe_isolated() {
    let dir = workdir("agent-once");
    let (ssh, log) = fake_ssh_agent(&dir);
    let out = run(
        &dir,
        &ssh,
        &["--once", "--width=170", "agent", "lab-a"],
        None,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.matches("lab-a").count(), 1, "{text}");
    // One-shot agent output is the fleet matrix.
    for col in [
        "HOST", "MAGPIE", "LINK", "GATEWAY", "AGENTS", "WARN", "CHECKED",
    ] {
        assert!(text.contains(col), "missing {col}:\n{text}");
    }
    assert!(text.contains("✓ run"), "{text}");
    assert!(text.contains("✓ ok"), "{text}");
    assert!(text.contains("✓ ready"), "{text}");
    assert!(text.contains("3/4"), "{text}");
    assert!(
        !text.contains("sk-"),
        "key material must never be printed:\n{text}"
    );
    assert!(text.contains("legend"), "{text}");

    let calls = fs::read_to_string(&log).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
    assert!(calls.contains("BatchMode=yes"), "{calls}");
    assert!(calls.contains("ClearAllForwardings=yes"), "{calls}");
    assert!(calls.contains("ForwardAgent=no"), "{calls}");
    assert!(calls.contains("ForwardX11=no"), "{calls}");
    assert!(calls.contains("RequestTTY=no"), "{calls}");
    assert!(calls.contains("KbdInteractiveAuthentication=no"), "{calls}");
    assert!(calls.contains("ControlMaster=no"), "{calls}");
    assert!(calls.contains("ControlPath=none"), "{calls}");
    assert!(calls.contains("RS_MAGPIE_PORT='34250'"), "{calls}");
    assert!(calls.contains("RS_MAGPIE_UPSTREAM_PORT='3425'"), "{calls}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn agent_view_once_handles_no_magpie_and_ssh_failure() {
    let dir = workdir("agent-none");
    let log = dir.join("ssh.log");
    let script = dir.join("ssh");
    let body = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
printf 'GB\t0\nGM\t0\t-\nGP\tunknown\t-\nAX\t-\nAR\t-\nAD\t0\tnone\t-\t0\nAI\t-\n'
"#,
        log = log.display()
    );
    fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = run(
        &dir,
        &script,
        &["--once", "--width=170", "agent", "plain-a"],
        None,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("plain-a"), "{text}");
    assert!(text.contains("– none"), "{text}");
    assert!(text.contains("0/4"), "{text}");
    // Missing provider is not flagged for a host without Magpie installed.
    assert!(!text.contains("provider 'mac'"), "{text}");

    // SSH failure becomes one red ssh line, not a fake "not installed" board.
    let fail = dir.join("ssh-fail");
    fs::write(
        &fail,
        "#!/bin/sh\ncat >/dev/null\necho 'ssh: connect timed out' >&2\nexit 255\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fail, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = run(
        &dir,
        &fail,
        &["--once", "--width=170", "agent", "dead-a"],
        None,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("ssh:"), "{text}");
    assert!(text.contains("✗ ssh"), "{text}");
    assert!(!text.contains("magpie – not installed"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn agent_view_json_carries_read_only_state_and_never_key_secrets() {
    let dir = workdir("agent-json");
    let (ssh, _log) = fake_ssh_agent(&dir);
    let out = run(&dir, &ssh, &["--json", "agent", "lab-a"], None);
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let v = json(&out);
    let h = &v["hosts"][0];
    assert_eq!(h["alias"], "lab-a");
    let a = &h["agent"];
    assert_eq!(a["magpie"]["installed"], true);
    assert_eq!(a["magpie"]["running"], true);
    assert_eq!(a["magpie"]["version"], "0.1.6896");
    assert_eq!(a["magpie"]["role"], "serve");
    assert_eq!(a["daemon"]["active"], true);
    assert_eq!(a["daemon"]["proxy_port"], 7897);
    assert_eq!(a["daemon"]["linger"], false);
    assert_eq!(a["provider"]["state"], "points");
    assert_eq!(a["provider"]["root"], "http://127.0.0.1:34250");
    assert_eq!(a["provider"]["key_set"], true);
    assert_eq!(a["provider"]["models"].as_array().unwrap().len(), 2);
    assert_eq!(a["agents"].as_array().unwrap().len(), 4);
    let ids: Vec<&str> = a["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["claude", "pi", "codex", "agy"]);
    assert_eq!(a["agents"][0]["current_model"], "mac/auto/demo-fast[1m]");
    assert_eq!(a["agents"][1]["detected"], false);
    assert_eq!(a["agents"][1]["cli_missing"], true);
    assert_eq!(a["agents"][3]["name"], "agy");
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        !raw.contains("sk-…abcd"),
        "masked key should not be serialized: {raw}"
    );
    // Other views keep agent null (no extra probe is run for them).
    let out = run(&dir, &ssh, &["--json", "net", "lab-a"], None);
    let v2 = json(&out);
    assert!(v2["hosts"][0]["agent"].is_null());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn agent_state_symlink_alias_works_end_to_end() {
    use std::os::unix::fs::symlink;
    let dir = workdir("agent-alias");
    let (ssh, _log) = fake_ssh_agent(&dir);
    let alias = dir.join("agent-state");
    symlink(env!("CARGO_BIN_EXE_remote-state"), &alias).unwrap();
    let mut cmd = Command::new(&alias);
    cmd.args(["--once", "--width=160", "lab-a"])
        .env("REMOTE_STATE_SSH", &ssh)
        .env("REMOTE_STATE_SSH_CONFIG", dir.join("missing-config"))
        .env("REMOTE_STATE_ROLES", dir.join("missing-roles"))
        .env("REMOTE_STATE_CONFIG", dir.join("missing-display-config"))
        .env(
            "REMOTE_STATE_LAUNCH_AGENTS",
            dir.join("missing-launch-agents"),
        )
        .env("REMOTE_STATE_LAUNCHCTL", dir.join("missing-launchctl"))
        .env("NO_COLOR", "1");
    let out = cmd.output().expect("run agent-state");
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("agent-state"), "{text}");
    assert!(text.contains("✓ run"), "{text}");
    assert!(text.contains("✓ ready"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}

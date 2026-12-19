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

/// A fake ssh whose backend answers two future windows: the first is full and
/// the second has 80G bookable on GPU0 (which needs no reservation).
fn fake_ssh_hpc(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let log = dir.join("ssh.log");
    let script = dir.join("ssh");
    let body = r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
cat >/dev/null
printf 'H\tfake-node\tLinux 6.1\t8\t0.10\t0.20\t0.30\t100\n'
printf 'G\t0\tNVIDIA A100-SXM4-80GB\t0\t71680\t81920\t40\t100\n'
printf 'G\t1\tNVIDIA A100-SXM4-80GB\t0\t81920\t81920\t40\t100\n'
printf 'R\tinfo\t{"user":"alice","reservation_required_gpus":[1],"no_reservation_needed_gpus":[0],"max_gpus_without_auth":2,"min_reservation_memory":{"gpus":[1],"min_gb":40},"gpus":[]}\n'
printf 'R\tavail\t{"start_time":"2026-01-01T20:30:00+08:00","end_time":"2026-01-02T00:30:00+08:00","gpus":[{"index":0,"capacity_gb":80,"available_gb":10,"needs_reservation":false},{"index":1,"capacity_gb":80,"available_gb":0,"needs_reservation":true}]}\n'
printf 'R\tavail\t{"start_time":"2026-01-01T22:30:00+08:00","end_time":"2026-01-02T02:30:00+08:00","gpus":[{"index":0,"capacity_gb":80,"available_gb":80,"needs_reservation":false},{"index":1,"capacity_gb":80,"available_gb":0,"needs_reservation":true}]}\n'
"#
    .replace("{log}", &log.display().to_string());
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn run(dir: &Path, ssh: &Path, args: &[&str], config: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_remote-state"));
    cmd.args(args)
        .env("REMOTE_STATE_SSH", ssh)
        .env(
            "REMOTE_STATE_SSH_CONFIG",
            config.unwrap_or(&dir.join("missing-config")),
        )
        .env("REMOTE_STATE_ROLES", dir.join("missing-roles"))
        .env("REMOTE_STATE_CONFIG", dir.join("missing-display-config"))
        .env("NO_COLOR", "1");
    cmd.output().expect("run remote-state")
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
    assert!(String::from_utf8_lossy(&short.stdout).contains("best pool 48G"));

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

#[test]
fn when_view_finds_the_first_bookable_window() {
    let dir = workdir("when");
    let ssh = fake_ssh_hpc(&dir);
    let display = dir.join("display-config");
    fs::write(&display, "reservation fake1 hpc\n").unwrap();
    let cfg_arg = format!("--config={}", display.display());

    let out = run(
        &dir,
        &ssh,
        &[
            "--once",
            "when",
            "--need=40G",
            "--from=+30m",
            "--step=2h",
            "--duration=4h",
            "--horizon=8h",
            &cfg_arg,
            "fake1",
        ],
        None,
    );
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("when  2 windows"), "{text}");
    assert!(text.contains("earliest  +2h30m"), "{text}");
    assert!(text.contains("fits GPU0"), "{text}");
    assert!(
        text.contains("no reservation needed: run directly on GPU0"),
        "{text}"
    );
    // The first window explains that 10G is simply too small.
    assert!(text.contains("best GPU0 10G < 40G"), "{text}");

    let v = json(&run(&dir, &ssh, &["--json", &cfg_arg, "fake1"], None));
    let windows = v["hosts"][0]["reservation"]["windows"]
        .as_array()
        .expect("windows array");
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["gpus"][0]["available_gb"], 10);
    assert_eq!(windows[1]["gpus"][0]["available_gb"], 80);
    assert_eq!(windows[1]["gpus"][1]["needs_reservation"], true);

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

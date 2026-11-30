use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::{Child, Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const HR: &str = env!("CARGO_BIN_EXE_hr");
const REPO: &str = env!("CARGO_MANIFEST_DIR");

struct Instance {
    root: PathBuf,
    name: String,
    daemon: Option<Child>,
}

impl Instance {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "cli{}x{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let root = std::env::temp_dir().join(&name);
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("config")).unwrap();
        fs::write(
            root.join("config/config.toml"),
            "default_job_gib = 0.05\ndesktop_reserve_gib = 0.05\n",
        )
        .unwrap();
        Self {
            root,
            name,
            daemon: None,
        }
    }

    fn environment(&self) -> [(&str, PathBuf); 6] {
        [
            ("HOME", self.root.clone()),
            ("XDG_RUNTIME_DIR", self.root.clone()),
            ("HEADROOM_INSTANCE", self.name.clone().into()),
            ("HEADROOM_STATE_DIR", self.root.join("state")),
            ("HEADROOM_CONFIG_DIR", self.root.join("config")),
            ("HEADROOM_RUNTIME_DIR", self.root.join("run")),
        ]
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(HR);
        cmd.envs(self.environment());
        cmd
    }

    fn start(&mut self) {
        self.daemon = Some(self.command().arg("_daemon").spawn().unwrap());
        eventually(|| self.root.join("run/sock").exists());
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn submit(&self) -> String {
        success(self.run(&["--", "/bin/true"])).trim().into()
    }

    fn wait(&self, id: &str, timeout: &str) -> Output {
        self.run(&["wait", id, "--timeout", timeout])
    }

    fn watcher(&self) -> String {
        format!("{}-watch.service", self.name)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
            let units = [
                self.watcher(),
                format!("hr{}-job-*.service", self.name),
                format!("background-headroom{}.slice", self.name),
            ];
            for action in ["stop", "reset-failed"] {
                let _ = Command::new("systemctl")
                    .args(["--user", action])
                    .args(&units)
                    .output();
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn hold_blocks_until_resume() {
    let mut instance = Instance::new();
    success(instance.run(&["hold"]));
    instance.start();
    let id = instance.submit();
    eventually(|| success(instance.run(&["status", &id])).contains("manually held"));
    assert_eq!(instance.wait(&id, "0.2").status.code(), Some(124));
    success(instance.run(&["resume"]));
    success(instance.wait(&id, "10"));
}

#[test]
fn foreground_blocks_admission_and_returns_command_status() {
    let mut instance = Instance::new();
    instance.start();
    let mut foreground = instance.command().current_dir(&instance.root).args([
        "foreground", "--", "/bin/sh", "-c",
        "touch ready; for i in $(seq 100); do test ! -f release || exit 19; sleep .1; done; exit 90",
    ]).spawn().unwrap();
    eventually(|| instance.root.join("ready").exists());
    let id = instance.submit();
    eventually(|| {
        success(instance.run(&["status", &id])).contains("waiting for foreground tasks to exit")
    });
    assert_eq!(instance.wait(&id, "0.2").status.code(), Some(124));
    fs::write(instance.root.join("release"), "").unwrap();
    assert_eq!(foreground.wait().unwrap().code(), Some(19));
    success(instance.wait(&id, "10"));
}

#[test]
fn user_pid_reservation_appears_and_clears() {
    let mut instance = Instance::new();
    instance.start();
    let pid = std::process::id().to_string();
    assert!(
        success(instance.run(&["user", "--pid", &pid])).contains(&format!("Tracking PID {pid}"))
    );
    let mut watcher = Command::new("systemd-run");
    watcher.args([
        "--user",
        "--quiet",
        "--slice=background.slice",
        "--unit",
        &instance.watcher(),
    ]);
    for (name, value) in instance.environment() {
        watcher.arg(format!("--setenv={name}={}", value.display()));
    }
    success(watcher.args([HR, "_watch"]).output().unwrap());
    eventually(|| {
        success(instance.run(&["status"]))
            .lines()
            .any(|line| line.starts_with("User process:") && line.contains(&pid))
    });
    assert_eq!(
        success(instance.run(&["user", "off"])),
        "Cleared user reservations.\n"
    );
    let status = success(instance.run(&["status"]));
    assert!(!status.contains("User process:") && !status.contains("User reservation:"));
}

#[test]
fn shims_links_and_removes_programs() {
    let instance = Instance::new();
    let heavy = instance.root.join("config/heavy.toml");
    fs::write(&heavy, "[[command]]\nmatch = [\"fakeprog\"]\n").unwrap();
    let link = instance.root.join(".local/bin/fakeprog");
    assert_eq!(
        success(instance.run(&["shims"])),
        format!("linked shim {}\n", link.display())
    );
    assert_eq!(
        fs::read_link(&link).unwrap(),
        PathBuf::from(REPO).join("shims/headroom-shim")
    );
    fs::write(heavy, "").unwrap();
    assert_eq!(
        success(instance.run(&["shims"])),
        format!("removed shim {}\n", link.display())
    );
    assert!(!link.is_symlink());
}

#[test]
fn shell_shim_passes_through_outside_agents_and_inside_jobs() {
    let instance = Instance::new();
    let shims = instance.root.join("shims");
    let real = instance.root.join("real");
    fs::create_dir(&shims).unwrap();
    fs::create_dir(&real).unwrap();
    let program = real.join("fakeprog");
    fs::write(&program, "#!/bin/sh\nprintf 'real <%s>\\n' \"$@\"\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(
        PathBuf::from(REPO).join("shims/headroom-shim"),
        shims.join("fakeprog"),
    )
    .unwrap();
    for (agent, active, backend) in [
        (false, false, "rust"),
        (true, true, "rust"),
        (true, false, "python"),
        (true, false, "rust"),
    ] {
        let output = Command::new(shims.join("fakeprog"))
            .env_clear()
            .envs(instance.environment())
            .env(
                "PATH",
                format!("{}:{}:/usr/bin:/bin", shims.display(), real.display()),
            )
            .env("CLAUDECODE", if agent { "1" } else { "" })
            .env("HEADROOM_ACTIVE", if active { "1" } else { "" })
            .env("HEADROOM_BACKEND", backend)
            .env("HEADROOM_RUST_BIN", HR)
            .arg("a b")
            .output()
            .unwrap();
        assert_eq!(success(output), "real <a b>\n");
    }
}

#[test]
fn live_status_renders_and_restores_terminal_on_sigint() {
    let mut instance = Instance::new();
    instance.start();
    let script = r#"
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 100, 0, 0))
child = subprocess.Popen([sys.argv[1], 'status', '--live', '--all'], stdout=slave)
os.close(slave)
frame = b''
try:
    deadline = time.monotonic() + 10
    while b'Ctrl-C to exit' not in frame:
        remaining = deadline - time.monotonic()
        assert remaining > 0 and select.select([master], [], [], remaining)[0], frame
        frame += os.read(master, 4096)
    child.send_signal(signal.SIGINT)
    assert child.wait(timeout=5) == 0
    while select.select([master], [], [], 0)[0]:
        try:
            chunk = os.read(master, 4096)
        except OSError as error:
            if error.errno == errno.EIO:
                break
            raise
        if not chunk:
            break
        frame += chunk
    assert b'\033[?1049h' in frame and b'\033[?1049l' in frame, frame
finally:
    if child.poll() is None:
        child.kill()
        child.wait()
    os.close(master)
"#;
    success(
        Command::new("python3")
            .envs(instance.environment())
            .env("TERM", "xterm")
            .args(["-c", script, HR])
            .output()
            .unwrap(),
    );
}

#[test]
fn help_and_usage_match_python() {
    let instance = Instance::new();
    for args in [
        &[][..],
        &["-h"],
        &["--help"],
        &["status", "--all", "1"],
        &["wait", "--timeout"],
        &["wait", "--timeout", "0", "1"],
        &["cancel", "invalid"],
        &["log"],
        &["foreground", "--"],
        &["user", "--pid"],
        &["history", "-h"],
        &["history", "--bad"],
        &["timeline", "--bad"],
        &["run", "--memory", "0", "--", "true"],
        &["--bogus", "--", "true"],
    ] {
        let expected = Command::new("python3")
            .arg(format!("{REPO}/headroom"))
            .envs(instance.environment())
            .args(args)
            .output()
            .unwrap();
        let actual = instance.run(args);
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?}: {actual:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            // The Rust help drops Pueue from "print a job ID"; otherwise output is identical.
            String::from_utf8_lossy(&expected.stdout).replace("a Pueue job ID", "a job ID"),
            "{args:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&actual.stderr),
            String::from_utf8_lossy(&expected.stderr).replace("a Pueue job ID", "a job ID"),
            "{args:?}"
        );
    }
}

#[test]
fn legacy_import_is_repeatable_and_visible_through_history() {
    let instance = Instance::new();
    let history = instance.root.join("state/history");
    fs::create_dir_all(&history).unwrap();
    fs::write(
        history.join("sample.json"),
        r#"{"token":"legacy-record","quiet":true,"command":["echo"]}"#,
    )
    .unwrap();
    for _ in 0..2 {
        success(instance.run(&["_import-legacy"]));
    }
    let records: serde_json::Value =
        serde_json::from_str(&success(instance.run(&["history", "--quiet", "--json"]))).unwrap();
    let records = records.as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["token"], "legacy-record");
}

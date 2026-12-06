use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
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
        self.command_at(Path::new(HR))
    }

    fn command_at(&self, binary: &Path) -> Command {
        let mut cmd = Command::new(binary);
        cmd.envs(self.environment());
        cmd
    }

    fn start(&mut self) {
        self.start_at(Path::new(HR));
    }

    fn start_at(&mut self, binary: &Path) {
        self.start_daemon(self.command_at(binary));
    }

    fn start_daemon(&mut self, mut command: Command) {
        self.daemon = Some(command.arg("_daemon").spawn().unwrap());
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

    fn start_watcher(&self) {
        let mut watcher = Command::new("systemd-run");
        watcher.args([
            "--user",
            "--quiet",
            "--slice=background.slice",
            "--unit",
            &self.watcher(),
        ]);
        for (name, value) in self.environment() {
            watcher.arg(format!("--setenv={name}={}", value.display()));
        }
        success(watcher.args([HR, "_watch"]).output().unwrap());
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
fn timed_user_reservation_limits_admission_and_throttles_running_jobs() {
    let mut allowed = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
    let result = unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut allowed) };
    assert_eq!(result, 0);
    let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
        .take(2)
        .map(|cpu| cpu.to_string())
        .collect();
    if cpus.len() < 2 {
        return;
    }

    let mut instance = Instance::new();
    let config = instance.root.join("config/config.toml");
    let contents = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        format!("{contents}outside_cpu_tolerance = 100000\nuser_handoff_memory_gib = 100000\n"),
    )
    .unwrap();
    let mut daemon = Command::new("taskset");
    daemon
        .args(["--cpu-list", &cpus.join(","), HR])
        .envs(instance.environment());
    instance.start_daemon(daemon);
    let running = success(instance.run(&["--", "/bin/sleep", "60"]));
    let running = running.trim();
    eventually(|| success(instance.run(&["status", running])).contains("Executing"));

    let slice = format!("background-headroom{}.slice", instance.name);
    let group = success(
        Command::new("systemctl")
            .args([
                "--user",
                "show",
                "--property=ControlGroup",
                "--value",
                &slice,
            ])
            .output()
            .unwrap(),
    );
    let quota = Path::new("/sys/fs/cgroup")
        .join(group.trim().trim_start_matches('/'))
        .join("cpu.max");
    let original = fs::read_to_string(&quota).unwrap();
    let (_, period) = original.trim().split_once(' ').unwrap();
    let one_cpu = format!("{period} {period}");

    success(instance.run(&["user", "6s"]));
    let queued = instance.submit();
    eventually(|| {
        let status = success(instance.run(&["status"]));
        status.contains("remaining")
            && status.contains("User reservation: 1 CPU /")
            && status.contains("waiting: 1 CPU /")
            && fs::read_to_string(&quota).unwrap().trim() == one_cpu
    });
    assert_eq!(instance.wait(running, "0.2").status.code(), Some(124));
    assert_eq!(instance.wait(&queued, "0.2").status.code(), Some(124));
    success(instance.wait(&queued, "10"));
    assert_eq!(fs::read_to_string(&quota).unwrap(), original);
    assert!(success(instance.run(&["status", running])).contains("Executing"));

    success(instance.run(&["user"]));
    let queued = instance.submit();
    assert_eq!(instance.wait(&queued, "0.2").status.code(), Some(124));
    success(instance.run(&["cancel", running]));
    success(instance.wait(&queued, "10"));
    assert!(success(instance.run(&["status"])).contains("User reservation:"));

    let running = success(instance.run(&["--", "/bin/sleep", "60"]));
    let running = running.trim();
    eventually(|| success(instance.run(&["status", running])).contains("Executing"));
    let queued = instance.submit();
    assert_eq!(instance.wait(&queued, "0.2").status.code(), Some(124));
    success(instance.run(&["user", "off"]));
    success(instance.wait(&queued, "10"));
    assert_eq!(fs::read_to_string(quota).unwrap(), original);
    success(instance.run(&["cancel", running]));
}

#[test]
fn status_reports_launch_failure_until_another_launch_succeeds() {
    let mut instance = Instance::new();
    let binary = instance.root.join("hr");
    let original = instance.root.join("hr.saved");
    fs::copy(HR, &binary).unwrap();
    instance.start_at(&binary);
    fs::rename(&binary, &original).unwrap();

    let failed = instance.submit();
    assert_eq!(instance.wait(&failed, "10").status.code(), Some(1));
    let status = success(instance.run(&["status"]));
    let reason = format!("headroom executable {}: No such file", binary.display());
    assert!(status.contains(&format!("Admission: broken — last launch failed: {reason}")));
    assert!(status.lines().any(|line| {
        line.starts_with(&format!("#{failed} "))
            && line.contains("Failed to start")
            && line.contains(&reason)
    }));
    let detail = success(instance.run(&["status", &failed]));
    assert!(detail.contains("Failed to start") && detail.contains(&format!("\n       {reason}")));

    fs::rename(&original, &binary).unwrap();
    success(instance.wait(&instance.submit(), "10"));
    let status = success(instance.run(&["status"]));
    assert!(status.contains("Admission: open"));
    assert!(status.contains("Failed to start") && status.contains(&reason));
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
    instance.start_watcher();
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
fn user_command_hands_off_and_clears_on_exit() {
    let mut instance = Instance::new();
    instance.start();
    let mut process = instance
        .command()
        .args(["user", "--", "/bin/sh", "-c", "read -r line || :"])
        .stdout(Stdio::null())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    eventually(|| success(instance.run(&["status"])).contains("User reservation:"));
    instance.start_watcher();
    let pid = format!("({})", process.id());
    eventually(|| {
        let status = success(instance.run(&["status"]));
        status.lines().any(|line| {
            line.starts_with("User process:") && line.contains(&pid) && line.contains("handed off")
        }) && !status.contains("User reservation:")
            && status.contains("Outside load:")
    });
    drop(process.stdin.take());
    assert!(process.wait().unwrap().success());
    eventually(|| !success(instance.run(&["status"])).contains("User process:"));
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
    for (agent, active) in [(false, false), (true, true), (true, false)] {
        let output = Command::new(shims.join("fakeprog"))
            .env_clear()
            .envs(instance.environment())
            .env(
                "PATH",
                format!("{}:{}:/usr/bin:/bin", shims.display(), real.display()),
            )
            .env("CLAUDECODE", if agent { "1" } else { "" })
            .env("HEADROOM_ACTIVE", if active { "1" } else { "" })
            .env("HEADROOM_RUST_BIN", HR)
            .arg("a b")
            .output()
            .unwrap();
        assert_eq!(success(output), "real <a b>\n");
    }

    fs::remove_file(shims.join("fakeprog")).unwrap();
    symlink(HR, shims.join("fakeprog")).unwrap();
    let output = Command::new(shims.join("fakeprog"))
        .envs(instance.environment())
        .env("HEADROOM_SHIM_PATH", instance.root.join("missing-shim"))
        .env("PATH", std::env::join_paths([shims, real]).unwrap())
        .args(["_shim", "fakeprog", "a b"])
        .output()
        .unwrap();
    assert_eq!(success(output), "real <a b>\n");
}

#[test]
fn match_explains_repo_and_global_rules_without_running_the_command() {
    let instance = Instance::new();
    let checkout = instance.root.join("checkout");
    let git_dir = checkout.join(".git");
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(
        git_dir.join("config"),
        "[remote \"origin\"]\n    url = git@github.com:owner/strut.git\n",
    )
    .unwrap();
    let heavy = instance.root.join("config/heavy.toml");
    fs::write(
        &heavy,
        r#"
[[command]]
match = ["sh", "-c"]
[[repo."github.com/owner/strut".command]]
match = ["sh", "-c"]
unless = ["prepare*"]
when_env = { BENCH_MODE = "measure" }
memory = 6
quiet = true
pin_cpu = "auto"
"#,
    )
    .unwrap();
    let matched = |cwd: &Path, mode: &str, args: &[&str]| {
        success(
            instance
                .command()
                .current_dir(cwd)
                .env("BENCH_MODE", mode)
                .args(["match", "--"])
                .args(args)
                .output()
                .unwrap(),
        )
    };
    let command = &["/bin/sh", "-c", "touch ran"];
    let scoped = matched(&checkout, "measure", command);
    for line in [
        "Matched repo \"github.com/owner/strut\" rule #1",
        "  match = [\"sh\", \"-c\"]",
        "  unless = [\"prepare*\"]",
        "  when_env = {\"BENCH_MODE\": \"measure\"}",
        "  memory = 6 GiB",
        "  memory source = configured",
        "  quiet = true",
        "  pin_cpu = auto",
    ] {
        assert!(scoped.lines().any(|actual| actual == line), "{scoped}");
    }
    for (cwd, mode, args) in [
        (instance.root.as_path(), "measure", command.as_slice()),
        (checkout.as_path(), "other", command.as_slice()),
        (
            checkout.as_path(),
            "measure",
            &["sh", "-c", "touch ran", "prepare-data"],
        ),
    ] {
        let global = matched(cwd, mode, args);
        assert!(global.starts_with("Matched global rule #1\n"), "{global}");
        assert!(global.contains("memory = 0.05 GiB"), "{global}");
    }
    assert_eq!(
        matched(&checkout, "measure", &["sh", "-c", "touch ran", "--help"]),
        "Skipped by skip list (\"--help\"). Runs directly.\n"
    );
    assert_eq!(
        matched(&checkout, "measure", &["unlisted-program"]),
        "No matching rule. Runs directly.\n"
    );
    let contents = fs::read_to_string(&heavy).unwrap();
    fs::write(&heavy, format!("skip = ['--probe']\n{contents}")).unwrap();
    assert_eq!(
        matched(&checkout, "measure", &["sh", "-c", "touch ran", "--probe"]),
        "Skipped by skip list (\"--probe\"). Runs directly.\n"
    );
    assert!(
        matched(&checkout, "measure", &["sh", "-c", "touch ran", "--help"])
            .starts_with("Matched repo ")
    );
    assert_eq!(instance.run(&["match", "--"]).status.code(), Some(2));
    assert!(!checkout.join("ran").exists());
    assert!(!instance.root.join("run").exists());
}

#[test]
fn shim_submission_persists_the_learned_estimate() {
    let mut instance = Instance::new();
    let heavy = instance.root.join("config/heavy.toml");
    fs::write(&heavy, "[[command]]\nmatch = ['true']\nmemory = 0.25\n").unwrap();
    instance.start();
    let match_rule = || success(instance.run(&["match", "--", "true"]));
    assert!(match_rule().contains("memory source = configured"));
    success(instance.run(&["_shim", "true"]));

    let db = rusqlite::Connection::open(instance.root.join("state/scheduler.sqlite3")).unwrap();
    let rule_id: String = db
        .query_row("SELECT rule_id FROM jobs WHERE id=1", [], |row| row.get(0))
        .unwrap();
    assert!(!rule_id.is_empty());
    db.execute_batch(r#"
        BEGIN;
        INSERT INTO jobs (state,argv,cwd,memory_gib,quiet,label,blocking,submitted,log_path,rule_id,exit_code)
            SELECT 'done',argv,cwd,memory_gib,quiet,label,blocking,submitted,log_path,rule_id,0
            FROM jobs CROSS JOIN (SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3) WHERE id=1;
        INSERT INTO history SELECT id,'{"mean_rss_bytes":1073741824,
            "sampled_tree_peak_rss_bytes":2147483648,"run_seconds":100}'
            FROM jobs WHERE id BETWEEN 2 AND 4;
        INSERT INTO job_profiles SELECT id,attempt,rule_id,1,100,
            '{"partial":false,"level":0,"tail_samples":1,"rss_samples":2,"rss_total":3489660928,
              "points":[{"t":85,"r":1342177280,"p":85,"rs":85,"c":0,"cs":0},
                        {"t":100,"r":2147483648,"p":100,"rs":15,"c":0,"cs":0}]}'
            FROM jobs WHERE id BETWEEN 2 AND 4;
        COMMIT;
    "#).unwrap();
    assert!(match_rule().contains("memory = 2 GiB\n  memory source = learned from 3 runs"));
    fs::write(
        &heavy,
        "[[command]]\nmatch = ['true']\nmemory = 0.5\nsteady_time_fraction = 0.33\n",
    )
    .unwrap();
    let matched = match_rule();
    assert!(matched.contains("steady_time_fraction = 0.33"));
    assert!(matched.contains("memory = 1.25 GiB steady + 0.75 GiB spike"));
    for selector in ["2", &rule_id] {
        let profile = success(instance.run(&["profile", "--rule", selector]));
        assert!(profile.contains("Learned reservation 1.25 GiB steady + 0.75 GiB spike"));
    }
    success(instance.run(&["_shim", "true"]));
    assert!(
        success(instance.run(&["status", "5"])).contains("memory source = learned from 3 runs")
    );
    let saved: (String, f64, f64) = db
        .query_row(
            "SELECT rule_id, memory_gib, spike_gib FROM jobs WHERE id=5",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(saved, (rule_id, 1.25, 0.75));
}

#[test]
fn suggest_groups_worktrees_and_uses_current_matching_rules() {
    let mut instance = Instance::new();
    assert_eq!(success(instance.run(&["suggest", "--json"])), "[]\n");
    instance.start();
    let db = rusqlite::Connection::open(instance.root.join("state/scheduler.sqlite3")).unwrap();
    let repo = "github.com/owner/strut";
    for (pid, cwd, args, matched_env) in [
        (
            1,
            "/repo/main",
            vec!["/repo/main/.venv/bin/python", "build.py"],
            serde_json::json!({}),
        ),
        (
            2,
            "/repo/worktree",
            vec!["/repo/worktree/.venv/bin/python", "build.py"],
            serde_json::json!({}),
        ),
        (
            3,
            "/repo/worktree",
            vec!["python", "covered.py"],
            serde_json::json!({"MODE":"build"}),
        ),
        (
            4,
            "/repo/worktree",
            vec!["python", "build.py", "--help"],
            serde_json::json!({}),
        ),
    ] {
        let command = serde_json::json!({"argv":args,"cwd":cwd,
            "repo":{"origin":repo,"common_dir":"/repo/main/.git"},"matched_env":matched_env});
        db.execute(
            "INSERT INTO outside_processes VALUES ('boot',?,100,?,?,15,20,?)",
            rusqlite::params![pid, command.to_string(), 1_073_741_824_i64 * pid, pid],
        )
        .unwrap();
    }
    let heavy = instance.root.join("config/heavy.toml");
    fs::write(
        &heavy,
        r#"
        [[repo."/repo/main/.git".command]]
        match = ["python", "covered.py"]
        when_env = { MODE = "build" }
    "#,
    )
    .unwrap();
    let json = success(instance.run(&["suggest", "--json"]));
    let groups: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["repo_key"], repo);
    assert_eq!(groups[0]["count"], 2);
    assert_eq!(groups[0]["memory_gib"], 2.);
    assert_eq!(groups[0]["cwd"], "/repo/worktree");
    let paste = success(instance.run(&["suggest"]));
    assert!(paste.contains("[[repo.\"github.com/owner/strut\".command]]"));
    assert!(paste.contains("match = [\"python\", \"build.py\"]"));
    let current = fs::read_to_string(&heavy).unwrap();
    fs::write(&heavy, format!("{current}\n{paste}")).unwrap();
    assert_eq!(success(instance.run(&["suggest", "--json"])), "[]\n");
}

#[test]
fn shim_skips_help_but_explicit_submissions_queue_it() {
    let mut instance = Instance::new();
    fs::write(
        instance.root.join("config/heavy.toml"),
        "[[command]]\nmatch = ['sh', '-c']\n",
    )
    .unwrap();
    success(instance.run(&["shims"]));
    let bin = instance.root.join(".local/bin");
    let print_arg = "printf '%s\\n' \"$1\"";
    let args = ["-c", print_arg, "sh", "--help"];
    let shim = Command::new(bin.join("sh"))
        .envs(instance.environment())
        .env("HEADROOM_RUST_BIN", HR)
        .env("CLAUDECODE", "1")
        .env_remove("HEADROOM_ACTIVE")
        .env(
            "PATH",
            std::env::join_paths([bin.as_path(), Path::new("/bin"), Path::new("/usr/bin")])
                .unwrap(),
        )
        .args(args)
        .output()
        .unwrap();
    assert_eq!(success(shim), "--help\n");

    instance.start();
    let argv = ["/bin/sh", "-c", print_arg, "sh", "--help"];
    let blocking = instance
        .command()
        .args(["run", "--"])
        .args(argv)
        .output()
        .unwrap();
    assert_eq!(success(blocking), "--help\n");
    let detached = instance.command().arg("--").args(argv).output().unwrap();
    let id = success(detached);
    success(instance.wait(id.trim(), "10"));
    assert_eq!(success(instance.run(&["log", id.trim()])), "--help\n");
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
fn profile_displays_samples_rule_summaries_and_missing_runs() {
    let mut instance = Instance::new();
    assert_eq!(success(instance.run(&["profile", "--json", "1"])), "null\n");
    fs::write(
        instance.root.join("config/heavy.toml"),
        "[[command]]\nmatch = ['sleep']\nmemory = 0.05\n",
    )
    .unwrap();
    instance.start();
    success(instance.run(&["_shim", "sleep", "2.5"]));
    let id = "1";
    let output = success(instance.run(&["profile", id]));
    assert!(output.contains("Runtime"));
    assert!(output.contains("PEAK RSS(GiB)"));
    assert!(output.contains("time ≥ 90% of peak RSS:"));
    assert!(output.contains("time ≥ 75% of peak RSS:"));
    let single: serde_json::Value =
        serde_json::from_str(&success(instance.run(&["profile", id, "--json"]))).unwrap();
    assert_eq!(single["command"][1], "2.5");
    assert!(single["summary"]["mean_cpus"].is_number());
    assert!(single["summary"]["peak_rss_bytes"].as_u64().unwrap() > 0);
    assert!(single["points"].as_array().unwrap().len() >= 2);

    let rule = single["rule_id"].as_str().unwrap();
    let runs = success(instance.run(&["profile", "--rule", rule, "--json"]));
    assert_eq!(
        runs,
        success(instance.run(&["profile", "--rule", id, "--json"]))
    );
    let runs: serde_json::Value = serde_json::from_str(&runs).unwrap();
    assert_eq!(runs[0]["summary"], single["summary"]);
    assert!(success(instance.run(&["profile", "--rule", id])).contains("PEAK AT"));
}

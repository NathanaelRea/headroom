use std::{
    ffi::OsString,
    fs, io,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::{
            ffi::OsStringExt,
            fs::{PermissionsExt, symlink},
            net::UnixStream,
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const HR: &str = env!("CARGO_BIN_EXE_hr");

struct Instance {
    root: PathBuf,
    name: String,
    daemon: Option<Child>,
}

impl Instance {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "test{}x{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let root = std::env::temp_dir().join(format!("hr{name}"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("config")).unwrap();
        fs::write(
            root.join("config/config.toml"),
            "default_job_gib = 0.05\ndesktop_reserve_gib = 0.05\nmax_parallel = 4\nquiet_seconds = 0.3\nquiet_idle_cpus = 100000\nquiet_core_busy_percent = 100\nquiet_external_cpus = 100000\n",
        ).unwrap();
        Self {
            root,
            name,
            daemon: None,
        }
    }

    fn command(&self) -> Command {
        self.command_at(Path::new(HR))
    }

    fn command_at(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("HEADROOM_INSTANCE", &self.name)
            .env("HEADROOM_STATE_DIR", self.root.join("state"))
            .env("HEADROOM_CONFIG_DIR", self.root.join("config"))
            .env("HEADROOM_RUNTIME_DIR", self.root.join("run"));
        command
    }

    fn start(&mut self) {
        self.start_with_fault(None);
    }

    fn start_with_fault(&mut self, fault: Option<&str>) {
        let mut command = self.command();
        if let Some(point) = fault {
            command.env("HEADROOM_TEST_CRASH_AT", point);
        }
        self.start_daemon(command);
    }

    fn start_daemon(&mut self, mut command: Command) {
        let _ = fs::remove_file(self.root.join("run/sock"));
        self.daemon = Some(command.arg("_daemon").spawn().unwrap());
        eventually(|| UnixStream::connect(self.root.join("run/sock")).is_ok());
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn hr(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn submit(&self, script: &str) -> String {
        let output = self
            .command()
            .env("HRTEST_SECRET", "private-test-value")
            .args(["--env", "HRTEST_SECRET", "--", "/bin/sh", "-c", script])
            .output()
            .unwrap();
        success(output).trim().to_owned()
    }

    fn unit(&self, id: &str) -> String {
        format!("hr{}-job-{id}.service", self.name)
    }

    fn replace_binary(&self, binary: &Path) {
        let next = self.root.join("hr.next");
        fs::copy(HR, &next).unwrap();
        fs::rename(next, binary).unwrap();
    }

    fn running(&self, id: &str) {
        eventually(|| self.field(id, "state").as_deref() == Some("running"));
    }

    fn field(&self, id: &str, column: &str) -> Option<String> {
        let db = rusqlite::Connection::open_with_flags(
            self.root.join("state/scheduler.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        db.query_row(
            &format!("SELECT CAST({column} AS TEXT) FROM jobs WHERE id=?"),
            [id],
            |row| row.get(0),
        )
        .ok()
        .flatten()
    }

    fn run_command(&self, script: &str) -> Command {
        let mut command = self.command();
        command.args(["run", "--", "/bin/sh", "-c", script]);
        command
    }

    fn wait(&self, id: &str) -> Output {
        self.hr(&["wait", "--timeout", "10", id])
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stop();
        let _ = systemctl(&["stop", &format!("hr{}-job-*.service", self.name)]);
        let _ = systemctl(&["stop", &format!("background-headroom{}.slice", self.name)]);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn systemctl(args: &[&str]) -> io::Result<Output> {
    Command::new("systemctl").arg("--user").args(args).output()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn detached_exit_and_environment_privacy() {
    let mut instance = Instance::new();
    instance.start();
    let id = instance.submit(&format!(
        "test \"$HRTEST_SECRET\" = private-test-''value || exit 9; '{}' -- /bin/echo output || exit 8; sleep 1; exit 7",
        HR
    ));
    assert_eq!(id, "1");
    instance.running(&id);
    let properties = success(systemctl(&["show", &instance.unit(&id)]).unwrap());
    assert!(properties.contains("ActiveState=active"));
    assert!(!properties.contains("private-test-value"));
    let output = instance.wait(&id);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(instance.field(&id, "exit_code").as_deref(), Some("7"));
    assert_eq!(success(instance.hr(&["log", &id])), "output\n");
}

#[test]
fn cancel_running_job() {
    let mut instance = Instance::new();
    instance.start();
    let id = instance.submit("exec sleep 45");
    instance.running(&id);
    assert_eq!(
        instance
            .hr(&["wait", "--timeout", "0.1", &id])
            .status
            .code(),
        Some(124)
    );
    success(instance.hr(&["cancel", &id]));
    assert_eq!(instance.wait(&id).status.code(), Some(143));
    eventually(|| {
        !systemctl(&["is-active", "--quiet", &instance.unit(&id)])
            .unwrap()
            .status
            .success()
    });
    let db = rusqlite::Connection::open(instance.root.join("state/scheduler.sqlite3")).unwrap();
    let history: String = db
        .query_row("SELECT record FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&history).unwrap()["exit_code"],
        143
    );
}

#[test]
fn running_job_survives_daemon_restart() {
    let mut instance = Instance::new();
    instance.start();
    let release = instance.root.join("release");
    let id = instance.submit(&format!(
        "while ! test -e '{}'; do sleep .05; done; exit 7",
        release.display()
    ));
    instance.running(&id);
    let db = rusqlite::Connection::open(instance.root.join("state/scheduler.sqlite3")).unwrap();
    db.busy_timeout(Duration::from_secs(1)).unwrap();
    let checkpoint = || {
        db.query_row(
            "SELECT json_extract(profile,'$.points[0].t'), json_array_length(profile,'$.points')
             FROM job_profiles WHERE job_id=? AND finished IS NULL",
            [&id],
            |row| Ok((row.get::<_, f64>(0)?, row.get::<_, u32>(1)?)),
        )
    };
    eventually(|| checkpoint().is_ok_and(|(_, count)| count >= 1));
    let (first_elapsed, _) = checkpoint().unwrap();
    let mut daemon = instance.daemon.take().unwrap();
    // SAFETY: daemon is still our unreaped child and its PID is valid.
    assert_eq!(unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) }, 0);
    assert!(daemon.wait().unwrap().success());
    let unit = instance.unit(&id);
    let pid = success(systemctl(&["show", "-p", "MainPID", "--value", &unit]).unwrap());
    assert_ne!(pid.trim(), "0");
    let (_, before_restart_count) = checkpoint().unwrap();
    instance.start();
    instance.running(&id);
    assert_eq!(
        success(systemctl(&["show", "-p", "MainPID", "--value", &unit]).unwrap()),
        pid
    );
    eventually(|| checkpoint().is_ok_and(|(_, count)| count > before_restart_count));
    fs::write(release, "").unwrap();
    assert_eq!(instance.wait(&id).status.code(), Some(7));
    let profile: serde_json::Value =
        serde_json::from_str(&success(instance.hr(&["profile", &id, "--json"]))).unwrap();
    assert_eq!(profile["partial"], true);
    let resumed_first = profile["points"][0]["elapsed_seconds"].as_f64().unwrap();
    assert!((resumed_first - first_elapsed).abs() < 1e-9);
    assert!(profile["points"].as_array().unwrap().len() > before_restart_count as usize);
    assert!(
        profile["summary"]["rss_coverage_seconds"].as_f64().unwrap()
            < profile["runtime_seconds"].as_f64().unwrap()
    );
}

#[test]
fn gpu_jobs_serialize_across_restart_and_unrelated_jobs_can_pass() {
    let mut instance = Instance::new();
    instance.start();
    let release = instance.root.join("release-gpu");
    let gpu = |script: &str| {
        success(instance.hr(&["--exclusive", "gpu", "--", "/bin/sh", "-c", script]))
            .trim()
            .to_owned()
    };
    let script = format!(
        "while ! test -e '{}'; do sleep .05; done",
        release.display()
    );
    let first = gpu(&script);
    instance.running(&first);
    let second = gpu("exit 0");
    let reason = format!("job #{first} holds \"gpu\"");
    eventually(|| instance.field(&second, "wait_reason").as_deref() == Some(&reason));

    instance.stop();
    instance.start();
    instance.running(&first);
    let unrelated = instance.submit("exit 0");
    success(instance.wait(&unrelated));
    let status = success(instance.hr(&["status", &second]));
    assert!(status.contains(&reason), "{status}");
    assert!(status.contains("exclusive = [\"gpu\"]"), "{status}");
    let second_id: i64 = second.parse().unwrap();
    eventually(|| {
        let samples: Vec<serde_json::Value> =
            serde_json::from_str(&success(instance.hr(&["timeline", "--json"]))).unwrap();
        samples.iter().any(|sample| {
            sample["next_job"] == second_id
                && sample["reason_category"] == "exclusive"
                && sample["reason"] == reason
        })
    });
    assert_eq!(instance.field(&second, "state").as_deref(), Some("waiting"));
    assert_eq!(instance.field(&first, "state").as_deref(), Some("running"));

    fs::write(release, "").unwrap();
    success(instance.wait(&first));
    success(instance.wait(&second));
    let history: Vec<serde_json::Value> =
        serde_json::from_str(&success(instance.hr(&["history", "--json"]))).unwrap();
    let second_record = history
        .iter()
        .find(|record| record["id"] == second_id)
        .unwrap();
    assert!(
        second_record["wait_seconds_by_reason"]["exclusive"]
            .as_f64()
            .unwrap()
            > 0.
    );
    assert_eq!(second_record["last_wait_reason"], reason);
}

#[test]
fn worktree_exclusivity_serializes_subdirectories_and_allows_linked_worktrees() {
    let mut instance = Instance::new();
    let main = instance.root.join("checkout");
    let linked = instance.root.join("linked checkout");
    fs::create_dir(&main).unwrap();
    let git = |args: &[&str]| {
        success(
            Command::new("git")
                .current_dir(&main)
                .args(args)
                .output()
                .unwrap(),
        );
    };
    git(&["init", "--quiet"]);
    git(&[
        "-c",
        "user.name=Headroom Test",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "Initial commit",
    ]);
    git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        linked.to_str().unwrap(),
    ]);
    let nested = main.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(
        instance.root.join("config/heavy.toml"),
        "[[command]]\nmatch = ['sh', '-c']\nexclusive = 'worktree'\n",
    )
    .unwrap();
    let matched = success(
        instance
            .command()
            .current_dir(&nested)
            .args(["match", "--", "sh", "-c", "exit 0"])
            .output()
            .unwrap(),
    );
    let main_key = format!("worktree:{}", main.display());
    assert!(
        matched.contains(&format!("exclusive = [{main_key:?}]")),
        "{matched}"
    );

    instance.start();
    let submit = |cwd: &Path, script: &str| {
        success(
            instance
                .command()
                .current_dir(cwd)
                .args(["--exclusive=worktree", "--", "/bin/sh", "-c", script])
                .output()
                .unwrap(),
        )
        .trim()
        .to_owned()
    };
    let first = submit(&main, "while ! test -e release; do sleep .05; done");
    instance.running(&first);
    let second = submit(&nested, "exit 0");
    let other = submit(&linked, "while ! test -e release; do sleep .05; done");
    instance.running(&other);
    let reason = format!("job #{first} holds {main_key:?}");
    eventually(|| instance.field(&second, "wait_reason").as_deref() == Some(&reason));

    fs::write(main.join("release"), "").unwrap();
    success(instance.wait(&first));
    success(instance.wait(&second));
    assert_eq!(instance.field(&other, "state").as_deref(), Some("running"));
    fs::write(linked.join("release"), "").unwrap();
    success(instance.wait(&other));
}

#[test]
fn replaced_daemon_binary_can_launch_and_record_jobs_until_idle() {
    let mut instance = Instance::new();
    let binary = instance.root.join("hr");
    let installed = instance.root.join("installed-hr");
    fs::copy(HR, &binary).unwrap();
    symlink(&binary, &installed).unwrap();
    instance.start_daemon(instance.command_at(&installed));

    let release = instance.root.join("release");
    let running = instance.submit(&format!(
        "while ! test -e '{}'; do sleep .05; done; exit 7",
        release.display()
    ));
    instance.running(&running);
    let pid = instance.daemon.as_ref().unwrap().id();
    instance.replace_binary(&binary);
    assert_eq!(
        fs::read_link(format!("/proc/{pid}/exe")).unwrap(),
        PathBuf::from(format!("{} (deleted)", binary.display()))
    );

    let next = instance.submit("exit 9");
    assert_eq!(instance.wait(&next).status.code(), Some(9));
    assert_eq!(
        instance.field(&running, "state").as_deref(),
        Some("running")
    );
    fs::write(release, "").unwrap();
    eventually(|| instance.field(&running, "exit_code").as_deref() == Some("7"));
    let mut daemon = instance.daemon.take().unwrap();
    eventually(|| daemon.try_wait().unwrap().is_some());
    assert!(daemon.wait().unwrap().success());
}

#[test]
fn systemd_start_failure_finishes_the_job_with_an_error() {
    let mut instance = Instance::new();
    instance.start();
    success(instance.hr(&["hold"]));
    let directory = instance.root.join("job-cwd");
    fs::create_dir(&directory).unwrap();
    let id = success(
        instance
            .command()
            .current_dir(&directory)
            .args(["--", "/bin/true"])
            .output()
            .unwrap(),
    );
    let id = id.trim();
    fs::remove_dir(directory).unwrap();
    success(instance.hr(&["resume"]));
    assert_eq!(instance.wait(id).status.code(), Some(1));
    let status = success(instance.hr(&["status"]));
    assert!(status.contains("Admission: broken — last launch failed: systemd start job: failed"));
    assert!(status.contains("Failed to start") && status.contains("systemd start job: failed"));
}

#[test]
fn socket_activation_queues_during_restart() {
    let instance = Instance::new();
    let unit = format!("hr{}-activation", instance.name);
    struct Activation(String);
    impl Drop for Activation {
        fn drop(&mut self) {
            let _ = systemctl(&[
                "stop",
                &format!("{}.socket", self.0),
                &format!("{}.service", self.0),
            ]);
            let _ = systemctl(&["reset-failed", &format!("{}.service", self.0)]);
        }
    }
    let _cleanup = Activation(unit.clone());
    let runtime = instance.root.join("run");
    let binary = instance.root.join("hr");
    fs::copy(HR, &binary).unwrap();
    success(
        Command::new("systemd-run")
            .args([
                "--user",
                &format!("--unit={unit}"),
                &format!(
                    "--socket-property=ListenStream={}",
                    runtime.join("sock").display()
                ),
                "--socket-property=SocketMode=0600",
                "--socket-property=DirectoryMode=0700",
                "--property=ExecStartPre=/bin/sleep 1",
                "--property=Restart=always",
                &format!("--setenv=HEADROOM_INSTANCE={}", instance.name),
                &format!("--setenv=XDG_RUNTIME_DIR={}", instance.root.display()),
                &format!("--setenv=HEADROOM_RUNTIME_DIR={}", runtime.display()),
                &format!(
                    "--setenv=HEADROOM_STATE_DIR={}",
                    instance.root.join("state").display()
                ),
                &format!(
                    "--setenv=HEADROOM_CONFIG_DIR={}",
                    instance.root.join("config").display()
                ),
                binary.to_str().unwrap(),
                "_daemon",
            ])
            .output()
            .unwrap(),
    );
    let id = instance.submit("exit 7");
    assert_eq!(instance.wait(&id).status.code(), Some(7));
    success(systemctl(&["stop", &format!("{unit}.service")]).unwrap());
    success(systemctl(&["is-active", &format!("{unit}.socket")]).unwrap());

    let mut submit = instance
        .command()
        .args(["--", "/bin/true"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    eventually(|| {
        success(
            systemctl(&[
                "show",
                "--value",
                "-p",
                "ActiveState",
                &format!("{unit}.service"),
            ])
            .unwrap(),
        )
        .trim()
            == "activating"
    });
    assert!(submit.try_wait().unwrap().is_none());
    let next_id = success(submit.wait_with_output().unwrap());
    assert_eq!(instance.wait(next_id.trim()).status.code(), Some(0));

    let pid = || {
        success(
            systemctl(&[
                "show",
                "--value",
                "-p",
                "MainPID",
                &format!("{unit}.service"),
            ])
            .unwrap(),
        )
        .trim()
        .parse::<u32>()
        .unwrap()
    };
    let old_pid = pid();
    assert_ne!(old_pid, 0);
    success(instance.hr(&["hold"]));
    let queued = instance.submit("exit 8");
    instance.replace_binary(&binary);
    eventually(|| ![0, old_pid].contains(&pid()));
    success(instance.hr(&["resume"]));
    assert_eq!(instance.wait(&queued).status.code(), Some(8));
}

#[test]
#[cfg(debug_assertions)]
fn crash_after_launch_commit_never_runs_job() {
    let mut instance = Instance::new();
    instance.start_with_fault(Some("after-launching-write"));
    let marker = instance.root.join("marker");
    let id = instance.submit(&format!("touch '{}'", marker.display()));
    assert_eq!(
        instance.daemon.take().unwrap().wait().unwrap().signal(),
        Some(libc::SIGKILL)
    );
    assert_eq!(instance.field(&id, "state").as_deref(), Some("launching"));
    instance.start();
    assert_eq!(instance.wait(&id).status.code(), Some(1));
    assert_eq!(instance.field(&id, "state").as_deref(), Some("interrupted"));
    assert!(!marker.exists());
}

#[test]
#[cfg(debug_assertions)]
fn crash_before_result_ingestion_never_relaunches_job() {
    let mut instance = Instance::new();
    instance.start_with_fault(Some("after-unit-exit"));
    let marker = instance.root.join("marker");
    let id = instance.submit(&format!("echo once >> '{}'; exit 7", marker.display()));
    assert_eq!(
        instance.daemon.take().unwrap().wait().unwrap().signal(),
        Some(libc::SIGKILL)
    );
    assert!(
        instance
            .root
            .join(format!("state/results/{id}.json"))
            .exists()
    );
    instance.start();
    assert_eq!(instance.wait(&id).status.code(), Some(7));
    assert_eq!(fs::read_to_string(marker).unwrap(), "once\n");
}

#[test]
fn ingest_result_written_while_daemon_is_down() {
    let mut instance = Instance::new();
    instance.start();
    let release = instance.root.join("release");
    let id = instance.submit(&format!(
        "while ! test -e '{}'; do sleep .05; done; exit 7",
        release.display()
    ));
    instance.running(&id);
    instance.stop();
    fs::write(release, "").unwrap();
    eventually(|| {
        instance
            .root
            .join(format!("state/results/{id}.json"))
            .exists()
    });
    instance.start();
    assert_eq!(instance.wait(&id).status.code(), Some(7));
}

#[test]
fn blocking_exit_codes_and_tty() {
    let mut instance = Instance::new();
    instance.start();
    for (script, code) in [("echo output", 0), ("exit 7", 7), ("kill -TERM $$", 143)] {
        let output = instance.run_command(script).output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert_eq!(
            output.stdout,
            if code == 0 { &b"output\n"[..] } else { &[] }
        );
        assert!(output.stderr.is_empty());
    }
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: both output pointers are valid; null optional parameters select defaults.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    // SAFETY: openpty returned two owned descriptors.
    let (_master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    assert!(
        instance
            .run_command("test -t 1 && ! test -t 0")
            .stdout(Stdio::from(slave))
            .status()
            .unwrap()
            .success()
    );
    assert!(success(instance.hr(&["log", "4"])).contains("Output went to the caller"));
    assert!(success(instance.hr(&["status", "4"])).contains("Output went to the caller"));
}

#[test]
fn blocking_oom_is_recorded() {
    if std::env::var("HEADROOM_TEST_OOM").as_deref() != Ok("1") {
        eprintln!("skipping OOM integration test (set HEADROOM_TEST_OOM=1 to enable)");
        return;
    }

    let mut instance = Instance::new();
    instance.start();
    let release = instance.root.join("release");
    let mut caller = instance.run_command(&format!(
        "while ! test -e '{}'; do sleep .05; done; exec python3 -c 'x = bytearray(256 * 1024 * 1024)'",
        release.display(),
    )).spawn().unwrap();
    instance.running("1");
    success(
        systemctl(&[
            "set-property",
            "--runtime",
            &instance.unit("1"),
            "MemoryMax=64M",
        ])
        .unwrap(),
    );
    fs::write(release, "").unwrap();
    assert_eq!(caller.wait().unwrap().code(), Some(137));
    assert_eq!(
        instance.field("1", "service_result").as_deref(),
        Some("oom-kill")
    );
}

#[test]
fn hold_and_quiet_job_preserve_order() {
    let mut instance = Instance::new();
    instance.start();
    success(instance.hr(&["hold"]));
    let quiet = success(instance.hr(&["--quiet", "--", "/bin/sleep", "1"]));
    let quiet = quiet.trim();
    let next = instance.submit("true");
    eventually(|| instance.field(quiet, "wait_reason").as_deref() == Some("manually held"));
    assert_eq!(instance.field(&next, "state").as_deref(), Some("waiting"));
    success(instance.hr(&["resume"]));
    instance.running(quiet);
    assert_eq!(instance.field(&next, "state").as_deref(), Some("waiting"));
    assert_eq!(instance.wait(quiet).status.code(), Some(0));
    assert_eq!(instance.wait(&next).status.code(), Some(0));
    let waits = instance.field(quiet, "wait_seconds_by_reason").unwrap();
    let waits: serde_json::Value = serde_json::from_str(&waits).unwrap();
    assert!(waits["manually held"].as_f64().unwrap() > 0.0);
}

#[test]
fn caller_sigkill_before_and_after_admission() {
    let mut instance = Instance::new();
    instance.start();
    success(instance.hr(&["hold"]));
    let mut waiting = instance.run_command("exit 99").spawn().unwrap();
    eventually(|| instance.field("1", "wait_reason").as_deref() == Some("manually held"));
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    assert_eq!(instance.wait("1").status.code(), Some(125));
    assert_eq!(instance.field("1", "state").as_deref(), Some("canceled"));
    success(instance.hr(&["resume"]));
    let mut active = instance.run_command("exec sleep 45").spawn().unwrap();
    instance.running("2");
    active.kill().unwrap();
    active.wait().unwrap();
    assert_eq!(instance.wait("2").status.code(), Some(125));
}

#[test]
fn blocking_caller_reattaches_while_waiting_and_running() {
    let mut instance = Instance::new();
    instance.start();
    success(instance.hr(&["hold"]));
    let release = instance.root.join("release");
    let caller = instance
        .run_command(&format!(
            "echo before; while ! test -e '{}'; do sleep .05; done; echo after; exit 7",
            release.display(),
        ))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    eventually(|| instance.field("1", "wait_reason").as_deref() == Some("manually held"));
    instance.stop();
    instance.start();
    success(instance.hr(&["resume"]));
    instance.running("1");
    instance.stop();
    instance.start();
    fs::write(release, "").unwrap();
    let output = caller.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"before\nafter\n");
}

#[test]
fn unread_blocking_pipe_does_not_delay_admission() {
    let mut instance = Instance::new();
    instance.start();
    let mut caller = instance
        .run_command("exec yes")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    instance.running("1");
    let next = instance.submit("exit 7");
    let result = instance.wait(&next);
    caller.kill().unwrap();
    caller.wait().unwrap();
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(instance.wait("1").status.code(), Some(125));
}

#[test]
fn caller_signals_return_shell_codes() {
    let mut instance = Instance::new();
    instance.start();
    success(instance.hr(&["hold"]));
    for (index, signal) in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
        .into_iter()
        .enumerate()
    {
        let mut caller = instance.run_command("exit 99").spawn().unwrap();
        let id = (index + 1).to_string();
        eventually(|| instance.field(&id, "wait_reason").as_deref() == Some("manually held"));
        // SAFETY: the PID belongs to the live test child, and signal is a valid signal number.
        assert_eq!(unsafe { libc::kill(caller.id() as i32, signal) }, 0);
        assert_eq!(caller.wait().unwrap().code(), Some(128 + signal));
        assert_eq!(instance.wait(&id).status.code(), Some(125));
    }
}

#[test]
fn restart_stops_job_whose_caller_died_with_daemon_down() {
    let mut instance = Instance::new();
    instance.start();
    let mut caller = instance.run_command("exec sleep 45").spawn().unwrap();
    instance.running("1");
    instance.stop();
    caller.kill().unwrap();
    instance.start();
    assert_eq!(instance.wait("1").status.code(), Some(125));
    caller.wait().unwrap();
}

#[test]
fn disturbed_quiet_run_stops_and_restarts_ahead_of_the_queue() {
    let mut instance = Instance::new();
    fs::write(
        instance.root.join("config/heavy.toml"),
        r#"
[[command]]
match = ["sh", "-c"]
quiet = true
pin_cpu = "auto"
exclusive = "gpu"
"#,
    )
    .unwrap();
    instance.start();
    let marker = instance.root.join("first-attempt");
    let release = instance.root.join("release");
    let mut caller = instance
        .command()
        .args([
            "_shim",
            "sh",
            "-c",
            &format!(
                "if ! test -e '{marker}'; then echo first; touch '{marker}'; exec sleep 45; fi; \
                 while ! test -e '{release}'; do sleep .05; done; printf '%s\n' \"$HRTEST_SECRET\"",
                marker = marker.display(),
                release = release.display(),
            ),
        ])
        .env("HRTEST_SECRET", "retry-test-private-value")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    instance.running("1");
    eventually(|| marker.exists());
    let pin = instance.field("1", "pin_cpu").unwrap();
    let later = instance.submit("exit 7");
    success(instance.hr(&["hold"]));
    eventually(|| {
        instance.field("1", "state").as_deref() == Some("waiting")
            && instance.field("1", "attempt").as_deref() == Some("2")
    });
    eventually(|| {
        !systemctl(&["is-active", "--quiet", &instance.unit("1")])
            .unwrap()
            .status
            .success()
    });
    assert!(caller.try_wait().unwrap().is_none());
    assert_eq!(instance.field("1", "pin_cpu"), None);
    let private_payload = instance.root.join("run/env/1.retry");
    assert_eq!(
        fs::metadata(&private_payload).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let status = success(instance.hr(&["status", "1"]));
    assert!(status.contains("attempt 2 after a manual hold"), "{status}");
    assert!(status.contains("manually held"), "{status}");

    success(instance.hr(&["resume"]));
    instance.running("1");
    assert_eq!(instance.field(&later, "state").as_deref(), Some("waiting"));
    assert_eq!(
        instance.field("1", "pin_cpu").as_deref(),
        Some(pin.as_str())
    );
    let props = success(systemctl(&["show", &instance.unit("1-attempt-2")]).unwrap());
    assert!(props.contains(&format!("CPUAffinity={pin}\n")));
    assert!(!props.contains("retry-test-private-value"));
    fs::write(release, "").unwrap();
    let output = caller.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"first\nretry-test-private-value\n");
    assert_eq!(
        output.stderr,
        b"headroom: timing disturbed by a manual hold; rerunning when the machine is quiet (attempt 2 of 5)\n"
    );
    assert_eq!(instance.wait(&later).status.code(), Some(7));
    assert!(!private_payload.exists());

    let history: Vec<serde_json::Value> =
        serde_json::from_str(&success(instance.hr(&["history", "--quiet", "--json"]))).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["id"], 1);
    assert_eq!(history[0]["attempt"], 1);
    assert_eq!(history[0]["token"], "1");
    assert_eq!(history[0]["exit_code"], 137);
    assert_eq!(history[0]["outcome"], "disturbed_retry");
    assert_eq!(history[0]["disturbed"], true);
    assert_eq!(
        history[0]["quiet_diagnostics"]["disturbance_reasons"],
        serde_json::json!(["hold"])
    );
    assert_eq!(history[1]["id"], 1);
    assert_eq!(history[1]["attempt"], 2);
    assert_eq!(history[1]["token"], "1-attempt-2");
    assert_eq!(history[1]["exit_code"], 0);
    assert_eq!(history[1]["disturbed"], false);
    let display = success(instance.hr(&["history", "--quiet"]));
    assert!(display.contains("Discarded") && display.contains("[#1 attempt 2]"));
}

#[test]
fn quiet_retry_cap_returns_75() {
    let mut instance = Instance::new();
    instance.start();
    let marker = instance.root.join("attempts");
    let caller = instance
        .command()
        .args([
            "run",
            "--quiet",
            "--",
            "/bin/sh",
            "-c",
            &format!("echo run >> '{}'; exec sleep 45", marker.display()),
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    for attempt in 1..=5 {
        eventually(|| {
            fs::read_to_string(&marker)
                .unwrap_or_default()
                .lines()
                .count()
                == attempt
        });
        instance.running("1");
        success(instance.hr(&["hold"]));
        if attempt < 5 {
            eventually(|| instance.field("1", "state").as_deref() == Some("waiting"));
            success(instance.hr(&["resume"]));
        }
    }
    eventually(|| instance.field("1", "exit_code").as_deref() == Some("75"));
    let output = caller.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(75));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.lines().count(), 5);
    assert!(stderr.contains("(attempt 5 of 5)"));
    assert!(stderr.ends_with(
        "headroom: timing disturbed by a manual hold; no quiet result after 5 attempts\n"
    ));
    assert!(!instance.root.join("run/env/1.retry").exists());
}

#[test]
fn final_disturbance_check_requeues_a_successful_detached_attempt() {
    let mut instance = Instance::new();
    let settings = instance.root.join("config/config.toml");
    let config = fs::read_to_string(&settings).unwrap();
    fs::write(&settings, format!("{config}quiet_max_attempts = 2\n")).unwrap();
    instance.start();
    let release = instance.root.join("release");
    let id = success(instance.hr(&[
        "--quiet",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "while ! test -e '{}'; do sleep .05; done; echo ran",
            release.display()
        ),
    ]));
    let id = id.trim();
    instance.running(id);
    instance.stop();
    success(instance.hr(&["hold"]));
    fs::write(release, "").unwrap();
    eventually(|| {
        instance
            .root
            .join(format!("state/results/{id}.json"))
            .exists()
    });
    instance.start();
    eventually(|| instance.field(id, "state").as_deref() == Some("waiting"));
    assert_eq!(instance.field(id, "attempt").as_deref(), Some("2"));
    success(instance.hr(&["resume"]));
    success(instance.wait(id));
    assert_eq!(
        success(instance.hr(&["log", id])),
        "ran\nheadroom: timing disturbed by a manual hold; rerunning when the machine is quiet (attempt 2 of 2)\nran\n"
    );
    let history: Vec<serde_json::Value> =
        serde_json::from_str(&success(instance.hr(&["history", "--quiet", "--json"]))).unwrap();
    assert_eq!(history[0]["outcome"], "disturbed_retry");
    assert_eq!(history[0]["exit_code"], 0);
}

#[test]
#[cfg(debug_assertions)]
fn crash_after_requeue_does_not_reingest_the_previous_attempt() {
    let mut instance = Instance::new();
    instance.start_with_fault(Some("after-requeue"));
    let marker = instance.root.join("first-attempt");
    let id = success(instance.hr(&[
        "--quiet",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "if ! test -e '{0}'; then touch '{0}'; exec sleep 45; fi; echo done",
            marker.display(),
        ),
    ]));
    let id = id.trim();
    instance.running(id);
    eventually(|| marker.exists());
    success(instance.hr(&["hold"]));
    let mut daemon = instance.daemon.take().unwrap();
    eventually(|| daemon.try_wait().unwrap().is_some());
    assert_eq!(daemon.wait().unwrap().signal(), Some(libc::SIGKILL));
    let result = instance.root.join(format!("state/results/{id}.json"));
    assert!(result.exists());

    instance.start();
    eventually(|| !result.exists());
    assert_eq!(instance.field(id, "state").as_deref(), Some("waiting"));
    assert_eq!(instance.field(id, "attempt").as_deref(), Some("2"));
    success(instance.hr(&["resume"]));
    success(instance.wait(id));
    let history: Vec<serde_json::Value> =
        serde_json::from_str(&success(instance.hr(&["history", "--json"]))).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["exit_code"], 0);
}

#[test]
fn hold_does_not_interrupt_a_running_non_quiet_job() {
    let mut instance = Instance::new();
    instance.start();
    let release = instance.root.join("release");
    let id = instance.submit(&format!(
        "while ! test -e '{}'; do sleep .05; done; echo done",
        release.display(),
    ));
    instance.running(&id);
    success(instance.hr(&["hold"]));
    fs::write(release, "").unwrap();
    success(instance.wait(&id));
    assert_eq!(instance.field(&id, "attempt").as_deref(), Some("1"));
    assert_eq!(success(instance.hr(&["log", &id])), "done\n");
}

#[test]
fn failing_quiet_run_is_not_retried() {
    let mut instance = Instance::new();
    instance.start();
    let release = instance.root.join("release");
    let id = success(instance.hr(&[
        "--quiet",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "while ! test -e '{}'; do sleep .05; done; exit 7",
            release.display()
        ),
    ]));
    let id = id.trim();
    instance.running(id);
    instance.stop();
    fs::write(release, "").unwrap();
    eventually(|| {
        instance
            .root
            .join(format!("state/results/{id}.json"))
            .exists()
    });
    success(instance.hr(&["hold"]));
    instance.start();
    assert_eq!(instance.wait(id).status.code(), Some(7));
    assert_eq!(instance.field(id, "attempt").as_deref(), Some("1"));
    assert!(!instance.root.join(format!("run/env/{id}.retry")).exists());
}

#[test]
fn disappeared_blocking_caller_cancels_a_requeued_quiet_job() {
    let mut instance = Instance::new();
    instance.start();
    let mut caller = instance
        .command()
        .args(["run", "--quiet", "--", "/bin/sleep", "45"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    instance.running("1");
    success(instance.hr(&["hold"]));
    eventually(|| instance.field("1", "state").as_deref() == Some("waiting"));
    caller.kill().unwrap();
    caller.wait().unwrap();
    assert_eq!(instance.wait("1").status.code(), Some(125));
    assert_eq!(instance.field("1", "state").as_deref(), Some("canceled"));
    assert!(!instance.root.join("run/env/1.retry").exists());
}

#[test]
fn shim_applies_rule_and_keeps_environment_out_of_unit_properties() {
    let mut instance = Instance::new();
    let config = instance.root.join("config");
    let mut settings = fs::read_to_string(config.join("config.toml")).unwrap();
    settings.push_str("memory_high_factor = 2\n");
    fs::write(config.join("config.toml"), settings).unwrap();
    fs::write(
        config.join("heavy.toml"),
        r#"
[[command]]
match = ["sh", "-c"]
when_env = { HRTEST_SHIM = "selected" }
memory = 0.125
pin_cpu = "auto"
exclusive = ["gpu", "cache"]
"#,
    )
    .unwrap();
    let direct = instance
        .command()
        .args(["_shim", "sh", "-c", "echo direct"])
        .env_remove("HRTEST_SHIM")
        .output()
        .unwrap();
    assert_eq!(success(direct), "direct\n");
    instance.start();
    let release = instance.root.join("release");
    let caller = instance
        .command()
        .args([
            "_shim",
            "sh",
            "-c",
            &format!(
                "while ! test -e '{}'; do sleep .05; done; printf '%s%s' \"$HRTEST_PRIVATE\" \"$HRTEST_RAW\"; exit 7",
                release.display()
            ),
        ])
        .env("HRTEST_SHIM", "selected")
        .env("HRTEST_PRIVATE", "shim-test-private-value")
        .env("HRTEST_RAW", OsString::from_vec(vec![0xff]))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    instance.running("1");
    assert_eq!(instance.field("1", "memory_gib").as_deref(), Some("0.125"));
    assert_eq!(
        instance.field("1", "exclusive_resources").as_deref(),
        Some(r#"["cache","gpu"]"#)
    );
    let cpu = instance.field("1", "pin_cpu").unwrap();
    let properties = success(systemctl(&["show", &instance.unit("1")]).unwrap());
    assert!(properties.contains(&format!("CPUAffinity={cpu}\n")));
    assert!(properties.contains("MemoryHigh=268435456\n"));
    assert!(!properties.contains("shim-test-private-value"));
    fs::write(release, "").unwrap();
    let output = caller.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"shim-test-private-value\xff");
}

#[test]
fn restart_expires_a_live_callers_reattachment_grace_period() {
    let mut instance = Instance::new();
    instance.start();
    success(instance.hr(&["hold"]));
    let mut caller = instance.run_command("exit 99").spawn().unwrap();
    eventually(|| instance.field("1", "wait_reason").as_deref() == Some("manually held"));
    // SAFETY: this test owns the caller child for both signals.
    assert_eq!(unsafe { libc::kill(caller.id() as i32, libc::SIGSTOP) }, 0);
    instance.stop();
    instance.start();
    let waited = instance.hr(&["wait", "--timeout", "15", "1"]);
    // Resume before asserting so a failure cannot leave a stopped client behind.
    assert_eq!(unsafe { libc::kill(caller.id() as i32, libc::SIGCONT) }, 0);
    assert_eq!(waited.status.code(), Some(125));
    assert_eq!(caller.wait().unwrap().code(), Some(125));
    assert_eq!(instance.field("1", "state").as_deref(), Some("canceled"));
}

#[test]
fn admission_error_reaches_blocking_client_and_status() {
    let mut instance = Instance::new();
    instance.start();
    let output = instance.hr(&["run", "--pin-cpu", "8191", "--", "/bin/true"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("outside the service affinity mask"));
    assert!(success(instance.hr(&["status", "1"])).contains("outside the service affinity mask"));
}

#[test]
fn desktop_reserve_reloads_and_keeps_last_valid_setting() {
    let mut instance = Instance::new();
    let config = instance.root.join("config/config.toml");
    let initial = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        initial.replace(
            "desktop_reserve_gib = 0.05",
            "desktop_reserve_gib = 10000000",
        ),
    )
    .unwrap();
    instance.start();
    let id = instance.submit("exit 7");
    eventually(|| instance.field(&id, "wait_category").as_deref() == Some("host_memory"));
    assert!(
        instance
            .field(&id, "max_memory_shortfall_gib")
            .unwrap()
            .parse::<f64>()
            .unwrap()
            > 0.0
    );
    fs::write(&config, "desktop_reserve_gib = [").unwrap();
    assert_eq!(
        instance
            .hr(&["wait", "--timeout", "1.2", &id])
            .status
            .code(),
        Some(124)
    );
    assert_eq!(
        instance.field(&id, "wait_category").as_deref(),
        Some("host_memory")
    );
    fs::write(&config, initial).unwrap();
    assert_eq!(instance.wait(&id).status.code(), Some(7));
    let waits: serde_json::Value =
        serde_json::from_str(&instance.field(&id, "wait_seconds_by_reason").unwrap()).unwrap();
    assert!(waits["host_memory"].as_f64().unwrap() >= 1.2);
}

use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::net::UnixStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Instance {
    root: PathBuf,
    name: String,
    daemon: Option<Child>,
}

impl Instance {
    fn start() -> Self {
        let name = format!("measure{}", std::process::id());
        let root = std::env::temp_dir().join(format!("hr{name}"));
        fs::create_dir(&root).unwrap();
        let mut instance = Self {
            root,
            name,
            daemon: None,
        };
        fs::create_dir(instance.root.join("config")).unwrap();
        fs::write(
            instance.root.join("config/config.toml"),
            "desktop_reserve_gib = 0.05\ndefault_job_gib = 0.125\nmax_parallel = 4\nquiet_seconds = 0.2\nquiet_idle_cpus = 100000\nquiet_core_busy_percent = 100\nquiet_external_cpus = 100000\n",
        ).unwrap();
        instance.daemon = Some(instance.command().arg("_daemon").spawn().unwrap());
        eventually(|| UnixStream::connect(instance.root.join("run/sock")).is_ok());
        instance
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hr"));
        command
            .env("HEADROOM_INSTANCE", &self.name)
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("HEADROOM_CONFIG_DIR", self.root.join("config"))
            .env("HEADROOM_RUNTIME_DIR", self.root.join("run"))
            .env("HEADROOM_STATE_DIR", self.root.join("state"));
        command
    }

    fn hr(&self, args: &[&str]) -> String {
        let output = self.command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Vec<Value> {
        serde_json::from_str(&self.hr(args)).unwrap()
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        let jobs = format!("hr{}-job-*.service", self.name);
        let slice = format!("background-headroom{}.slice", self.name);
        for (action, units) in [
            ("stop", &[&jobs, &slice][..]),
            ("reset-failed", &[&jobs][..]),
        ] {
            let _ = Command::new("systemctl")
                .args(["--user", action])
                .args(units)
                .output();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(50));
    }
}

fn python_record_keys(function: &str) -> BTreeSet<String> {
    let script = r#"
import ast, sys
tree = ast.parse(open(sys.argv[1]).read())
function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == sys.argv[2])
save = next(node for node in ast.walk(function) if isinstance(node, ast.Call)
            and isinstance(node.func, ast.Name) and node.func.id == 'save_usage')
print(' '.join(keyword.arg for keyword in save.args[0].keywords))
"#;
    let output = Command::new("python3")
        .args([
            "-c",
            script,
            concat!(env!("CARGO_MANIFEST_DIR"), "/headroom"),
            function,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn record_keys(record: &Value) -> BTreeSet<String> {
    record.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn history_timeline_and_quiet_measurement() {
    let instance = Instance::start();
    instance.hr(&["hold"]);
    let id = instance.hr(&["--", "/bin/sleep", "60"]);
    let id = id.trim();
    eventually(|| {
        instance.json(&["timeline", "--json"]).iter().any(|row| {
            row["next_token"] == id
                && row["occupied_slots"] == 0
                && row["executing"] == 0
                && row["queue_depth"] == 1
                && row["would_admit"] == false
                && row["reason"] == "manually held"
                && row["host_pct"].is_number()
        })
    });
    assert!(instance.hr(&["timeline"]).contains("Time observed"));
    instance.hr(&["cancel", id]);
    let canceled = &instance.json(&["history", "--json"])[0];
    assert_eq!(
        record_keys(canceled),
        python_record_keys("save_canceled")
            .into_iter()
            .chain(["id".into()])
            .collect()
    );
    assert_eq!(canceled["outcome"], "canceled_before_launch");
    assert!(canceled["exit_code"].is_null());
    instance.hr(&["resume"]);

    let allocate_and_burn = r#"
import subprocess, sys, time
data = bytearray(64 * 1024 * 1024)
for offset in range(0, len(data), 4096):
    data[offset] = 1
child = subprocess.Popen([sys.executable, '-c',
    'import time; end = time.process_time() + 0.65\nwhile time.process_time() < end: pass\nprint("ready", flush=True)\ntime.sleep(60)'],
    stdout=subprocess.PIPE)
assert child.stdout.readline() == b"ready\n"
time.sleep(2.2)
assert child.poll() is None
"#;
    instance.hr(&["run", "--", "python3", "-c", allocate_and_burn]);
    let rows = instance.json(&["history", "--json"]);
    let row = rows.iter().find(|row| row["started"].is_number()).unwrap();
    let expected = python_record_keys("worker")
        .into_iter()
        .chain(["id".into(), "service_result".into()])
        .collect();
    assert_eq!(record_keys(row), expected);
    assert_eq!(row["token"], row["id"].to_string());
    assert!(row["max_process_rss_bytes"].is_null());
    assert!(row["max_memory_shortfall_gib"].is_object());
    assert!(row["peak_rss_bytes"].as_u64().unwrap() >= 64 * 1024 * 1024);
    assert!(row["mean_rss_bytes"].as_f64().unwrap() > 0.0);
    assert!(row["job_cpu_seconds"].as_f64().unwrap() >= 0.65);

    let ready = instance.root.join("ready");
    let release = instance.root.join("release");
    let script = format!(
        "touch '{}'; while ! test -e '{}'; do sleep .05; done",
        ready.display(),
        release.display()
    );
    let caller = instance
        .command()
        .args(["run", "--quiet", "--", "/bin/sh", "-c", &script])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    eventually(|| ready.exists());
    thread::sleep(Duration::from_millis(3200));
    instance.hr(&["hold"]);
    fs::write(release, "").unwrap();
    let output = caller.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(75));
    assert_eq!(
        output.stderr,
        b"Headroom: foreground activity during timing; sample disturbed.\n"
    );
    let quiet = instance.json(&["history", "--quiet", "--json"]);
    assert_eq!(quiet.len(), 1);
    let diagnostics = &quiet[0]["quiet_diagnostics"];
    assert_eq!(
        diagnostics["disturbance_reasons"],
        serde_json::json!(["hold"])
    );
    assert!(
        !diagnostics["observed_child_cpu_counts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(instance.hr(&["history"]).contains("PEAK GiB"));
    let details = instance.hr(&["history", "--details", "--quiet"]);
    assert!(details.contains("Exit 75") && details.contains("Quiet:") && details.contains("OPEN%"));
}

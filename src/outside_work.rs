//! Finds sustained agent workloads running outside Headroom jobs.

use crate::{config, db::Fallible, host};
use rusqlite::{Connection, params};
use rustix::fs::{Mode, OFlags, openat, readlinkat};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

const SCAN_INTERVAL: Duration = Duration::from_secs(5);
pub const GIB: f64 = (1_u64 << 30) as f64;

#[derive(Debug, Deserialize, Serialize)]
pub struct ObservedCommand {
    pub argv: Vec<String>,
    pub cwd: String,
    pub repo: config::RepositoryScope,
    pub matched_env: HashMap<String, String>,
}

#[derive(Default)]
pub struct Detector {
    next_scan: Option<Instant>,
    boot_id: Option<String>,
    tracked: HashMap<u32, Tracked>,
}

enum Classification {
    Pending,
    Ignored,
    Agent(ObservedCommand),
}

struct Tracked {
    last_process: host::Process,
    last_sample: f64,
    sustained_cpu_seconds: f64,
    sustained_rss_seconds: f64,
    peak_rss_bytes: u64,
    classification: Classification,
}

impl Tracked {
    fn new(process: host::Process, uptime: f64) -> Self {
        Self {
            peak_rss_bytes: process.rss,
            last_process: process,
            last_sample: uptime,
            sustained_cpu_seconds: 0.,
            sustained_rss_seconds: 0.,
            classification: Classification::Pending,
        }
    }

    fn sample(&mut self, process: host::Process, uptime: f64, hz: f64, cfg: &config::Config) {
        let elapsed = uptime - self.last_sample;
        if elapsed > 0. {
            let cpu = process.ticks.saturating_sub(self.last_process.ticks) as f64 / hz / elapsed;
            self.sustained_cpu_seconds = if cpu >= cfg.suggest_min_cpus {
                self.sustained_cpu_seconds + elapsed
            } else {
                0.
            };
            let rss_gib = process.rss.min(self.last_process.rss) as f64 / GIB;
            self.sustained_rss_seconds = if rss_gib >= cfg.suggest_min_rss_gib {
                self.sustained_rss_seconds + elapsed
            } else {
                0.
            };
        }
        self.peak_rss_bytes = self.peak_rss_bytes.max(process.rss);
        self.last_process = process;
        self.last_sample = uptime;
    }

    fn heavy(&self, cfg: &config::Config) -> bool {
        self.sustained_cpu_seconds.max(self.sustained_rss_seconds) >= cfg.suggest_min_seconds
    }
}

fn same_execution(a: &host::Process, b: &host::Process) -> bool {
    a.start == b.start && a.exec_stack == b.exec_stack
}

impl Detector {
    pub fn scan(
        &mut self,
        db: &mut Connection,
        proc_root: &Path,
        config_dir: &Path,
        cfg: &config::Config,
    ) -> Fallible<()> {
        let now = Instant::now();
        if self.next_scan.is_some_and(|next| now < next) {
            return Ok(());
        }
        self.next_scan = Some(now + SCAN_INTERVAL);
        if self.boot_id.is_none() {
            let id = fs::read_to_string(proc_root.join("sys/kernel/random/boot_id"))?;
            self.boot_id = Some(id.trim().to_owned());
        }
        let boot_id = self.boot_id.as_deref().unwrap();
        let uptime: f64 = fs::read_to_string(proc_root.join("uptime"))?
            .split_whitespace()
            .next()
            .ok_or("missing process uptime")?
            .parse()?;
        // SAFETY: sysconf takes only a scalar selector.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let rules = config::heavy_rules(config_dir)?;
        let mut previous = std::mem::take(&mut self.tracked);
        let mut detected = Vec::new();
        for entry in fs::read_dir(proc_root)?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let Ok(Some(process)) = host::process(proc_root, pid) else {
                continue;
            };
            let mut track = match previous.remove(&pid) {
                Some(mut track) if same_execution(&track.last_process, &process) => {
                    track.sample(process, uptime, hz, cfg);
                    track
                }
                _ => Tracked::new(process, uptime),
            };
            if matches!(track.classification, Classification::Agent(_))
                || (matches!(track.classification, Classification::Pending) && track.heavy(cfg))
            {
                let proc_dir = proc_root.join(pid.to_string());
                if let Some(sample) = process_details(&proc_dir, &mut track, &rules) {
                    detected.push(sample);
                }
            }
            self.tracked.insert(pid, track);
        }
        if detected.is_empty() {
            return Ok(());
        }
        let tx = db.transaction()?;
        let wall = host::wall_time();
        for (process, peak) in detected {
            let Classification::Agent(command) = &self.tracked[&process.pid].classification else {
                unreachable!("only agent commands are recorded");
            };
            tx.execute(
                "INSERT INTO outside_processes VALUES (?,?,?,?,?,?,?,?)
                 ON CONFLICT (boot_id,pid,start_ticks) DO UPDATE SET
                    peak_rss_bytes=max(peak_rss_bytes,excluded.peak_rss_bytes),
                    cpu_seconds=max(cpu_seconds,excluded.cpu_seconds),
                    duration_seconds=max(duration_seconds,excluded.duration_seconds),
                    last_seen=max(last_seen,excluded.last_seen)
                 WHERE json_extract(command,'$.argv')=json_extract(excluded.command,'$.argv')
                   AND json_extract(command,'$.cwd')=json_extract(excluded.command,'$.cwd')",
                params![
                    boot_id,
                    process.pid,
                    i64::try_from(process.start)?,
                    serde_json::to_string(command)?,
                    i64::try_from(peak)?,
                    process.ticks as f64 / hz,
                    (uptime - process.start as f64 / hz).max(0.),
                    wall
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn read(dir: &File, name: &str) -> io::Result<Vec<u8>> {
    let mut file = File::from(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok(data)
}

fn outside_batch(cgroup: &str) -> bool {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .is_some_and(|path| {
            !path
                .split('/')
                .any(|group| group.starts_with("background-headroom") && group.ends_with(".slice"))
        })
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or_default()
}

fn agent_program(name: &str) -> bool {
    matches!(
        name,
        "claude"
            | "claude-code"
            | "codex"
            | "codex-cli"
            | "codex-code-mode"
            | "t3code"
            | "t3-code"
            | "t3-resource-monitor"
            | "hr"
            | "headroom"
    ) || name.starts_with("codex-x86_64-")
        || name.starts_with("codex-aarch64-")
        || name.starts_with("t3_code_beta")
}

fn script_entrypoint<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        match arg {
            "--" => return args.next(),
            "-r"
            | "--require"
            | "--import"
            | "--loader"
            | "--experimental-loader"
            | "-C"
            | "--conditions" => {
                args.next();
            }
            "-e" | "-p" | "--eval" | "--print" => return None,
            _ if !arg.starts_with('-') => return Some(arg),
            _ => {}
        }
    }
    None
}

fn agent_harness(argv: &[&str], executable: &str, process_name: &str) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let names = [basename(program), basename(executable), process_name];
    if names.into_iter().any(agent_program) {
        return true;
    }
    names
        .iter()
        .any(|name| matches!(*name, "node" | "nodejs" | "bun"))
        && script_entrypoint(args).is_some_and(|entry| {
            let entrypoint = basename(entry)
                .strip_suffix(".js")
                .unwrap_or(basename(entry));
            agent_program(entrypoint)
                || entry.contains("/@anthropic-ai/claude-code/")
                || entry.contains("/@openai/codex/")
                || entry.contains("/t3code/")
        })
}

fn agent_environment(env: &[u8]) -> bool {
    let mut marked = false;
    for item in env.split(|&byte| byte == 0) {
        if item.starts_with(b"HEADROOM_ACTIVE=") {
            return false;
        }
        marked |= [
            b"CLAUDECODE=".as_slice(),
            b"CODEX_THREAD_ID=",
            b"T3CODE_THREAD_ID=",
        ]
        .iter()
        .any(|prefix| {
            item.strip_prefix(*prefix)
                .is_some_and(|value| !value.is_empty())
        });
    }
    marked
}

fn process_details(
    proc_dir: &Path,
    track: &mut Tracked,
    rules: &config::HeavyRules,
) -> Option<(host::Process, u64)> {
    // Anchor the UID check and subsequent reads to one process directory.
    let dir = File::open(proc_dir).ok()?;
    if dir.metadata().ok()?.uid() != rustix::process::getuid().as_raw() {
        return None;
    }
    let process = &track.last_process;
    let cgroup = read(&dir, "cgroup").ok()?;
    if !outside_batch(std::str::from_utf8(&cgroup).ok()?) {
        track.classification = Classification::Ignored;
        return None;
    }
    if matches!(track.classification, Classification::Pending) {
        let command = process_command(&dir, process, rules);
        track.classification = match command {
            Some(command) => Classification::Agent(command),
            None => Classification::Ignored,
        };
    }
    let current = host::process_stat(process.pid, &read(&dir, "stat").ok()?).ok()??;
    if !matches!(track.classification, Classification::Agent(_))
        || !same_execution(process, &current)
    {
        return None;
    }
    let peak = read(&dir, "status")
        .ok()
        .and_then(|data| {
            std::str::from_utf8(&data).ok()?.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .unwrap_or_default()
        .saturating_mul(1024);
    track.peak_rss_bytes = peak.max(current.rss).max(track.peak_rss_bytes);
    Some((current, track.peak_rss_bytes))
}

fn process_command(
    dir: &File,
    process: &host::Process,
    rules: &config::HeavyRules,
) -> Option<ObservedCommand> {
    let data = read(dir, "cmdline").ok()?;
    let argv: Vec<_> = std::str::from_utf8(&data)
        .ok()?
        .strip_suffix('\0')?
        .split('\0')
        .collect();
    if argv.first().is_none_or(|program| program.is_empty()) {
        return None;
    }
    let executable = readlinkat(dir, "exe", Vec::new()).ok();
    if agent_harness(
        &argv,
        executable
            .as_ref()
            .and_then(|path| path.to_str().ok())
            .unwrap_or_default(),
        &process.name,
    ) {
        return None;
    }
    let env = read(dir, "environ").ok()?;
    if !agent_environment(&env) {
        return None;
    }
    let cwd = readlinkat(dir, "cwd", Vec::new())
        .ok()?
        .into_string()
        .ok()?;
    if !Path::new(&cwd).is_absolute() || cwd.ends_with(" (deleted)") {
        return None;
    }
    let matched_env = rules.matched_environment(|key, value| {
        env.split(|&byte| byte == 0).any(|item| {
            item.strip_prefix(key.as_bytes())
                .and_then(|tail| tail.strip_prefix(b"="))
                == Some(value.as_bytes())
        })
    });
    Some(ObservedCommand {
        argv: argv.into_iter().map(str::to_owned).collect(),
        repo: config::RepositoryScope::resolve(Path::new(&cwd)),
        cwd,
        matched_env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_job_and_harness_processes() {
        assert!(agent_environment(b"PATH=/bin\0CLAUDECODE=1\0"));
        assert!(agent_environment(b"CODEX_THREAD_ID=123\0"));
        assert!(agent_environment(b"T3CODE_THREAD_ID=123\0"));
        assert!(!agent_environment(b"CODEX_THREAD_ID=\0"));
        assert!(!agent_environment(b"NOT_CLAUDECODE=1\0"));
        assert!(!agent_environment(
            b"T3CODE_THREAD_ID=123\0HEADROOM_ACTIVE=1\0"
        ));
        assert!(outside_batch("0::/user.slice/session-1.scope\n"));
        assert!(!outside_batch(
            "0::/user.slice/background.slice/background-headroomfoo.slice/hrfoo-job-4.service\n"
        ));
        assert!(agent_harness(&["/tools/codex", "exec"], "", "codex"));
        assert!(agent_harness(&["claude", "--print"], "", "claude"));
        assert!(agent_harness(
            &[
                "node",
                "--require",
                "preload",
                "/tools/@anthropic-ai/claude-code/cli.js"
            ],
            "",
            "node"
        ));
        assert!(agent_harness(
            &["node", "/tools/@openai/codex/bin/codex.js"],
            "",
            "node"
        ));
        assert!(!agent_harness(
            &["node", "render.js", "codex"],
            "/usr/bin/node",
            "node"
        ));
        assert!(!agent_harness(
            &["/repo/.venv/bin/python", "build.py"],
            "",
            "python"
        ));
    }

    #[test]
    fn heavy_requires_consecutive_cpu_or_rss_intervals() {
        let cfg = config::Config::default();
        let process = |ticks, rss| host::Process {
            pid: 10,
            start: 100,
            exec_stack: 10,
            name: "python".into(),
            ticks,
            rss,
        };
        let mut cpu = Tracked::new(process(0, 0), 20.);
        for (time, ticks, heavy) in [
            (25., 500, false),
            (30., 500, false),
            (35., 1000, false),
            (40., 1500, true),
        ] {
            cpu.sample(process(ticks, 0), time, 100., &cfg);
            assert_eq!(cpu.heavy(&cfg), heavy);
        }
        let mut rss = Tracked::new(process(0, 0), 20.);
        let big = 2 << 30;
        for (time, peak, heavy) in [
            (25., big, false),
            (30., big, false),
            (35., 0, false),
            (40., big, false),
            (45., big, false),
            (50., big, true),
        ] {
            rss.sample(process(0, peak), time, 100., &cfg);
            assert_eq!(rss.heavy(&cfg), heavy);
        }
        assert!(!same_execution(
            &cpu.last_process,
            &host::Process {
                exec_stack: 99,
                ..process(1500, 0)
            }
        ));
    }
}

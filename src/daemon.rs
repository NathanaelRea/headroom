use crate::{
    admission::{self, Decision, QuietWindow},
    config, control,
    db::{self, Fallible, Job},
    exec::{self, ResultRecord},
    host, outside_work,
    paths::{Executable, Paths, attempt_token},
    profile::Profile,
    proto::{self, Request, Response, Submission},
    systemd::{self, ManagerProxy},
    timeline::{self, SchedulerState},
    user_work,
};
use rusqlite::{Connection, params};
use std::{
    collections::{BTreeSet, HashMap},
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::UnixListener,
        },
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    task::JoinSet,
};

type Reply = mpsc::Sender<Response>;
type Identity = (u32, i64);

/// How long a per-rule runtime prediction is reused before rereading history.
const RUNTIME_CACHE_SECONDS: u64 = 30;

struct Caller {
    identity: Identity,
    streams: Option<Arc<[OwnedFd; 2]>>,
    reply: Reply,
}

enum Event {
    Request(Box<Request>, Reply, Option<Caller>),
    Acknowledged(i64),
    Disconnect(Reply),
    Launched(i64, Result<(), String>),
}

fn identity(pid: u32) -> io::Result<Option<Identity>> {
    let Some(process) = host::process(Path::new("/proc"), pid)? else {
        return Ok(None);
    };
    let Some(raw_pid) = rustix::process::Pid::from_raw(pid as i32) else {
        return Ok(None);
    };
    let fd = match rustix::process::pidfd_open(raw_pid, rustix::process::PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::SRCH) => return Ok(None),
        Err(rustix::io::Errno::NOSYS) => return Ok(Some((pid, process.start as i64))),
        Err(error) => return Err(error.into()),
    };
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll points to a single writable pollfd and fd stays open.
    match unsafe { libc::poll(&mut poll, 1, 0) } {
        0 => Ok(Some((pid, process.start as i64))),
        1 => Ok(None),
        _ => Err(io::Error::last_os_error()),
    }
}

fn crash_at(point: &str) {
    if cfg!(debug_assertions)
        && env::var_os("HEADROOM_TEST_CRASH_AT").is_some_and(|value| value == point)
    {
        // SIGKILL preserves exactly the durable state at this boundary.
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn listener(paths: &Paths) -> Fallible<UnixListener> {
    if env::var("LISTEN_PID").ok().and_then(|pid| pid.parse().ok()) == Some(std::process::id())
        && let Ok(count) = env::var("LISTEN_FDS")
        && count != "0"
    {
        if count != "1" {
            return Err("expected exactly one activated listen fd".into());
        }
        // systemd passes its first socket at fd 3 and transfers ownership to this process.
        let listener = unsafe { UnixListener::from_raw_fd(3) };
        rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::CLOEXEC)?;
        return Ok(listener);
    }
    fs::set_permissions(&paths.runtime, fs::Permissions::from_mode(0o700))?;
    match fs::remove_file(paths.socket()) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(paths.socket())?;
    fs::set_permissions(paths.socket(), fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn connection(socket: tokio::net::UnixStream, requests: mpsc::Sender<Event>) -> Fallible<()> {
    let (stream, request, peer, fds) = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let stream = socket.into_std()?;
        proto::check_peer(&stream)?;
        let peer = rustix::net::sockopt::socket_peercred(&stream)?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let (request, fds) = proto::receive(&stream)?;
        stream.set_nonblocking(true)?;
        Ok((stream, request, peer, fds))
    })
    .await??;
    let mut socket = tokio::net::UnixStream::from_std(stream)?;
    let (tx, mut rx) = mpsc::channel(16);
    let submission = matches!(&request, Request::Submit { .. });
    let blocking = matches!(&request, Request::Submit { job } if job.blocking)
        || matches!(&request, Request::Attach { .. });
    let caller = if blocking {
        let pid = peer.pid.as_raw_nonzero().get() as u32;
        Some(Caller {
            identity: identity(pid)?.ok_or("blocking caller exited")?,
            streams: Some(Arc::new(
                fds.try_into()
                    .map_err(|_| "expected stdout and stderr descriptors")?,
            )),
            reply: tx.clone(),
        })
    } else {
        None
    };
    requests
        .send(Event::Request(Box::new(request), tx.clone(), caller))
        .await?;
    let result: io::Result<()> = async {
        let mut byte = [0];
        loop {
            let response = tokio::select! {
                _ = socket.read(&mut byte) => break,
                response = rx.recv() => match response {
                    Some(response) => response,
                    None => break,
                },
            };
            let terminal = matches!(response, Response::Exit { .. } | Response::Error { .. });
            let body = serde_json::to_vec(&response)?;
            tokio::time::timeout(Duration::from_secs(5), async {
                socket.write_all(&(body.len() as u32).to_be_bytes()).await?;
                socket.write_all(&body).await
            })
            .await??;
            if let Response::Submitted { id } = response {
                requests
                    .send(Event::Acknowledged(id))
                    .await
                    .map_err(io::Error::other)?;
            }
            if !blocking || terminal {
                break;
            }
        }
        Ok(())
    }
    .await;
    drop(rx);
    if blocking || submission {
        requests.send(Event::Disconnect(tx)).await?;
    }
    Ok(result?)
}

#[derive(Clone, Copy)]
struct Reading {
    wall: f64,
    clock: Instant,
    ticks: host::CpuTicks,
    batch: Option<host::CpuStat>,
}

#[derive(Clone, Copy, Default)]
struct Backlog {
    slots: bool,
    admission: bool,
}

type ActivityStamp = (String, String, String, String);

#[derive(Default)]
struct ActivityChanges {
    events: Vec<&'static str>,
    generation_changed: bool,
}

impl ActivityChanges {
    fn since(before: Option<&str>, current: &ActivityStamp) -> Self {
        let Some(before) =
            before.and_then(|stamp| serde_json::from_str::<ActivityStamp>(stamp).ok())
        else {
            return Self::default();
        };
        Self {
            events: [
                ("foreground", before.1 != current.1),
                ("hold", before.2 != current.2),
                ("reservation", before.3 != current.3),
            ]
            .into_iter()
            .filter_map(|(kind, changed)| changed.then_some(kind))
            .collect(),
            generation_changed: before.0 != current.0,
        }
    }

    fn reason(&self, outside_cpu: bool) -> Option<&'static str> {
        Some(match self.events.first().copied() {
            Some("foreground") => "foreground activity",
            Some("hold") => "a manual hold",
            Some("reservation") => "a user reservation",
            _ if outside_cpu => "outside load",
            _ if self.generation_changed => "workstation activity",
            _ => return None,
        })
    }
}

struct Usage {
    previous: Reading,
    backlog: Backlog,
    opening: Option<f64>,
    total: f64,
    busy: f64,
    seconds: f64,
    low: f64,
    low_slots: f64,
    low_admission: f64,
    low_backlog: f64,
    profile: Profile,
    profile_elapsed: f64,
    profile_cpu_seconds: Option<f64>,
    rss_total: u64,
    rss_samples: u64,
    rss_peak: Option<u64>,
    prelaunch: Option<f64>,
    cpu_max: Option<String>,
    throttle_start: Option<u64>,
    quiet: Option<QuietUsage>,
}

struct QuietUsage {
    limit: f64,
    allowed: usize,
    initial: Option<(f64, f64)>,
    previous: Option<(f64, f64)>,
    latest: Option<(f64, f64)>,
    max: Option<f64>,
    busy_seconds: f64,
    child_counts: Vec<usize>,
}

impl QuietUsage {
    fn sample(&mut self, wall: f64, ticks: host::CpuTicks, batch: Option<u64>, final_sample: bool) {
        // SAFETY: sysconf takes only this selector.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let Some(batch) = batch else { return };
        let outside = ticks.0.saturating_sub(ticks.1) as f64 / hz - batch as f64 / 1e6;
        self.initial.get_or_insert((wall, outside));
        self.latest = Some((wall, outside));
        let (then, old) = *self.previous.get_or_insert((wall, outside));
        let seconds = wall - then;
        if seconds >= 1.95 || (final_sample && seconds >= 1.0) {
            let load = ((outside - old) / seconds).max(0.0);
            self.max = Some(self.max.unwrap_or_default().max(load));
            if load > self.limit {
                self.busy_seconds += seconds;
            }
            self.previous = Some((wall, outside));
        }
    }

    fn diagnostics(
        &self,
        events: &[&str],
        changed: bool,
        gone: bool,
        outside_disturbed: bool,
    ) -> serde_json::Value {
        let mut reasons = Vec::new();
        if outside_disturbed || self.busy_seconds > 0.0 {
            reasons.push("outside_cpu");
        }
        reasons.extend_from_slice(events);
        if changed && events.is_empty() {
            reasons.push("activity_changed");
        }
        let average = self
            .initial
            .zip(self.latest)
            .and_then(|((start, before), (end, after))| {
                (end > start).then(|| ((after - before) / (end - start)).max(0.0))
            });
        let mut info = serde_json::json!({
            "outside_cpu_limit": self.limit, "allowed_cpus_at_launch": self.allowed,
            "max_outside_cpus": self.max, "average_outside_cpus": average,
            "outside_busy_seconds": self.busy_seconds, "observed_child_cpu_counts": self.child_counts,
            "activity_events": events, "disturbance_reasons": reasons,
        });
        if gone {
            info["client_disappeared"] = true.into();
        }
        info
    }
}

impl Usage {
    fn interval(&mut self, ticks: host::CpuTicks, seconds: f64) {
        if seconds <= 0.0 {
            return;
        }
        if let Some((total, busy)) = host::interval_ticks(self.previous.ticks, ticks) {
            let percent = 100.0 * busy as f64 / total as f64;
            self.opening.get_or_insert(percent);
            self.total += total as f64;
            self.busy += busy as f64;
            self.seconds += seconds;
            if percent < 50.0 {
                self.low += seconds;
                if self.backlog.slots {
                    self.low_slots += seconds;
                }
                if self.backlog.admission {
                    self.low_admission += seconds;
                }
                if self.backlog.slots || self.backlog.admission {
                    self.low_backlog += seconds;
                }
            }
        }
    }

    fn fields(&self, throttle_end: Option<u64>) -> serde_json::Value {
        let ratio = |value, total| (total > 0.0).then(|| 100.0 * value / total);
        serde_json::json!({
            "opening_host_pct": self.opening, "host_pct": ratio(self.busy, self.total),
            "time_under_50_pct": ratio(self.low, self.seconds),
            "low_host_seconds": self.low, "low_queue_known_seconds": self.low,
            "low_with_slot_queue_seconds": self.low_slots,
            "low_with_admission_wait_seconds": self.low_admission,
            "low_with_backlog_seconds": self.low_backlog,
            "backlog_pct_of_low": ratio(self.low_backlog, self.low),
            "mean_rss_bytes": (self.rss_samples > 0).then(|| self.rss_total as f64 / self.rss_samples as f64),
            "rss_samples": self.rss_samples, "sampled_tree_peak_rss_bytes": self.rss_peak,
            "prelaunch_host_pct": self.prelaunch, "cpu_max_at_start": self.cpu_max,
            "service_throttled_periods": throttle_end.zip(self.throttle_start)
                .and_then(|(end, start)| end.checked_sub(start)),
        })
    }
}

struct Daemon<'a> {
    paths: Arc<Paths>,
    executable: Executable,
    db: Connection,
    manager: ManagerProxy<'a>,
    waiters: Vec<(i64, Reply)>,
    callers: HashMap<i64, Caller>,
    unacknowledged: HashMap<i64, Reply>,
    config: config::Config,
    batch: PathBuf,
    cpus: BTreeSet<usize>,
    topology: host::CpuTopology,
    started: Instant,
    quiet_windows: HashMap<i64, QuietWindow>,
    /// Per-rule runtime predictions, refreshed every `RUNTIME_CACHE_SECONDS`.
    runtimes: HashMap<String, (Instant, Option<f64>)>,
    events: mpsc::Sender<Event>,
    pending_launches: BTreeSet<i64>,
    stop_after_launch: BTreeSet<i64>,
    disturbance_stops: BTreeSet<i64>,
    snapshot: Option<(host::HostSnapshot, Reading)>,
    host_interval_pct: Option<f64>,
    pending_timeline: Option<(Reading, SchedulerState)>,
    last_timeline: Option<Instant>,
    outside: admission::OutsideUsage,
    outside_detector: outside_work::Detector,
    handoff: user_work::Handoff,
    usage: HashMap<i64, Usage>,
}

impl Daemon<'_> {
    fn ingest(&mut self) -> Fallible<()> {
        for file in fs::read_dir(self.paths.state.join("results"))? {
            let file = file?.path();
            if file.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = file
                .file_stem()
                .and_then(|name| name.to_str()?.parse::<i64>().ok())
            else {
                continue;
            };
            // A fast unit may record an exit before its systemd start result arrives.
            if self.pending_launches.contains(&id) {
                continue;
            }
            let record: ResultRecord = match fs::read(&file)
                .map_err(Box::<dyn std::error::Error>::from)
                .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
            {
                Ok(record) => record,
                Err(error) => {
                    eprintln!("hr: {}: {error}", file.display());
                    continue;
                }
            };
            let Some(job) = db::job(&self.db, id)? else {
                continue;
            };
            crash_at("after-unit-exit");
            if job.finished() || job.state == "waiting" {
                // Requeue commits before unlinking the previous attempt's result.
                fs::remove_file(file)?;
                continue;
            }
            self.finish_attempt(&job, &record)?;
            fs::remove_file(file)?;
        }
        let mut finished = Vec::new();
        for (&id, caller) in &self.callers {
            if let Some(job) = db::job(&self.db, id)?
                && job.finished()
            {
                Self::send_exit(&caller.reply, &job);
                finished.push(id);
            }
        }
        for id in finished {
            self.callers.remove(&id);
        }
        let mut pending = Vec::new();
        for (id, reply) in self.waiters.drain(..) {
            if reply.is_closed() {
                continue;
            }
            if let Some(code) = db::job(&self.db, id)?.and_then(|job| job.exit_code) {
                let _ = reply.try_send(Response::Exit { code });
            } else {
                pending.push((id, reply));
            }
        }
        self.waiters = pending;
        Ok(())
    }

    fn finish_attempt(&mut self, job: &Job, record: &ResultRecord) -> Fallible<()> {
        self.disturbance_stops.remove(&job.id);
        let reason = self.finish_usage(job, record)?;
        let mut code = if job.caller_gone { 125 } else { record.code() };
        let mut outcome = if job.caller_gone {
            "caller_gone"
        } else {
            &record.service_result
        };
        let killed_for_disturbance = job.disturbance_reason.is_some()
            && record.exit_kind == "killed"
            && record.code() == 128 + libc::SIGKILL
            && record.service_result != "oom-kill";
        let mut cap_message = None;
        if let Some(reason) = reason
            && !job.caller_gone
            && !job.cancel_requested
            && job.error_message.is_none()
            && (code == 0 || killed_for_disturbance)
        {
            let limit = self.config.quiet_max_attempts;
            if job.attempt < limit && self.retry_env_file(job.id).try_exists()? {
                db::requeue(&mut self.db, job, &reason, record)?;
                self.quiet_windows.remove(&job.id);
                self.attempt_message(
                    job,
                    format!(
                        "timing disturbed by {reason}; rerunning when the machine is quiet (attempt {} of {limit})",
                        job.attempt + 1
                    ),
                );
                crash_at("after-requeue");
                return Ok(());
            }
            let why = if job.attempt >= limit {
                let attempts = if job.attempt == 1 {
                    "attempt"
                } else {
                    "attempts"
                };
                format!("no quiet result after {} {attempts}", job.attempt)
            } else {
                "retry payload is unavailable".into()
            };
            let message = format!("timing disturbed by {reason}; {why}");
            cap_message = Some(message);
            code = 75;
            outcome = "disturbed";
        }
        // The launch failed before _exec consumed the payload.
        let state = if job.error_message.is_some() && self.env_file(job.id).exists() {
            "interrupted"
        } else {
            "done"
        };
        db::finish(
            &mut self.db,
            job.id,
            state,
            outcome,
            code,
            Some(record),
            cap_message.as_deref(),
        )?;
        self.discard_env(job.id);
        if !job.blocking
            && let Some(message) = cap_message
        {
            self.attempt_message(job, message);
        }
        Ok(())
    }

    fn attempt_message(&self, job: &Job, message: String) {
        if job.blocking {
            if let Some(caller) = self.callers.get(&job.id) {
                let _ = caller.reply.try_send(Response::Message { message });
            }
        } else if let Err(error) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&job.log_path)
            .and_then(|mut log| writeln!(log, "headroom: {message}"))
        {
            eprintln!("hr: job {} log: {error}", job.id);
        }
    }

    fn send_exit(reply: &Reply, job: &Job) {
        if let Some(message) = &job.error_message {
            let _ = reply.try_send(Response::Message {
                message: message.clone(),
            });
        }
        let _ = reply.try_send(Response::Exit {
            code: job.exit_code.unwrap_or(1),
        });
    }

    fn activity_stamp(&self) -> Fallible<ActivityStamp> {
        let marks = control::activity_marks(&self.paths.control)?;
        Ok((
            control::generation(&self.paths.control)?,
            marks.foreground,
            marks.hold,
            marks.reservation,
        ))
    }

    fn backlog(&self) -> Fallible<Backlog> {
        Ok(self.db.query_row(
            "SELECT coalesce(max(wait_category IS 'max_parallel'),0),
                    coalesce(max(wait_category IS NOT 'max_parallel'),0)
             FROM jobs WHERE state='waiting'",
            [],
            |row| {
                Ok(Backlog {
                    slots: row.get(0)?,
                    admission: row.get(1)?,
                })
            },
        )?)
    }

    fn start_usage(&mut self, job: &Job, prelaunch: Option<f64>) -> Fallible<()> {
        let Some(mut reading) = self.snapshot.as_ref().map(|(_, reading)| *reading) else {
            return Ok(());
        };
        reading.clock = Instant::now();
        reading.wall = host::wall_time();
        let batch = host::cpu_stat(&self.batch).ok();
        let mut quiet = job.quiet.then(|| QuietUsage {
            limit: self.config.quiet_external_cpus,
            allowed: self.cpus.len(),
            initial: None,
            previous: None,
            latest: None,
            max: None,
            busy_seconds: 0.0,
            child_counts: Vec::new(),
        });
        if let Some(quiet) = &mut quiet {
            quiet.sample(
                reading.wall,
                reading.ticks,
                batch.map(|stat| stat.usage_usec).or(Some(0)),
                false,
            );
        }
        let recovered = job.state == "running";
        let mut profile = if recovered {
            db::load_profile(&self.db, job.id, job.attempt)?.unwrap_or_default()
        } else {
            Profile::default()
        };
        profile.partial |= recovered;
        let profile_elapsed = if recovered {
            job.started
                .map_or(0.0, |started| (reading.wall - started).max(0.0))
                .max(
                    profile
                        .points
                        .last()
                        .map_or(0.0, |point| point.elapsed_seconds),
                )
        } else {
            0.0
        };
        let profile_cpu_seconds = if recovered {
            host::cpu_stat(&self.batch.join(self.paths.unit(job.id, job.attempt)))
                .ok()
                .map(|stat| stat.usage_usec as f64 / 1e6)
        } else {
            Some(0.0)
        };
        let usage = Usage {
            previous: reading,
            backlog: self.backlog()?,
            opening: None,
            total: 0.0,
            busy: 0.0,
            seconds: 0.0,
            low: 0.0,
            low_slots: 0.0,
            low_admission: 0.0,
            low_backlog: 0.0,
            profile,
            profile_elapsed,
            profile_cpu_seconds,
            rss_total: 0,
            rss_samples: 0,
            rss_peak: None,
            prelaunch,
            cpu_max: fs::read_to_string(self.batch.join("cpu.max"))
                .ok()
                .map(|text| text.trim().to_owned()),
            throttle_start: if self.batch.exists() {
                batch.and_then(|stat| stat.nr_throttled)
            } else {
                Some(0)
            },
            quiet,
        };
        // Keep the last checkpoint until a recovered job has a fresh interval.
        if job.state != "running" {
            Self::store_usage(&self.db, job.id, &usage, reading.batch)?;
        }
        self.usage.insert(job.id, usage);
        Ok(())
    }

    fn sample(&mut self) -> Fallible<()> {
        let proc_root = Path::new("/proc");
        let jobs = db::active(&self.db)?;
        // Sample job and host usage together. Use charged memory to avoid crediting
        // the same shared pages to multiple jobs.
        let job_non_file_bytes = if self.config.concurrent_spikes == 0 {
            Default::default()
        } else {
            jobs.iter()
                .filter(|job| job.state == "running")
                .filter_map(|job| {
                    let group = self.batch.join(self.paths.unit(job.id, job.attempt));
                    Some(((job.id, job.attempt), host::cgroup_non_file(&group).ok()?))
                })
                .collect()
        };
        let (mut snapshot, ticks) = host::HostSnapshot::read_with_ticks(
            proc_root,
            Path::new("/sys/fs/cgroup"),
            &self.batch,
        )?;
        let reading = Reading {
            wall: host::wall_time(),
            clock: Instant::now(),
            ticks,
            batch: host::cpu_stat(&self.batch).ok(),
        };
        let percent = |before| {
            host::interval_ticks(before, ticks)
                .map(|(total, busy)| 100.0 * busy as f64 / total as f64)
        };
        self.host_interval_pct = self
            .snapshot
            .as_ref()
            .and_then(|(_, before)| percent(before.ticks));
        snapshot.job_non_file_bytes = job_non_file_bytes;
        self.snapshot = Some((snapshot, reading));
        for job in jobs {
            if job.state != "running" {
                continue;
            }
            if !self.usage.contains_key(&job.id) {
                self.start_usage(&job, None)?;
                continue;
            }
            let usage = self.usage.get_mut(&job.id).unwrap();
            let duration = reading
                .clock
                .saturating_duration_since(usage.previous.clock)
                .as_secs_f64();
            usage.interval(ticks, duration);
            usage.previous = reading;
            let group = self.batch.join(self.paths.unit(job.id, job.attempt));
            let quiet_due = usage.quiet.as_ref().is_some_and(|quiet| {
                quiet
                    .previous
                    .is_none_or(|(then, _)| reading.wall - then >= 1.95)
            });
            let mut profile_rss = None;
            if let Ok(processes) = host::cgroup_tree_processes(proc_root, &group)
                && !processes.is_empty()
            {
                let rss = processes.values().map(|process| process.rss).sum::<u64>();
                profile_rss = Some(rss);
                usage.rss_total += rss;
                usage.rss_samples += 1;
                usage.rss_peak = Some(usage.rss_peak.unwrap_or_default().max(rss));
                if quiet_due
                    && let Some(quiet) = &mut usage.quiet
                    && let Some((&pid, _)) = processes
                        .iter()
                        .find(|(_, process)| !processes.contains_key(&process.parent))
                    && let Ok(cpus) = host::sched_getaffinity(pid as libc::pid_t)
                    && !quiet.child_counts.contains(&cpus.len())
                {
                    quiet.child_counts.push(cpus.len());
                }
            }
            if let Some(quiet) = &mut usage.quiet {
                quiet.sample(
                    reading.wall,
                    ticks,
                    reading.batch.map(|stat| stat.usage_usec),
                    false,
                );
            }
            let cpu = host::cpu_stat(&group)
                .ok()
                .map(|stat| stat.usage_usec as f64 / 1e6);
            let duration = if usage.profile_elapsed == 0.0 {
                job.started
                    .map_or(duration, |started| (reading.wall - started).max(0.0))
            } else {
                duration
            };
            usage.profile_elapsed += duration;
            let delta = cpu
                .zip(usage.profile_cpu_seconds)
                .and_then(|(now, before)| (now >= before).then_some(now - before));
            usage.profile_cpu_seconds = cpu;
            usage.profile.partial |= profile_rss.is_none() || delta.is_none();
            usage
                .profile
                .observe(usage.profile_elapsed, duration, profile_rss, delta);
            let tx = self.db.transaction()?;
            db::checkpoint_profile(&tx, job.id, job.attempt, &usage.profile)?;
            Self::store_usage(&tx, job.id, usage, reading.batch)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn store_usage(
        db: &Connection,
        id: i64,
        usage: &Usage,
        batch: Option<host::CpuStat>,
    ) -> Fallible<()> {
        let mut fields = usage.fields(batch.and_then(|stat| stat.nr_throttled));
        let outside_disturbed = usage
            .quiet
            .as_ref()
            .is_some_and(|quiet| quiet.busy_seconds > 0.0);
        if let Some(quiet) = &usage.quiet {
            fields["quiet_diagnostics"] = quiet.diagnostics(&[], false, false, outside_disturbed);
        }
        db.execute(
            "UPDATE jobs SET measurement=?,disturbed=disturbed OR ? WHERE id=?",
            params![fields.to_string(), outside_disturbed, id],
        )?;
        Ok(())
    }

    fn finish_usage(&mut self, job: &Job, record: &ResultRecord) -> Fallible<Option<String>> {
        let existing: String =
            self.db
                .query_row("SELECT measurement FROM jobs WHERE id=?", [job.id], |row| {
                    row.get(0)
                })?;
        let mut usage = self.usage.remove(&job.id);
        if let Some(started) = job.started {
            let runtime = (record.finished.unwrap_or_else(host::wall_time) - started).max(0.0);
            if let Some(usage) = &mut usage {
                let cpu = record
                    .job_cpu_seconds
                    .zip(usage.profile_cpu_seconds)
                    .and_then(|(now, before)| (now >= before).then_some(now - before));
                let duration = runtime - usage.profile_elapsed;
                usage.profile.partial |= duration > 0.0 && cpu.is_none();
                usage.profile.observe(runtime, duration, None, cpu);
                db::checkpoint_profile(&self.db, job.id, job.attempt, &usage.profile)?;
            } else {
                let mut profile =
                    db::load_profile(&self.db, job.id, job.attempt)?.unwrap_or_default();
                profile.partial = true;
                db::checkpoint_profile(&self.db, job.id, job.attempt, &profile)?;
            }
        }
        if let Some(usage) = &mut usage
            && let Some((wall, ticks)) = record.finished.zip(record.host_ticks)
            && wall >= usage.previous.wall
        {
            usage.interval(ticks, wall - usage.previous.wall);
            if let Some(quiet) = &mut usage.quiet {
                quiet.sample(wall, ticks, record.batch_usage_usec, true);
            }
        }
        let saved: serde_json::Value = serde_json::from_str(&existing)?;
        let mut fields = usage
            .as_ref()
            .filter(|usage| usage.seconds > 0.0)
            .map_or_else(
                || saved.clone(),
                |usage| usage.fields(record.batch_throttled),
            );
        for field in ["prelaunch_host_pct", "cpu_max_at_start"] {
            if fields[field].is_null() && !saved[field].is_null() {
                fields[field] = saved[field].clone();
            }
        }
        if fields["cpu_max_at_start"].is_null() {
            fields["cpu_max_at_start"] = record.batch_cpu_max.clone().into();
        }
        let mut reason = job.disturbance_reason.clone();
        if job.quiet {
            let changes =
                ActivityChanges::since(job.activity_generation.as_deref(), &self.activity_stamp()?);
            let outside_disturbed = saved["quiet_diagnostics"]["outside_busy_seconds"]
                .as_f64()
                .is_some_and(|seconds| seconds > 0.0);
            let fallback = QuietUsage {
                limit: self.config.quiet_external_cpus,
                allowed: self.cpus.len(),
                initial: None,
                previous: None,
                latest: None,
                max: None,
                busy_seconds: 0.0,
                child_counts: Vec::new(),
            };
            let mut info = usage
                .as_ref()
                .and_then(|usage| usage.quiet.as_ref())
                .unwrap_or(&fallback)
                .diagnostics(
                    &changes.events,
                    changes.generation_changed,
                    job.caller_gone,
                    outside_disturbed,
                );
            if usage.is_none() && saved["quiet_diagnostics"].is_object() {
                for field in [
                    "outside_cpu_limit",
                    "allowed_cpus_at_launch",
                    "max_outside_cpus",
                    "average_outside_cpus",
                    "outside_busy_seconds",
                    "observed_child_cpu_counts",
                ] {
                    info[field] = saved["quiet_diagnostics"][field].clone();
                }
            }
            if reason.is_none() {
                reason = changes
                    .reason(
                        outside_disturbed
                            || info["outside_busy_seconds"]
                                .as_f64()
                                .is_some_and(|seconds| seconds > 0.0),
                    )
                    .map(str::to_owned);
            }
            fields["quiet_diagnostics"] = info;
        }
        self.db.execute(
            "UPDATE jobs SET measurement=?,disturbed=? WHERE id=?",
            params![fields.to_string(), reason.is_some(), job.id],
        )?;
        Ok(reason)
    }

    fn env_file(&self, id: i64) -> PathBuf {
        self.paths.runtime.join("env").join(id.to_string())
    }

    fn retry_env_file(&self, id: i64) -> PathBuf {
        self.env_file(id).with_extension("retry")
    }

    fn prepare_env(&self, job: &Job) -> io::Result<()> {
        if job.quiet {
            // _exec consumes its launch link as usual. Keep a second link to the
            // private payload until the quiet submission reaches a terminal state.
            let launch = self.env_file(job.id);
            let retry = self.retry_env_file(job.id);
            if !retry.try_exists()? {
                fs::hard_link(launch, retry)?;
            } else if !launch.try_exists()? {
                fs::hard_link(retry, launch)?;
            }
        }
        Ok(())
    }

    fn discard_env(&self, id: i64) {
        let _ = fs::remove_file(self.env_file(id));
        let _ = fs::remove_file(self.retry_env_file(id));
    }

    async fn recover(&mut self) -> Fallible<()> {
        let units = systemd::units(&self.manager, &self.paths).await?;
        self.ingest()?;
        let jobs = db::jobs(&self.db, None)?;
        for unit in &units {
            if !jobs
                .iter()
                .any(|job| self.paths.unit(job.id, job.attempt) == *unit)
            {
                eprintln!("hr: unknown systemd unit {unit}");
            }
        }
        for job in jobs {
            if job.finished() {
                self.discard_env(job.id);
            }
            if matches!(job.state.as_str(), "launching" | "running") {
                if units.contains(&self.paths.unit(job.id, job.attempt)) {
                    self.running(job.id)?;
                } else {
                    let code = if job.caller_gone { 125 } else { 1 };
                    db::finish(
                        &mut self.db,
                        job.id,
                        "interrupted",
                        "interrupted",
                        code,
                        None,
                        None,
                    )?;
                    self.discard_env(job.id);
                }
            }
        }
        Ok(())
    }

    fn running(&self, id: i64) -> Fallible<()> {
        self.db.execute("UPDATE jobs SET state='running',started=coalesce(started,unixepoch('subsec')) WHERE id=?", [id])?;
        Ok(())
    }

    fn submit(&mut self, job: Submission, caller: Option<Identity>) -> Fallible<Response> {
        if job.payload.argv.first().is_none_or(String::is_empty)
            || !Path::new(&job.cwd).is_absolute()
            || !job.memory_gib.is_finite()
            || job.memory_gib <= 0.0
            || job
                .steady_time_fraction
                .is_some_and(|n| !config::valid_steady_time_fraction(n))
            || job
                .pin_cpu
                .is_some_and(|cpu| cpu >= 8192 && cpu != u32::MAX)
        {
            return Err("invalid submission".into());
        }
        let tx = self.db.transaction()?;
        let memory = crate::history_model::estimate(
            &tx,
            job.rule_id.as_deref(),
            job.memory_gib,
            job.steady_time_fraction
                .unwrap_or(self.config.steady_time_fraction),
        )?;
        let id = db::insert(&tx, &job, memory)?;
        let log = if job.blocking {
            String::new()
        } else {
            self.paths
                .state
                .join("logs")
                .join(format!("{id}.log"))
                .to_string_lossy()
                .into_owned()
        };
        let (pid, start) = caller.unzip();
        tx.execute(
            "UPDATE jobs SET log_path=?,client_pid=?,client_start=? WHERE id=?",
            params![log, pid, start, id],
        )?;
        let env = self.paths.runtime.join("env").join(id.to_string());
        // A crash before commit can leave a file for a still-unallocated ID.
        if env.exists() {
            fs::remove_file(&env)?;
        }
        exec::write_private(&env, &serde_json::to_vec(&job.payload)?)?;
        tx.commit()?;
        Ok(Response::Submitted { id })
    }

    fn launch(
        &mut self,
        mut job: Job,
        pin_cpu: Option<usize>,
        backfill_seconds: Option<f64>,
        stamp: &ActivityStamp,
    ) -> Fallible<()> {
        if let Err(error) = self.prepare_env(&job) {
            db::finish(
                &mut self.db,
                job.id,
                "interrupted",
                "interrupted",
                1,
                None,
                Some(&format!("could not prepare launch payload: {error}")),
            )?;
            self.discard_env(job.id);
            return Ok(());
        }
        job.pin_cpu = pin_cpu.map(|cpu| cpu as u32);
        let generation = job
            .quiet
            .then(|| serde_json::to_string(stamp))
            .transpose()?;
        let tx = self.db.transaction()?;
        db::wait_reason(&tx, job.id, None)?;
        tx.execute(
            "UPDATE jobs SET state='launching',pin_cpu=?,activity_generation=?,backfill_seconds=?,started=unixepoch('subsec') WHERE id=?",
            params![job.pin_cpu, generation, backfill_seconds, job.id],
        )?;
        tx.commit()?;
        crash_at("after-launching-write");
        let prelaunch = job.wait_category.as_ref().and(self.host_interval_pct);
        self.start_usage(&job, prelaunch)?;
        self.pending_launches.insert(job.id);
        let streams = self.callers.get_mut(&job.id).and_then(|caller| {
            if job.quiet {
                caller.streams.clone()
            } else {
                caller.streams.take()
            }
        });
        let bus = self.manager.inner().connection().clone();
        let paths = self.paths.clone();
        let executable = self.executable.clone();
        let factor = self.config.memory_high_factor;
        let events = self.events.clone();
        tokio::spawn(async move {
            let id = job.id;
            let result = match ManagerProxy::new(&bus).await {
                Ok(manager) => systemd::launch(
                    &manager,
                    &paths,
                    &executable,
                    &job,
                    factor,
                    streams
                        .as_deref()
                        .map(|[out, err]| [out.as_fd(), err.as_fd()]),
                )
                .await
                .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = events.send(Event::Launched(id, result)).await;
        });
        Ok(())
    }

    async fn launched(&mut self, id: i64, result: Result<(), String>) -> Fallible<()> {
        self.pending_launches.remove(&id);
        let stop = self.stop_after_launch.remove(&id);
        if let Err(error) = &result {
            eprintln!("hr: launch {id}: {error}");
            self.db.execute(
                "UPDATE jobs SET error_message=? WHERE id=?",
                params![error, id],
            )?;
        }
        self.ingest()?;
        let job = self.require_job(id)?;
        if job.finished() || job.state == "waiting" {
            return Ok(());
        }
        if result.is_err() {
            // A timeout can leave a unit running. Keep tracking that unit.
            if !systemd::units(&self.manager, &self.paths)
                .await?
                .contains(&self.paths.unit(id, job.attempt))
            {
                self.ingest()?;
                self.usage.remove(&id);
                let code = if job.caller_gone { 125 } else { 1 };
                db::finish(
                    &mut self.db,
                    id,
                    "interrupted",
                    "interrupted",
                    code,
                    None,
                    None,
                )?;
                self.discard_env(id);
                return Ok(());
            }
        }
        self.running(id)?;
        if let Some(usage) = self.usage.get_mut(&id) {
            if usage.cpu_max.is_none() {
                usage.cpu_max = fs::read_to_string(self.batch.join("cpu.max"))
                    .ok()
                    .map(|text| text.trim().to_owned());
            }
            if usage.throttle_start.is_none() {
                usage.throttle_start = host::cpu_stat(&self.batch)
                    .ok()
                    .and_then(|stat| stat.nr_throttled);
            }
        }
        if stop {
            self.stop_running(&job).await?;
        } else if let Some(caller) = self.callers.get(&id) {
            let _ = caller.reply.try_send(Response::Running);
        }
        Ok(())
    }

    async fn stop_running(&mut self, job: &Job) -> Fallible<()> {
        if self.pending_launches.contains(&job.id) {
            self.stop_after_launch.insert(job.id);
        } else if let Err(error) = self
            .manager
            .stop_unit(&self.paths.unit(job.id, job.attempt), "replace")
            .await
        {
            self.ingest()?;
            if !self.require_job(job.id)?.finished() {
                return Err(error.into());
            }
        }
        Ok(())
    }

    async fn caller_gone(&mut self, job: Job) -> Fallible<()> {
        self.callers.remove(&job.id);
        self.quiet_windows.remove(&job.id);
        if job.state == "waiting" {
            db::finish(
                &mut self.db,
                job.id,
                "canceled",
                "canceled_before_launch",
                125,
                None,
                None,
            )?;
            self.discard_env(job.id);
        } else {
            self.db.execute(
                "UPDATE jobs SET caller_gone=1 WHERE id=? AND NOT caller_gone",
                [job.id],
            )?;
            if let Err(error) = self.stop_running(&job).await {
                eprintln!("hr: stop {}: {error}", job.id);
            }
        }
        Ok(())
    }

    async fn reap_callers(&mut self) -> Fallible<()> {
        for job in db::active(&self.db)? {
            if !job.blocking {
                continue;
            }
            let gone = if let Some(caller) = self.callers.get(&job.id) {
                caller.reply.is_closed()
            } else {
                self.started.elapsed() >= Duration::from_secs(10)
                    || match job.client_pid.zip(job.client_start) {
                        Some((pid, start)) => identity(pid)? != Some((pid, start)),
                        None => true,
                    }
            };
            if gone {
                self.caller_gone(job).await?;
            }
        }
        Ok(())
    }

    async fn stop_disturbed_runs(&mut self) -> Fallible<()> {
        for job in db::active(&self.db)? {
            if !job.quiet
                || job.state != "running"
                || job.caller_gone
                || job.cancel_requested
                || job.error_message.is_some()
                || self.disturbance_stops.contains(&job.id)
            {
                continue;
            }
            if job.disturbance_reason.is_none() {
                let changes = ActivityChanges::since(
                    job.activity_generation.as_deref(),
                    &self.activity_stamp()?,
                );
                let Some(reason) = changes.reason(job.disturbed) else {
                    continue;
                };
                self.db.execute(
                    "UPDATE jobs SET disturbance_reason=? WHERE id=?",
                    params![reason, job.id],
                )?;
            }
            // The main process may already have exited. Targeting it alone
            // leaves ExecStopPost free to record the result as systemd cleans
            // up the rest of the service cgroup.
            let unit = self.paths.unit(job.id, job.attempt);
            match self.manager.kill_unit(&unit, "main", libc::SIGKILL).await {
                Ok(()) => {
                    self.disturbance_stops.insert(job.id);
                }
                Err(error) => {
                    self.ingest()?;
                    if self.require_job(job.id)?.state == "running" {
                        eprintln!(
                            "hr: could not stop disturbed attempt for job {}: {error}",
                            job.id
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn request(&mut self, request: Request, reply: Reply, caller: Option<Caller>) {
        let wait_id = if let Request::Wait { id } = &request {
            Some(*id)
        } else {
            None
        };
        let result: Fallible<Option<Response>> = async {
            Ok(match request {
                Request::Submit { job } => {
                    let response =
                        self.submit(job, caller.as_ref().map(|caller| caller.identity))?;
                    if let Response::Submitted { id } = &response {
                        self.unacknowledged.insert(*id, reply.clone());
                        if let Some(caller) = caller {
                            self.callers.insert(*id, caller);
                        }
                    }
                    response
                }
                Request::Poke => {
                    self.ingest()?;
                    Response::Ok
                }
                Request::Attach { id } => {
                    let job = self.require_job(id)?;
                    let mut caller = caller.ok_or("missing caller identity")?;
                    if job.client_pid.zip(job.client_start) != Some(caller.identity) {
                        return Err("blocking caller identity does not match".into());
                    }
                    if job.finished() {
                        Self::send_exit(&reply, &job);
                        return Ok(None);
                    }
                    if job.state != "waiting" && !job.quiet {
                        caller.streams = None;
                    }
                    self.callers.insert(id, caller);
                    Response::Ok
                }
                Request::Wait { id } => {
                    let job = self.require_job(id)?;
                    if let Some(code) = job.exit_code {
                        Response::Exit { code }
                    } else {
                        return Ok(None);
                    }
                }
                Request::Cancel { id } => {
                    self.ingest()?;
                    let job = self.require_job(id)?;
                    if job.state == "waiting" {
                        db::finish(
                            &mut self.db,
                            id,
                            "canceled",
                            "canceled_before_launch",
                            125,
                            None,
                            None,
                        )?;
                        self.discard_env(id);
                        self.quiet_windows.remove(&id);
                    } else if !job.finished() {
                        self.db
                            .execute("UPDATE jobs SET cancel_requested=1 WHERE id=?", [id])?;
                        self.stop_running(&job).await?;
                    }
                    self.ingest()?;
                    Response::Ok
                }
            }
            .into())
        }
        .await;
        match result {
            Ok(None) => {
                if let Some(id) = wait_id {
                    self.waiters.push((id, reply));
                }
            }
            Ok(Some(response)) => {
                let _ = reply.try_send(response);
            }
            Err(error) => {
                let _ = reply.try_send(Response::Error {
                    message: error.to_string(),
                });
            }
        }
    }

    fn require_job(&self, id: i64) -> Fallible<Job> {
        db::job(&self.db, id)?.ok_or_else(|| format!("unknown job {id}").into())
    }

    fn predicted_runtime(&mut self, rule_id: Option<&str>) -> Fallible<Option<f64>> {
        let Some(rule_id) = rule_id else {
            return Ok(None);
        };
        if let Some((at, runtime)) = self.runtimes.get(rule_id)
            && at.elapsed() < Duration::from_secs(RUNTIME_CACHE_SECONDS)
        {
            return Ok(*runtime);
        }
        let runtime = crate::history_model::predicted_runtime(&self.db, rule_id)?;
        self.runtimes
            .insert(rule_id.to_owned(), (Instant::now(), runtime));
        Ok(runtime)
    }

    fn launch_waiting(&mut self, tick: bool) -> Fallible<()> {
        let jobs = db::active(&self.db)?;
        let mut runtimes = HashMap::new();
        for job in &jobs {
            runtimes.insert(job.id, self.predicted_runtime(job.rule_id.as_deref())?);
        }
        let Some((snapshot, reading)) = &self.snapshot else {
            return Ok(());
        };
        let wall = host::wall_time();
        let running: Vec<_> = jobs
            .iter()
            .filter(|job| matches!(job.state.as_str(), "launching" | "running"))
            .map(|job| admission::RunningJob {
                id: job.id,
                quiet: job.quiet,
                memory_gib: job.memory_gib,
                spike_gib: job.spike_gib.unwrap_or_default(),
                used_bytes: snapshot
                    .job_non_file_bytes
                    .get(&(job.id, job.attempt))
                    .copied()
                    .unwrap_or_default(),
                pin_cpu: job.pin_cpu.map(|cpu| cpu as usize),
                exclusive: &job.exclusive,
                remaining_seconds: job.backfill_seconds.or(runtimes[&job.id]).map(|runtime| {
                    runtime - job.started.map_or(0., |started| (wall - started).max(0.))
                }),
                backfilled: job.backfill_seconds.is_some(),
            })
            .collect();
        let now = reading.clock.duration_since(self.started).as_secs_f64();
        let timeline_due = tick
            && self.last_timeline.is_none_or(|then| {
                reading.clock.duration_since(then) >= Duration::from_millis(1900)
            });
        let baseline = self
            .outside
            .has_sample()
            .then_some(user_work::OutsideSample {
                cpu: self.outside.raw_cpus,
                memory_bytes: self.outside.resources.memory_bytes,
            });
        let tolerance = self.config.outside_cpu_tolerance;
        if tick {
            let batch_usec = reading.batch.map(|stat| stat.usage_usec).or_else(|| {
                // An absent slice accounts for no CPU time. A present but unreadable one is unknown.
                snapshot
                    .cgroups
                    .first()
                    .is_none_or(|group| group.name != self.paths.slice)
                    .then_some(0)
            });
            self.outside.observe(
                now,
                snapshot,
                batch_usec,
                tolerance,
                self.config.outside_cpu_window_seconds,
                self.config.outside_memory_window_seconds,
            );
        }
        let sample = user_work::OutsideSample {
            cpu: self.outside.raw_cpus,
            memory_bytes: self.outside.resources.memory_bytes,
        };
        // Capture activity before reading the admission gates so a new hold
        // or reservation between admission and exec is visible to the runner.
        let activity = self.activity_stamp()?;
        let mut reservations = user_work::reserved(&self.paths.control, host::wall_time())?;
        let handoff = self.handoff.update(
            &self.paths.control,
            &mut reservations,
            baseline.unwrap_or(sample),
            tick.then_some(sample),
            tolerance,
            self.config.user_handoff_memory_bytes(),
        )?;
        if let Some(cpu) = handoff {
            self.outside.seed_cpu(cpu, tolerance);
        }
        let outside = self.outside.resources;
        if tick {
            user_work::OutsideStatus {
                cpus: outside.smoothed_cpus,
                memory_bytes: outside.memory_bytes,
                affinity_cpus: self.cpus.len(),
            }
            .write(&self.paths.runtime)?;
        }
        let reservation = self.handoff.reserving(&reservations).then(|| {
            admission::Reservation::new(&self.config, self.cpus.len(), snapshot.mem_total_bytes)
        });
        let rows: HashMap<_, _> = jobs
            .iter()
            .filter(|job| job.state == "waiting")
            .map(|job| (job.id, job))
            .collect();
        let waiting: Vec<_> = jobs
            .iter()
            .filter(|job| job.state == "waiting")
            .map(|job| admission::WaitingJob {
                id: job.id,
                quiet: job.quiet,
                memory_gib: job.memory_gib,
                spike_gib: job.spike_gib.unwrap_or_default(),
                pin_cpu: job.pin_request.map(|cpu| {
                    if cpu == u32::MAX {
                        admission::PinRequest::Auto
                    } else {
                        admission::PinRequest::Explicit(cpu as usize)
                    }
                }),
                quiet_window: {
                    let window = self.quiet_windows.get(&job.id).cloned().unwrap_or_default();
                    if let Some(queued_at) = job.queued_at {
                        window.for_retry(
                            self.config.quiet_external_cpus,
                            now + (queued_at - reading.wall),
                        )
                    } else {
                        window
                    }
                },
                exclusive: &job.exclusive,
                awaiting_caller: self.unacknowledged.contains_key(&job.id)
                    || (job.blocking && !self.callers.contains_key(&job.id)),
                runtime_seconds: runtimes[&job.id],
            })
            .collect();
        let quota = outside.batch_cpu_limit(self.cpus.len(), reservation);
        if let Err(error) =
            user_work::set_batch_quota(&self.paths.control, &self.batch.join("cpu.max"), quota)
            && tick
        {
            eprintln!("hr: could not update batch CPU quota: {error}");
        }
        let input = admission::AdmissionInput {
            config: &admission::Config {
                concurrent_spikes: self.config.concurrent_spikes,
                desktop_reserve_floor_gib: self.config.desktop_reserve_floor_gib,
                memory_some_avg10_limit: self.config.memory_some_avg10_limit,
                quiet_seconds: self.config.quiet_seconds,
                quiet_idle_cpus: self.config.quiet_idle_cpus,
                quiet_core_busy_percent: self.config.quiet_core_busy_percent,
                max_parallel: self.config.max_parallel.map(|value| value as usize),
            },
            host: snapshot,
            hold_reason: control::hold_reason(&self.paths.control)?,
            reservation,
            outside,
            running: &running,
            allowed_cpus: &self.cpus,
            topology: &self.topology,
            now,
            generation: &activity.0,
        };
        if timeline_due {
            self.last_timeline = Some(reading.clock);
            if let Some((before, state)) = self.pending_timeline.take() {
                let host_pct = host::interval_ticks(before.ticks, reading.ticks)
                    .map(|(total, busy)| 100.0 * busy as f64 / total as f64);
                timeline::insert(
                    &self.db,
                    before.wall,
                    reading.clock.duration_since(before.clock).as_secs_f64(),
                    host_pct,
                    &state,
                )?;
            }
            if !jobs.is_empty() {
                let next = waiting.first();
                let executing_tokens: Vec<_> = jobs
                    .iter()
                    .filter(|job| job.state == "running")
                    .map(|job| attempt_token(job.id, job.attempt))
                    .collect();
                let (would_admit, reason, reason_category) =
                    match admission::extra_slot(&input, &waiting) {
                        Some(Decision::Launch { .. }) => (Some(true), None, None),
                        Some(Decision::Wait(reason)) => {
                            (Some(false), Some(reason.message), Some(reason.category))
                        }
                        Some(Decision::Error(reason)) => (Some(false), Some(reason), None),
                        None => (None, None, None),
                    };
                self.pending_timeline = Some((
                    *reading,
                    SchedulerState {
                        slot_limit: admission::slot_limit(&input),
                        occupied_slots: running.len(),
                        executing: executing_tokens.len(),
                        executing_tokens,
                        queue_depth: waiting.len(),
                        next_job: next.map(|job| job.id),
                        would_admit,
                        reason,
                        reason_category,
                        next_token: next.map(|job| attempt_token(job.id, rows[&job.id].attempt)),
                        next_memory_gib: next.map(|job| job.memory_gib),
                        next_quiet: next.map(|job| job.quiet),
                    },
                ));
            }
        }
        for result in admission::admit(&input, &waiting) {
            let id = result.id;
            let job = rows[&id];
            match result.decision {
                Decision::Wait(reason) => {
                    db::wait_reason(&self.db, id, Some(&reason))?;
                    self.quiet_windows.insert(id, result.quiet_window);
                    if let Some(caller) = self.callers.get(&id)
                        && job.wait_reason.as_deref() != Some(reason.message.as_str())
                    {
                        let response = if reason.category == "max_parallel" {
                            Response::Queued
                        } else {
                            Response::Waiting {
                                reason: reason.message,
                            }
                        };
                        // Reserve room for the terminal messages.
                        if caller.reply.capacity() > 3 {
                            let _ = caller.reply.try_send(response);
                        }
                    }
                }
                Decision::Error(message) => {
                    self.db.execute(
                        "UPDATE jobs SET error_message=? WHERE id=?",
                        params![message, id],
                    )?;
                    db::finish(&mut self.db, id, "done", "admission_error", 1, None, None)?;
                    self.discard_env(id);
                }
                Decision::Launch { pin_cpu } => {
                    self.quiet_windows.remove(&id);
                    self.launch(job.clone(), pin_cpu, result.backfill_seconds, &activity)?;
                }
            }
        }
        self.ingest()?;
        Ok(())
    }

    async fn refresh(&mut self, tick: bool, stopping: bool) -> Fallible<()> {
        self.ingest()?;
        if tick {
            self.sample()?;
        }
        self.reap_callers().await?;
        self.stop_disturbed_runs().await?;
        if !stopping {
            self.launch_waiting(tick)?;
        }
        let backlog = self.backlog()?;
        for usage in self.usage.values_mut() {
            if tick || usage.seconds == 0.0 {
                usage.backlog = backlog;
            }
        }
        self.ingest()?;
        if tick
            && !stopping
            && let Err(error) = self.outside_detector.scan(
                &mut self.db,
                Path::new("/proc"),
                &self.paths.config,
                &self.config,
            )
        {
            eprintln!("hr: could not scan outside agent work: {error}");
        }
        Ok(())
    }

    fn ready_to_restart(&self) -> Fallible<bool> {
        Ok(self.pending_launches.is_empty()
            && self.unacknowledged.is_empty()
            && self.executable.replaced()
            && !self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE state IN ('launching','running'))",
                [],
                |row| row.get::<_, bool>(0),
            )?)
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(paths: Paths) -> Fallible<()> {
    let executable = Executable::current()?;
    let mut terminate = signal(SignalKind::terminate())?;
    private_dir(&paths.runtime.join("env"))?;
    private_dir(&paths.control)?;
    private_dir(&paths.state.join("results"))?;
    private_dir(&paths.state.join("logs"))?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.state.join("daemon.lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let db = db::open(&paths)?;
    timeline::init(&db)?;
    let listener = listener(&paths)?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let (tx, mut rx) = mpsc::channel(128);
    let connection_bus = zbus::Connection::session().await?;
    let manager = ManagerProxy::new(&connection_bus).await?;
    manager.subscribe().await?;
    let mut batch =
        Path::new("/sys/fs/cgroup").join(manager.control_group().await?.trim_start_matches('/'));
    // systemd expands dash-separated slice names into nested cgroups.
    for (separator, _) in paths.slice.match_indices('-') {
        batch.push(format!("{}.slice", &paths.slice[..separator]));
    }
    batch.push(&paths.slice);
    let cpus = host::sched_getaffinity(0)?;
    let topology = host::cpu_topology(Path::new("/sys"), &cpus);
    let config = crate::client::load_config(&paths.config).unwrap_or_default();
    match config::heavy_rules(&paths.config)
        .map_err(Into::into)
        .and_then(|rules| crate::history_model::link_untagged(&db, &rules))
    {
        Ok(0) => {}
        Ok(linked) => eprintln!("hr: linked {linked} earlier jobs to their heavy rules"),
        Err(error) => eprintln!("hr: could not link earlier jobs to heavy rules: {error}"),
    }
    let handoff = user_work::Handoff::load(&paths.control)?;
    let mut daemon = Daemon {
        paths: Arc::new(paths),
        executable,
        manager,
        db,
        waiters: Vec::new(),
        callers: HashMap::new(),
        unacknowledged: HashMap::new(),
        config,
        batch,
        cpus,
        topology,
        started: Instant::now(),
        quiet_windows: HashMap::new(),
        runtimes: HashMap::new(),
        events: tx.clone(),
        pending_launches: BTreeSet::new(),
        stop_after_launch: BTreeSet::new(),
        disturbance_stops: BTreeSet::new(),
        snapshot: None,
        host_interval_pct: None,
        pending_timeline: None,
        last_timeline: None,
        outside: admission::OutsideUsage::default(),
        outside_detector: outside_work::Detector::default(),
        handoff,
        usage: HashMap::new(),
    };
    daemon.recover().await?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut connections = JoinSet::new();
    let mut stopping = false;
    loop {
        tokio::select! {
            _ = terminate.recv(), if !stopping => {
                // A service restart preserves job units. Settle outstanding starts
                // before leaving so recovery can match them to their job rows.
                stopping = true;
            }
            accepted = listener.accept(), if !stopping => {
                let socket = accepted?.0;
                let tx = tx.clone();
                connections.spawn(async move { let _ = connection(socket, tx).await; });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
            Some(event) = rx.recv() => {
                match event {
                    Event::Request(request, reply, caller) => daemon.request(*request, reply, caller).await,
                    Event::Launched(id, result) => daemon.launched(id, result).await?,
                    Event::Acknowledged(id) => {
                        daemon.unacknowledged.remove(&id);
                    }
                    Event::Disconnect(reply) => {
                        daemon.unacknowledged.retain(|_, pending| !pending.same_channel(&reply));
                        // A prior connection's close must not cancel a replacement attachment.
                        if daemon.callers.values().any(|caller| caller.reply.same_channel(&reply)) {
                            daemon.reap_callers().await?;
                        }
                    }
                }
                daemon.refresh(false, stopping).await?;
            }
            _ = tick.tick() => {
                if !stopping && connections.is_empty() && daemon.ready_to_restart()? {
                    eprintln!("hr: executable replaced, restarting scheduler");
                    return Ok(());
                }
                if let Ok(config) = crate::client::load_config(&daemon.paths.config) {
                    daemon.config = config;
                }
                daemon.refresh(true, stopping).await?;
            }
        }
        if stopping && daemon.pending_launches.is_empty() && daemon.unacknowledged.is_empty() {
            return Ok(());
        }
    }
}

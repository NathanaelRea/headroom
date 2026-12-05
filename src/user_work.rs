//! User reservations and the batch CPU quota.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const SAMPLE_MS: i32 = 2000;
const CPU_SPIKE_MARGIN: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    pub start: u64,
    pub ticks: i64,
    pub rss: i64,
    pub name: String,
    exec_stack: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    pub pid: i32,
    pub start: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct ProcessBaseline {
    ticks: i64,
    rss: i64,
    launcher: Option<(String, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tracked {
    #[serde(flatten)]
    pub identity: Identity,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rss: i64,
    #[serde(default)]
    pub cpu: f64,
    #[serde(default)]
    pub measured: bool,
}

impl Tracked {
    fn pending(identity: Identity) -> Self {
        Self {
            identity,
            name: String::new(),
            rss: 0,
            cpu: 0.0,
            measured: false,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Observation {
    tracked: BTreeMap<String, Tracked>,
}

#[derive(Default)]
pub struct Reservations {
    timed: BTreeMap<PathBuf, f64>,
    pub tracked: BTreeMap<String, Tracked>,
}

impl Reservations {
    pub fn until(&self) -> Option<f64> {
        self.timed.values().copied().max_by(f64::total_cmp)
    }

    pub fn active(&self) -> bool {
        !self.timed.is_empty() || self.tracked.values().any(|process| !process.measured)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct OutsideSample {
    pub cpu: Option<f64>,
    pub memory_bytes: u64,
}

#[derive(Default)]
pub struct Handoff {
    baselines: BTreeMap<PathBuf, OutsideSample>,
    measured: BTreeSet<String>,
}

impl Handoff {
    pub fn load(control: &Path) -> io::Result<Self> {
        Ok(Self {
            baselines: read(&control.join("reservation-baselines"))?.unwrap_or_default(),
            measured: BTreeSet::new(),
        })
    }

    pub fn reserving(&self, reservations: &Reservations) -> bool {
        reservations.active()
            || reservations
                .tracked
                .keys()
                .any(|id| !self.measured.contains(id))
    }

    pub fn update(
        &mut self,
        control: &Path,
        reservations: &mut Reservations,
        baseline: OutsideSample,
        sample: Option<OutsideSample>,
        tolerance: f64,
        memory_threshold: u64,
    ) -> io::Result<Option<f64>> {
        let mut changed = false;
        let mut released = Vec::new();
        self.baselines.retain(|path, _| {
            let keep = reservations.timed.contains_key(path);
            changed |= !keep;
            keep
        });
        for path in reservations.timed.keys() {
            let start = self.baselines.entry(path.clone()).or_insert_with(|| {
                changed = true;
                baseline
            });
            if sample.is_some_and(|current| {
                current.cpu.is_some_and(|cpu| {
                    cpu >= tolerance.max(start.cpu.unwrap_or(0.0)) + CPU_SPIKE_MARGIN
                }) || current.memory_bytes.saturating_sub(start.memory_bytes) >= memory_threshold
            }) {
                released.push(path.clone());
            }
        }
        for path in &released {
            remove(path)?;
            reservations.timed.remove(path);
            self.baselines.remove(path);
        }
        if changed || !released.is_empty() {
            atomic(&control.join("reservation-baselines"), &self.baselines)?;
        }

        // Keep the explicit reservation until the scheduler has fresh host accounting.
        let Some(sample) = sample else {
            return Ok(None);
        };
        // Track aliases separately so replacing a request after `off` starts fresh.
        let mut tracked_handoff = false;
        self.measured
            .retain(|id| reservations.tracked.contains_key(id));
        for (id, process) in &reservations.tracked {
            if process.measured && self.measured.insert(id.clone()) {
                tracked_handoff = true;
            }
        }
        Ok(if tracked_handoff || !released.is_empty() {
            sample.cpu
        } else {
            None
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct OutsideStatus {
    pub cpus: f64,
    pub memory_bytes: u64,
    pub affinity_cpus: usize,
}

impl OutsideStatus {
    pub fn read(runtime: &Path) -> io::Result<Option<Self>> {
        read(&runtime.join("outside-load"))
    }

    pub fn write(&self, runtime: &Path) -> io::Result<()> {
        atomic(&runtime.join("outside-load"), self)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Request {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
    #[serde(rename = "hold_until", skip_serializing_if = "Option::is_none")]
    until: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline: Option<ProcessBaseline>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn nonce() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn atomic(path: &Path, data: &impl Serialize) -> io::Result<()> {
    let temporary = path.with_file_name(format!(".{}", nonce()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = serde_json::to_writer(&mut file, data)
        .map_err(io::Error::from)
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = remove(&temporary);
    }
    result
}

fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match File::open(path) {
        Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn process_gone(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || err.raw_os_error() == Some(libc::ESRCH)
}

fn optional_process_file<T>(value: io::Result<T>) -> io::Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(err) if process_gone(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

fn sysconf(key: libc::c_int) -> i64 {
    // SAFETY: sysconf takes a scalar selector and has no caller-owned buffers.
    unsafe { libc::sysconf(key) }
}

pub fn process(proc_dir: &Path, pid: i32) -> io::Result<Option<Process>> {
    let path = proc_dir.join(pid.to_string());
    let Some(metadata) = optional_process_file(fs::metadata(&path))? else {
        return Ok(None);
    };
    // SAFETY: getuid takes no arguments.
    if metadata.uid() != unsafe { libc::getuid() } {
        return Ok(None);
    }
    let Some(stat) = optional_process_file(fs::read(path.join("stat")))? else {
        return Ok(None);
    };
    let stat = String::from_utf8_lossy(&stat);
    let bad_stat = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid stat for PID {pid}"),
        )
    };
    let (name, fields) = stat.rsplit_once(") ").ok_or_else(bad_stat)?;
    let fields: Vec<_> = fields.split_ascii_whitespace().collect();
    if matches!(fields.first(), Some(&("Z" | "X"))) {
        return Ok(None);
    }
    let number = |index: usize| -> io::Result<i64> {
        fields
            .get(index)
            .ok_or_else(bad_stat)?
            .parse()
            .map_err(|_| bad_stat())
    };
    Ok(Some(Process {
        pid,
        start: number(19)?.try_into().map_err(|_| bad_stat())?,
        ticks: number(11)? + number(12)?,
        rss: number(21)? * sysconf(libc::_SC_PAGE_SIZE),
        name: name.split_once('(').ok_or_else(bad_stat)?.1.to_owned(),
        // The stack address changes on exec even if the new command has the same name.
        exec_stack: fields
            .get(25)
            .and_then(|field| field.parse().ok())
            .unwrap_or(0),
    }))
}

pub trait ProcessSource {
    fn process(&self, pid: i32) -> io::Result<Option<Process>>;
    fn ticks_per_second(&self) -> f64;
}

pub struct Procfs<'a> {
    pub directory: &'a Path,
}

impl ProcessSource for Procfs<'_> {
    fn process(&self, pid: i32) -> io::Result<Option<Process>> {
        process(self.directory, pid)
    }
    fn ticks_per_second(&self) -> f64 {
        sysconf(libc::_SC_CLK_TCK) as f64
    }
}

pub fn requests(control: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let entries = match fs::read_dir(control.join("requests")) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(paths),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().as_bytes().ends_with(b".json") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

pub fn submit(
    control: &Path,
    args: &[String],
    notify: impl FnOnce() -> io::Result<()>,
) -> io::Result<i32> {
    let source = Procfs {
        directory: Path::new("/proc"),
    };
    submit_with(control, args, notify, &source, crate::host::wall_time)
}

pub fn submit_with(
    control: &Path,
    args: &[String],
    notify: impl FnOnce() -> io::Result<()>,
    source: &impl ProcessSource,
    now: impl FnOnce() -> f64,
) -> io::Result<i32> {
    let directory = control.join("requests");
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && directory.is_dir() => {}
        result => result?,
    }
    if args == ["off"] {
        for path in requests(control)? {
            remove(&path)?;
        }
        println!("Cleared user reservations.");
        return Ok(0);
    }
    let command = args.strip_prefix(&["--".to_owned()]);
    if command == Some(&[]) {
        return Err(invalid("usage: hr user -- COMMAND"));
    }
    let mut request = Request::default();
    let message = if command.is_some() || args.first().is_some_and(|arg| arg == "--pid") {
        let pid = if command.is_some() {
            std::process::id().to_string()
        } else {
            if args.len() != 2 || args[1].is_empty() || !args[1].bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid("usage: hr user --pid PID"));
            }
            let digits = args[1].trim_start_matches('0');
            if digits.is_empty() {
                "0".into()
            } else {
                digits.into()
            }
        };
        let unavailable = || {
            invalid(format!(
                "PID {pid} is unavailable or belongs to another user"
            ))
        };
        let numeric = pid.parse().map_err(|_| unavailable())?;
        let p = source.process(numeric)?.ok_or_else(unavailable)?;
        request.identity = Some(Identity {
            pid: numeric,
            start: p.start,
        });
        request.baseline = Some(ProcessBaseline {
            ticks: p.ticks,
            rss: p.rss,
            launcher: command.is_some().then_some((p.name, p.exec_stack)),
        });
        format!("Tracking PID {pid} until it exits. See hr status for usage.")
    } else {
        let duration = match args {
            [] => "30m",
            [duration] => duration,
            _ => return Err(invalid(USER_USAGE)),
        };
        let seconds = duration_seconds(duration).ok_or_else(|| invalid(USER_USAGE))?;
        request.until = Some(now() + seconds as f64);
        format!("Reserved CPU and RAM for up to {seconds}s. Run hr user off to release.")
    };
    let path = directory.join(format!("{}.json", nonce()?));
    atomic(&path, &request)?;
    notify()?;
    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{message}")?;
        stdout.flush()?;
    }
    if let Some((program, args)) = command.and_then(<[String]>::split_first) {
        let error = Command::new(program).args(args).exec();
        remove(&path)?;
        return Err(error);
    }
    Ok(0)
}

const USER_USAGE: &str = "usage: hr user [DURATION | --pid PID | -- COMMAND | off]";

fn duration_seconds(duration: &str) -> Option<u64> {
    let (digits, multiplier) = if let Some(digits) = duration.strip_suffix('s') {
        (digits, 1)
    } else if let Some(digits) = duration.strip_suffix('h') {
        (digits, 3600)
    } else {
        (duration.strip_suffix('m').unwrap_or(duration), 60)
    };
    if digits.is_empty() || digits.len() > 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = digits.parse::<u64>().ok()? * multiplier;
    (seconds > 0).then_some(seconds)
}

fn read_requests(control: &Path) -> io::Result<Vec<(PathBuf, Request)>> {
    let mut requests_with_data = Vec::new();
    for path in requests(control)? {
        if let Some(request) = read::<Request>(&path)? {
            requests_with_data.push((path, request));
        }
    }
    Ok(requests_with_data)
}

fn request_id(path: &Path) -> String {
    path.file_stem()
        .expect("request has a file stem")
        .to_string_lossy()
        .into_owned()
}

type Samples = BTreeMap<(i32, u64), Process>;

fn refresh(
    control: &Path,
    now: f64,
    previous: &mut Samples,
    elapsed: f64,
    source: &impl ProcessSource,
    memory_threshold: u64,
) -> io::Result<Observation> {
    let former = read::<Observation>(&control.join("observed"))?.unwrap_or_default();
    let mut state = Observation::default();
    let mut samples = Samples::new();
    let hz = source.ticks_per_second();
    for (path, request) in read_requests(control)? {
        if request.until.is_some_and(|until| now < until) {
            continue;
        }
        let Some(identity) = request.identity else {
            // Expired reservations and pre-upgrade discovery requests have no PID.
            remove(&path)?;
            continue;
        };
        let Some(p) = source
            .process(identity.pid)?
            .filter(|p| p.start == identity.start)
        else {
            remove(&path)?;
            continue;
        };
        let id = request_id(&path);
        let old = previous.get(&(p.pid, p.start));
        let prior_activity = former
            .tracked
            .get(&id)
            .is_some_and(|tracked| tracked.measured);
        let cpu = old.filter(|_| elapsed > 0.0).map_or(0.0, |old| {
            (p.ticks - old.ticks).max(0) as f64 / (hz * elapsed)
        });
        let activity = match request.baseline {
            Some(ProcessBaseline {
                launcher: Some((name, stack)),
                ..
            }) => {
                let execed =
                    p.name != name || (p.exec_stack != 0 && stack != 0 && p.exec_stack != stack);
                execed && (p.rss > 0 || cpu > 0.0)
            }
            Some(baseline) => {
                p.ticks > baseline.ticks
                    || p.rss > baseline.rss
                    || p.rss.max(0) as u64 >= memory_threshold
            }
            None => {
                cpu > 0.0
                    || old.is_some_and(|old| p.rss > old.rss)
                    || p.rss.max(0) as u64 >= memory_threshold
            }
        };
        state.tracked.insert(
            id,
            Tracked {
                identity,
                name: p.name.clone(),
                rss: p.rss,
                cpu,
                measured: prior_activity || activity,
            },
        );
        samples.insert((p.pid, p.start), p);
    }
    atomic(&control.join("observed"), &state)?;
    *previous = samples;
    Ok(state)
}

pub fn reserved(control: &Path, now: f64) -> io::Result<Reservations> {
    let mut reservations = Reservations::default();
    let mut state = read::<Observation>(&control.join("observed"))?.unwrap_or_default();
    for (path, request) in read_requests(control)? {
        if let Some(until) = request.until.filter(|until| now < *until) {
            reservations.timed.insert(path, until);
        } else if let Some(identity) = request.identity {
            let id = request_id(&path);
            let tracked = state
                .tracked
                .remove(&id)
                .unwrap_or_else(|| Tracked::pending(identity));
            reservations.tracked.insert(id, tracked);
        }
    }
    Ok(reservations)
}

#[derive(Serialize, Deserialize)]
struct SavedQuota {
    original: String,
    applied: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<String>,
}

pub fn set_batch_quota(control: &Path, target: &Path, cpu_limit: Option<f64>) -> io::Result<()> {
    let saved = control.join("batch-quota");
    let prior: Option<SavedQuota> = read(&saved)?;
    if prior.is_none() && cpu_limit.is_none() {
        return Ok(());
    }
    let current = match fs::read_to_string(target) {
        Ok(current) => current,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return remove(&saved);
        }
        Err(err) => return Err(err),
    };
    let current = current.trim();
    let prior = prior
        .filter(|prior| current == prior.applied || prior.previous.as_deref() == Some(current));
    let Some(cpu_limit) = cpu_limit else {
        if let Some(prior) = prior.filter(|prior| current != prior.original) {
            fs::write(target, prior.original)?;
        }
        return remove(&saved);
    };
    let original = prior.as_ref().map_or(current, |prior| &prior.original);
    let words: Vec<_> = original.split_whitespace().collect();
    let [limit, period] = words[..] else {
        return Err(invalid("cpu.max must contain a quota and period"));
    };
    let period_value = period
        .parse::<u64>()
        .map_err(|_| invalid("invalid cpu.max period"))?;
    let mut budget = (cpu_limit * period_value as f64).round_ties_even() as u64;
    if limit != "max" {
        budget = budget.min(
            limit
                .parse()
                .map_err(|_| invalid("invalid cpu.max quota"))?,
        );
    }
    let applied = format!("{budget} {period}");
    if applied != current {
        atomic(
            &saved,
            &SavedQuota {
                original: original.to_owned(),
                applied: applied.clone(),
                // The old value still identifies our quota if the new write fails.
                previous: prior.as_ref().map(|_| current.to_owned()),
            },
        )?;
        fs::write(target, applied)?;
    }
    Ok(())
}

fn wait_for_sample(state: &Observation) -> io::Result<()> {
    let pids: BTreeSet<_> = state
        .tracked
        .values()
        .map(|entry| entry.identity.pid)
        .collect();
    let mut fds = Vec::new();
    for pid in pids {
        // SAFETY: pidfd_open takes scalar PID and flags, with no pointers.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(err)
            };
        }
        // SAFETY: a successful pidfd_open returns a new owned descriptor.
        fds.push(unsafe { OwnedFd::from_raw_fd(fd as i32) });
    }
    let mut pollfds: Vec<_> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let start = Instant::now();
    loop {
        let remaining =
            SAMPLE_MS.saturating_sub(start.elapsed().as_millis().min(SAMPLE_MS as u128) as i32);
        // SAFETY: pollfds contains the supplied number of writable pollfd entries.
        if unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                remaining,
            )
        } >= 0
        {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
        if remaining == 0 {
            return Ok(());
        }
    }
}

pub fn watch(control: &Path, config_dir: &Path) -> io::Result<()> {
    let source = Procfs {
        directory: Path::new("/proc"),
    };
    let mut previous = Samples::new();
    let mut last = Instant::now();
    while !requests(control)?.is_empty() {
        let now = Instant::now();
        let wall = crate::host::wall_time();
        let config = crate::client::load_config(config_dir).unwrap_or_default();
        let state = refresh(
            control,
            wall,
            &mut previous,
            (now - last).as_secs_f64(),
            &source,
            config.user_handoff_memory_bytes(),
        )?;
        last = now;
        if requests(control)?.is_empty() {
            break;
        }
        wait_for_sample(&state)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: i64 = 1 << 30;

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("hr-user-{}", nonce().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[derive(Default)]
    struct Source {
        process: Option<Process>,
    }

    impl ProcessSource for Source {
        fn process(&self, pid: i32) -> io::Result<Option<Process>> {
            Ok(self.process.as_ref().filter(|p| p.pid == pid).cloned())
        }
        fn ticks_per_second(&self) -> f64 {
            100.0
        }
    }

    fn submit_at(control: &Path, args: &[&str], source: &Source, now: f64) {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        submit_with(control, &args, || Ok(()), source, || now).unwrap();
    }

    #[test]
    fn timed_reservations_expire_and_off_releases_all() {
        let tmp = Temp::new();
        let source = Source::default();
        submit_at(&tmp.0, &[], &source, 100.);
        submit_at(&tmp.0, &["30s"], &source, 200.);
        assert_eq!(reserved(&tmp.0, 100.).unwrap().until(), Some(1900.));
        assert!(!reserved(&tmp.0, 1900.).unwrap().active());
        refresh(
            &tmp.0,
            1900.,
            &mut Samples::new(),
            2.,
            &source,
            2 * GIB as u64,
        )
        .unwrap();
        assert!(requests(&tmp.0).unwrap().is_empty());

        submit_at(&tmp.0, &["1h"], &source, 1900.);
        let source = tracked_source();
        submit_at(&tmp.0, &["--pid", "123"], &source, 1900.);
        assert_eq!(reserved(&tmp.0, 1900.).unwrap().until(), Some(5500.));
        submit_at(&tmp.0, &["off"], &source, 1901.);
        assert!(!reserved(&tmp.0, 1901.).unwrap().active());
        assert!(requests(&tmp.0).unwrap().is_empty());
    }

    #[test]
    fn existing_timed_requests_keep_their_deadline() {
        let tmp = Temp::new();
        let path = tmp.0.join("requests/hold.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        atomic(&path, &serde_json::json!({"hold_until": 700.})).unwrap();
        assert_eq!(reserved(&tmp.0, 100.).unwrap().until(), Some(700.));
    }

    #[test]
    fn legacy_discovery_requests_are_discarded() {
        let tmp = Temp::new();
        let path = tmp.0.join("requests/discovery.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        atomic(
            &path,
            &serde_json::json!({"until": 700., "initial_ram": GIB}),
        )
        .unwrap();
        assert!(!reserved(&tmp.0, 100.).unwrap().active());
        refresh(
            &tmp.0,
            100.,
            &mut Samples::new(),
            2.,
            &Source::default(),
            2 * GIB as u64,
        )
        .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn cpu_spike_hands_off_and_seeds_auto_quota() {
        timed_handoff(
            OutsideSample {
                cpu: Some(2.5),
                memory_bytes: 4 * GIB as u64,
            },
            OutsideSample {
                cpu: Some(2.9),
                memory_bytes: 4 * GIB as u64,
            },
            OutsideSample {
                cpu: Some(4.0),
                memory_bytes: 4 * GIB as u64,
            },
            13.5,
        );
    }

    #[test]
    fn memory_growth_hands_off_and_seeds_auto_quota() {
        timed_handoff(
            OutsideSample {
                cpu: Some(1.0),
                memory_bytes: 4 * GIB as u64,
            },
            OutsideSample {
                cpu: Some(1.75),
                memory_bytes: 5 * GIB as u64 - 1,
            },
            OutsideSample {
                cpu: Some(1.75),
                memory_bytes: 5 * GIB as u64,
            },
            15.75,
        );
    }

    fn timed_handoff(
        start: OutsideSample,
        below_threshold: OutsideSample,
        spike: OutsideSample,
        expected_quota: f64,
    ) {
        let tmp = Temp::new();
        submit_at(&tmp.0, &[], &Source::default(), 100.);
        let mut reservations = reserved(&tmp.0, 101.).unwrap();
        let mut handoff = Handoff::default();
        assert_eq!(
            handoff
                .update(
                    &tmp.0,
                    &mut reservations,
                    start,
                    Some(below_threshold),
                    1.5,
                    GIB as u64
                )
                .unwrap(),
            None
        );
        assert!(reservations.active());

        // A scheduler restart preserves the original baseline.
        let mut handoff = Handoff::load(&tmp.0).unwrap();
        let seed = handoff
            .update(
                &tmp.0,
                &mut reservations,
                below_threshold,
                Some(spike),
                1.5,
                GIB as u64,
            )
            .unwrap()
            .unwrap();
        assert!(!reservations.active());
        assert!(requests(&tmp.0).unwrap().is_empty());
        let mut automatic = crate::admission::OutsideUsage::default();
        automatic.seed_cpu(seed, 1.5);
        assert_eq!(
            automatic.resources.batch_cpu_limit(16, None),
            Some(expected_quota)
        );
    }

    fn tracked_source() -> Source {
        Source {
            process: Some(Process {
                pid: 123,
                start: 55,
                ticks: 100,
                rss: GIB,
                name: "renderer".into(),
                exec_stack: 1234,
            }),
        }
    }

    #[test]
    fn pid_reserves_until_activity_and_stays_tracked_until_exit() {
        let tmp = Temp::new();
        let mut source = tracked_source();
        submit_at(&tmp.0, &["--pid", "123"], &source, 10.);
        let mut samples = Samples::new();
        let mut handoff = Handoff::default();
        let host = OutsideSample {
            cpu: Some(3.0),
            memory_bytes: 4 * GIB as u64,
        };
        refresh(&tmp.0, 10., &mut samples, 2., &source, 2 * GIB as u64).unwrap();
        refresh(&tmp.0, 12., &mut samples, 2., &source, 2 * GIB as u64).unwrap();
        assert!(reserved(&tmp.0, 12.).unwrap().active());
        source.process.as_mut().unwrap().ticks += 600;
        refresh(&tmp.0, 14., &mut samples, 2., &source, 2 * GIB as u64).unwrap();
        let mut reservations = reserved(&tmp.0, 14.).unwrap();
        assert!(!reservations.active());
        assert_eq!(reservations.tracked.len(), 1);
        assert_eq!(
            handoff
                .update(&tmp.0, &mut reservations, host, None, 1.5, GIB as u64)
                .unwrap(),
            None
        );
        assert!(handoff.reserving(&reservations));
        assert_eq!(
            handoff
                .update(&tmp.0, &mut reservations, host, Some(host), 1.5, GIB as u64)
                .unwrap(),
            Some(3.0)
        );
        assert!(!handoff.reserving(&reservations));
        assert_eq!(
            handoff
                .update(&tmp.0, &mut reservations, host, Some(host), 1.5, GIB as u64)
                .unwrap(),
            None
        );

        source.process.as_mut().unwrap().start += 1;
        refresh(&tmp.0, 16., &mut samples, 2., &source, 2 * GIB as u64).unwrap();
        assert!(reserved(&tmp.0, 16.).unwrap().tracked.is_empty());
    }

    #[test]
    fn command_hands_off_after_exec_even_with_the_same_name() {
        let tmp = Temp::new();
        let mut source = tracked_source();
        let process = source.process.as_ref().unwrap();
        let path = tmp.0.join("requests/command.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        atomic(
            &path,
            &Request {
                identity: Some(Identity {
                    pid: process.pid,
                    start: process.start,
                }),
                baseline: Some(ProcessBaseline {
                    ticks: process.ticks,
                    rss: process.rss,
                    launcher: Some((process.name.clone(), process.exec_stack)),
                }),
                ..Request::default()
            },
        )
        .unwrap();
        let mut samples = Samples::new();
        source.process.as_mut().unwrap().ticks += 1;
        refresh(&tmp.0, 10., &mut samples, 2., &source, 2 * GIB as u64).unwrap();
        assert!(reserved(&tmp.0, 10.).unwrap().active());
        source.process.as_mut().unwrap().exec_stack += 1;
        refresh(&tmp.0, 12., &mut samples, 2., &source, 2 * GIB as u64).unwrap();
        assert!(!reserved(&tmp.0, 12.).unwrap().active());
        refresh(
            &tmp.0,
            14.,
            &mut samples,
            2.,
            &Source::default(),
            2 * GIB as u64,
        )
        .unwrap();
        assert!(requests(&tmp.0).unwrap().is_empty());
    }

    #[test]
    fn quota_applies_and_restores_original_limit() {
        let tmp = Temp::new();
        let target = tmp.0.join("cpu.max");
        fs::write(&target, "250000 100000\n").unwrap();
        set_batch_quota(&tmp.0, &target, Some(1.5)).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "150000 100000");
        let saved: serde_json::Value = read(&tmp.0.join("batch-quota")).unwrap().unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"original": "250000 100000", "applied": "150000 100000"})
        );
        set_batch_quota(&tmp.0, &target, Some(3.0)).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "250000 100000");
        set_batch_quota(&tmp.0, &target, Some(2.0)).unwrap();
        set_batch_quota(&tmp.0, &target, None).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "250000 100000");
        assert!(!tmp.0.join("batch-quota").exists());

        fs::write(&target, "max 100000\n").unwrap();
        set_batch_quota(&tmp.0, &target, Some(0.1)).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "10000 100000");
        fs::write(&target, "300000 100000\n").unwrap();
        set_batch_quota(&tmp.0, &target, None).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "300000 100000\n");
    }
}

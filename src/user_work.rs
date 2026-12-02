//! Linux foreground process reservations and batch CPU quota.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const GIB: i64 = 1024 * 1024 * 1024;
const SAMPLE_MS: i32 = 2000;
const RSS_WINDOW_SECONDS: f64 = 300.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    pub start: u64,
    pub ticks: i64,
    pub rss: i64,
    pub name: String,
}

pub type Samples = HashMap<(i32, u64), Process>;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    pub pid: i32,
    pub start: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct RssSample {
    timestamp: f64,
    rss: i64,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Observation {
    pub tracked: BTreeMap<String, Identity>,
    pub sampled: Vec<String>,
    pub names: Vec<String>,
    pub rss: i64,
    rss_history: Vec<RssSample>,
    pub cpu: f64,
    pub extra_ram: i64,
    pub provisional: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Request {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<f64>,
    initial_ram: i64,
}

impl Request {
    fn active(&self) -> bool {
        self.identity.is_some() || self.until.is_some() || self.initial_ram != 0
    }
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
    }))
}

pub trait ProcessSource {
    fn process(&self, pid: i32) -> io::Result<Option<Process>>;
    fn pids(&self) -> io::Result<Vec<i32>>;
    fn cgroup(&self, pid: i32) -> io::Result<Option<String>>;
    fn boottime(&self) -> io::Result<f64>;
    fn ticks_per_second(&self) -> f64;
}

pub struct Procfs<'a> {
    pub directory: &'a Path,
}

impl ProcessSource for Procfs<'_> {
    fn process(&self, pid: i32) -> io::Result<Option<Process>> {
        process(self.directory, pid)
    }
    fn pids(&self) -> io::Result<Vec<i32>> {
        let mut pids = Vec::new();
        for entry in fs::read_dir(self.directory)? {
            let entry = entry?;
            if let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            {
                pids.push(pid);
            }
        }
        Ok(pids)
    }
    fn cgroup(&self, pid: i32) -> io::Result<Option<String>> {
        optional_process_file(fs::read_to_string(
            self.directory.join(pid.to_string()).join("cgroup"),
        ))
    }
    fn boottime(&self) -> io::Result<f64> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is writable for the duration of clock_gettime.
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9)
    }
    fn ticks_per_second(&self) -> f64 {
        sysconf(libc::_SC_CLK_TCK) as f64
    }
}

pub fn discover(
    source: &impl ProcessSource,
    previous: &Samples,
    elapsed: f64,
    batch_slice: &str,
) -> io::Result<(Samples, Option<Process>)> {
    let mut samples = Samples::new();
    let mut best = None;
    let since = source.boottime()? - elapsed;
    let hz = source.ticks_per_second();
    let slice = format!("/{batch_slice}");
    let descendant = format!("{slice}/");
    for pid in source.pids()? {
        let Some(p) = source.process(pid)? else {
            continue;
        };
        let key = (p.pid, p.start);
        let (cpu, growth) = match previous.get(&key) {
            Some(old) => {
                let cpu = if elapsed > 0.0 {
                    (p.ticks - old.ticks) as f64 / (hz * elapsed)
                } else {
                    0.0
                };
                (cpu, p.rss - old.rss)
            }
            None => (
                0.0,
                if p.start as f64 / hz >= since {
                    p.rss
                } else {
                    0
                },
            ),
        };
        let score = (cpu, growth, p.pid);
        if !previous.is_empty()
            && (cpu >= 0.75 || growth >= GIB / 4)
            && let Some(group) = source.cgroup(pid)?
            && !["t3code", "/headroom.service", "/headroom-watch.service"]
                .iter()
                .any(|s| group.contains(s))
            && !group
                .lines()
                .any(|line| line.ends_with(&slice) || line.contains(&descendant))
            && best.as_ref().is_none_or(|(old, _)| score > *old)
        {
            best = Some((score, p.clone()));
        }
        samples.insert(key, p);
    }
    Ok((samples, best.map(|(_, p)| p)))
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

fn wall_time() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or_else(
        |err| -err.duration().as_secs_f64(),
        |duration| duration.as_secs_f64(),
    )
}

fn available_ram(proc_dir: &Path) -> io::Result<i64> {
    fs::read_to_string(proc_dir.join("meminfo"))?
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|line| line.split_ascii_whitespace().next()?.parse::<i64>().ok())
        .map(|kib| kib * 1024)
        .ok_or_else(|| invalid("MemAvailable missing from meminfo"))
}

pub fn submit(
    control: &Path,
    args: &[String],
    notify: impl FnOnce() -> io::Result<()>,
) -> io::Result<i32> {
    let source = Procfs {
        directory: Path::new("/proc"),
    };
    submit_with(control, args, notify, &source, wall_time, || {
        available_ram(source.directory)
    })
}

pub fn submit_with(
    control: &Path,
    args: &[String],
    notify: impl FnOnce() -> io::Result<()>,
    source: &impl ProcessSource,
    now: impl FnOnce() -> f64,
    available: impl FnOnce() -> io::Result<i64>,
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
        format!("Tracking PID {pid} until it exits. See hr status for usage.")
    } else {
        let joined = args.join(" ");
        let duration = if joined.is_empty() { "10m" } else { &joined };
        let (digits, multiplier) = if let Some(digits) = duration.strip_suffix('s') {
            (digits, 1)
        } else if let Some(digits) = duration.strip_suffix('h') {
            (digits, 3600)
        } else {
            (duration.strip_suffix('m').unwrap_or(duration), 60)
        };
        if digits.is_empty()
            || digits.len() > 7
            || digits.starts_with('0')
            || !digits.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid(
                "usage: hr user [10m | --pid PID | -- COMMAND | off]",
            ));
        }
        let seconds = digits.parse::<u64>().expect("validated decimal duration") * multiplier;
        request.until = Some(now() + seconds as f64);
        format!(
            "Leaving half the CPUs and a quarter of available RAM free while looking for a busy process (up to {seconds}s)."
        )
    };
    let path = directory.join(format!("{}.json", nonce()?));
    request.initial_ram = available()? / 4;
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

fn active_requests(control: &Path) -> io::Result<Vec<(PathBuf, Request)>> {
    let mut active = Vec::new();
    for path in requests(control)? {
        if let Some(request) = read::<Request>(&path)?
            && request.active()
        {
            active.push((path, request));
        }
    }
    Ok(active)
}

fn request_id(path: &Path) -> String {
    path.file_stem()
        .expect("request has a file stem")
        .to_string_lossy()
        .into_owned()
}

pub fn refresh(
    control: &Path,
    now: f64,
    previous: &Samples,
    elapsed: f64,
    source: &impl ProcessSource,
    batch_slice: &str,
) -> io::Result<Samples> {
    let former = read::<Observation>(&control.join("observed"))?.unwrap_or_default();
    let files = active_requests(control)?;
    let scanning = files.iter().any(|(path, r)| {
        !former.tracked.contains_key(&request_id(path)) && r.until.is_some_and(|until| now < until)
    });
    let (mut samples, candidate) = if scanning {
        discover(source, previous, elapsed, batch_slice)?
    } else {
        (Samples::new(), None)
    };
    let mut state = Observation::default();
    let mut pending_ram = 0;
    let mut floor_ram = 0;
    let mut growth = 0;
    let mut continuing = false;
    let mut members = BTreeSet::new();
    let hz = source.ticks_per_second();
    for (path, request) in files {
        let id = request_id(&path);
        continuing |= former.sampled.contains(&id);
        let p = if let Some(identity) = former.tracked.get(&id).copied().or(request.identity) {
            source
                .process(identity.pid)?
                .filter(|p| p.start == identity.start)
        } else if request.until.is_none_or(|until| now >= until) {
            None
        } else if candidate.is_none() {
            state.sampled.push(id);
            pending_ram = pending_ram.max(request.initial_ram);
            floor_ram = floor_ram.max(request.initial_ram);
            continue;
        } else {
            candidate.clone()
        };
        let Some(p) = p else {
            remove(&path)?;
            continue;
        };
        state.sampled.push(id.clone());
        floor_ram = floor_ram.max(request.initial_ram);
        state.tracked.insert(
            id,
            Identity {
                pid: p.pid,
                start: p.start,
            },
        );
        let key = (p.pid, p.start);
        if !previous.contains_key(&key) {
            pending_ram = pending_ram.max(request.initial_ram);
        }
        if members.insert(key) {
            state.names.push(format!("{} ({})", p.name, p.pid));
            state.rss += p.rss;
            if elapsed > 0.0
                && let Some(old) = previous.get(&key)
            {
                state.cpu += (p.ticks - old.ticks).max(0) as f64 / (hz * elapsed);
                growth += (p.rss - old.rss).max(0);
            }
        }
        samples.insert(key, p);
    }
    if !state.sampled.is_empty() {
        // All-new request files can follow `hr user off` before the next sample.
        if continuing {
            state.rss_history = former.rss_history;
            let window = now - RSS_WINDOW_SECONDS..=now;
            state
                .rss_history
                .retain(|sample| window.contains(&sample.timestamp));
        }
        state.rss_history.push(RssSample {
            timestamp: now,
            rss: state.rss,
        });
    }
    let recent_peak = state
        .rss_history
        .iter()
        .map(|sample| sample.rss)
        .max()
        .unwrap_or(state.rss);
    state.extra_ram = pending_ram
        .max(growth)
        .max(recent_peak.saturating_sub(state.rss))
        .max(floor_ram.saturating_sub(state.rss));
    state.provisional = pending_ram != 0;
    atomic(&control.join("observed"), &state)?;
    Ok(samples)
}

pub fn reserved(control: &Path) -> io::Result<Option<Observation>> {
    let active = active_requests(control)?;
    if active.is_empty() {
        return Ok(None);
    }
    let mut state = read::<Observation>(&control.join("observed"))?.unwrap_or_default();
    let mut floor_ram = 0;
    let mut pending_ram = None;
    let mut continuing = false;
    for (path, request) in active {
        floor_ram = floor_ram.max(request.initial_ram);
        if state.sampled.contains(&request_id(&path)) {
            continuing = true;
        } else {
            pending_ram = Some(pending_ram.unwrap_or(0).max(request.initial_ram));
        }
    }
    if !continuing {
        state = Observation::default();
    }
    state.provisional |= pending_ram.is_some();
    state.extra_ram = state
        .extra_ram
        .max(pending_ram.unwrap_or(0))
        .max(floor_ram.saturating_sub(state.rss));
    Ok(Some(state))
}

pub fn cpu_file(proc_dir: &Path, cgroup_root: &Path, batch_slice: &str) -> io::Result<PathBuf> {
    let group = fs::read_to_string(proc_dir.join("self/cgroup"))?;
    let relative = group
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| invalid("watcher has no unified cgroup"))?;
    let unit = Path::new(relative);
    let parent = unit
        .parent()
        .filter(|p| p.file_name().is_some_and(|name| name == "background.slice"))
        .ok_or_else(|| invalid("watcher must run inside background.slice"))?;
    Ok(cgroup_root
        .join(parent.strip_prefix("/").unwrap_or(parent))
        .join(batch_slice)
        .join("cpu.max"))
}

fn affinity_count() -> io::Result<usize> {
    // A zeroed mask is a valid output buffer for sched_getaffinity.
    let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: mask points to a writable cpu_set_t with the supplied size.
    if unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&mask), &mut mask) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: mask was initialized and populated by sched_getaffinity.
    Ok(unsafe { libc::CPU_COUNT(&mask) } as usize)
}

#[derive(Serialize, Deserialize)]
struct SavedQuota {
    original: String,
    applied: String,
}

pub fn quota(control: &Path, target: &Path, cpu_reserved: Option<f64>) -> io::Result<()> {
    let cpus = if cpu_reserved.is_some() {
        affinity_count()?
    } else {
        0
    };
    quota_with_cpus(control, target, cpu_reserved, cpus)
}

pub fn quota_with_cpus(
    control: &Path,
    target: &Path,
    cpu_reserved: Option<f64>,
    cpus: usize,
) -> io::Result<()> {
    let saved = control.join("batch-quota");
    let prior: Option<SavedQuota> = read(&saved)?;
    let current = match fs::read_to_string(target) {
        Ok(current) => current,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return if cpu_reserved.is_none() {
                remove(&saved)
            } else {
                Ok(())
            };
        }
        Err(err) => return Err(err),
    };
    let current = current.trim();
    let prior = prior.filter(|prior| current == prior.applied);
    let Some(cpu_reserved) = cpu_reserved else {
        if let Some(prior) = prior {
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
    let mut budget =
        ((cpus as f64 - cpu_reserved).max(0.1) * period_value as f64).round_ties_even() as u64;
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
            },
        )?;
        fs::write(target, applied)?;
    }
    Ok(())
}

pub fn wait_for_sample(state: &Observation) -> io::Result<()> {
    let pids: BTreeSet<_> = state.tracked.values().map(|entry| entry.pid).collect();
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

pub fn watch(control: &Path, target: &Path, batch_slice: &str) -> io::Result<()> {
    let source = Procfs {
        directory: Path::new("/proc"),
    };
    let mut previous = Samples::new();
    let mut last = Instant::now();
    while !requests(control)?.is_empty() {
        let now = Instant::now();
        previous = refresh(
            control,
            wall_time(),
            &previous,
            (now - last).as_secs_f64(),
            &source,
            batch_slice,
        )?;
        last = now;
        let Some(state) = reserved(control)? else {
            break;
        };
        let cpus = affinity_count()?;
        let cpu = if state.provisional {
            state.cpu.max(cpus as f64 / 2.0)
        } else {
            state.cpu
        };
        quota_with_cpus(control, target, Some(cpu), cpus)?;
        wait_for_sample(&state)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BATCH: &str = "background-headroomTest.slice";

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
        group: String,
    }

    impl ProcessSource for Source {
        fn process(&self, pid: i32) -> io::Result<Option<Process>> {
            Ok(self.process.as_ref().filter(|p| p.pid == pid).cloned())
        }
        fn pids(&self) -> io::Result<Vec<i32>> {
            Ok(self.process.iter().map(|p| p.pid).collect())
        }
        fn cgroup(&self, _: i32) -> io::Result<Option<String>> {
            Ok(Some(self.group.clone()))
        }
        fn boottime(&self) -> io::Result<f64> {
            Ok(100.0)
        }
        fn ticks_per_second(&self) -> f64 {
            100.0
        }
    }

    #[test]
    fn user_watch_expires_or_tracks_busy_pid_until_exit() {
        let tmp = Temp::new();
        let mut source = Source::default();
        submit_with(&tmp.0, &[], || Ok(()), &source, || 100.0, || Ok(4 * GIB)).unwrap();
        let files = requests(&tmp.0).unwrap();
        let request: serde_json::Value = read(&files[0]).unwrap().unwrap();
        assert_eq!(
            request,
            serde_json::json!({"until": 700.0, "initial_ram": GIB})
        );
        refresh(&tmp.0, 110.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        assert!(reserved(&tmp.0).unwrap().is_some());
        refresh(&tmp.0, 700.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        assert!(reserved(&tmp.0).unwrap().is_none());

        submit_with(&tmp.0, &[], || Ok(()), &source, || 100.0, || Ok(4 * GIB)).unwrap();
        let p = Process {
            pid: 987654,
            start: 123,
            ticks: 40,
            rss: GIB,
            name: "example".into(),
        };
        source.process = Some(p.clone());
        let prior = refresh(&tmp.0, 118.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        source.process.as_mut().unwrap().ticks += 200;
        let current = refresh(&tmp.0, 120.0, &prior, 2.0, &source, BATCH).unwrap();
        refresh(&tmp.0, 710.0, &current, 2.0, &source, BATCH).unwrap();
        assert_eq!(
            reserved(&tmp.0).unwrap().unwrap().names,
            ["example (987654)"]
        );
        source.process = Some(Process {
            start: 456,
            ticks: 1,
            rss: 1024,
            name: "other".into(),
            ..p
        });
        refresh(&tmp.0, 715.0, &current, 2.0, &source, BATCH).unwrap();
        assert!(reserved(&tmp.0).unwrap().is_none());
    }

    #[test]
    fn measurement_replaces_provisional_budget() {
        let tmp = Temp::new();
        let mut source = Source {
            process: Some(Process {
                pid: 123,
                start: 55,
                ticks: 100,
                rss: GIB,
                name: "renderer".into(),
            }),
            ..Default::default()
        };
        submit_with(
            &tmp.0,
            &["--pid".into(), "123".into()],
            || Ok(()),
            &source,
            || 10.0,
            || Ok(4 * GIB),
        )
        .unwrap();
        let request: serde_json::Value = read(&requests(&tmp.0).unwrap()[0]).unwrap().unwrap();
        assert_eq!(
            request,
            serde_json::json!({"pid": 123, "start": 55, "initial_ram": GIB})
        );
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        assert!(reserved(&tmp.0).unwrap().unwrap().provisional);
        let p = source.process.as_mut().unwrap();
        p.ticks += 300;
        p.rss += 4096;
        refresh(&tmp.0, 12.0, &prior, 2.0, &source, BATCH).unwrap();
        let state = reserved(&tmp.0).unwrap().unwrap();
        assert!(!state.provisional);
        assert_eq!(state.cpu, 1.5);
        assert_eq!(state.extra_ram, 4096);
    }

    fn reserve_process(control: &Path, rss: i64, initial_ram: i64) -> Source {
        let source = Source {
            process: Some(Process {
                pid: 123,
                start: 55,
                ticks: 100,
                rss,
                name: "renderer".into(),
            }),
            ..Default::default()
        };
        submit_with(
            control,
            &["--pid".into(), "123".into()],
            || Ok(()),
            &source,
            || 10.0,
            || Ok(4 * initial_ram),
        )
        .unwrap();
        source
    }

    #[test]
    fn rss_drop_reserves_the_gap_to_the_recent_peak() {
        let tmp = Temp::new();
        let mut source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        source.process.as_mut().unwrap().rss = 2 * GIB;
        let current = refresh(&tmp.0, 12.0, &prior, 2.0, &source, BATCH).unwrap();
        refresh(&tmp.0, 14.0, &current, 2.0, &source, BATCH).unwrap();
        let state = reserved(&tmp.0).unwrap().unwrap();
        assert_eq!(state.rss, 2 * GIB);
        assert_eq!(state.extra_ram, 6 * GIB);
        assert!(!state.provisional);
    }

    #[test]
    fn rss_peak_expires_after_five_minutes() {
        let tmp = Temp::new();
        let mut source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        source.process.as_mut().unwrap().rss = 2 * GIB;
        let current = refresh(&tmp.0, 310.0, &prior, 300.0, &source, BATCH).unwrap();
        assert_eq!(reserved(&tmp.0).unwrap().unwrap().extra_ram, 6 * GIB);
        refresh(&tmp.0, 312.0, &current, 2.0, &source, BATCH).unwrap();
        let state = reserved(&tmp.0).unwrap().unwrap();
        assert_eq!(state.extra_ram, 0);
        assert_eq!(state.rss_history.len(), 2);
    }

    #[test]
    fn initial_ram_remains_a_floor_after_sampling() {
        let tmp = Temp::new();
        let mut source = reserve_process(&tmp.0, 2 * GIB, 6 * GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        let state = reserved(&tmp.0).unwrap().unwrap();
        assert_eq!(state.extra_ram, 6 * GIB);
        assert!(state.provisional);

        let current = refresh(&tmp.0, 12.0, &prior, 2.0, &source, BATCH).unwrap();
        let state = reserved(&tmp.0).unwrap().unwrap();
        assert!(!state.provisional);
        assert_eq!(state.extra_ram, 4 * GIB);

        let observed = tmp.0.join("observed");
        let mut legacy: serde_json::Value = read(&observed).unwrap().unwrap();
        legacy.as_object_mut().unwrap().remove("rss_history");
        legacy["extra_ram"] = 0.into();
        atomic(&observed, &legacy).unwrap();
        assert_eq!(reserved(&tmp.0).unwrap().unwrap().extra_ram, 4 * GIB);

        source.process.as_mut().unwrap().rss = 7 * GIB;
        let grown = refresh(&tmp.0, 14.0, &current, 2.0, &source, BATCH).unwrap();
        assert_eq!(reserved(&tmp.0).unwrap().unwrap().extra_ram, 5 * GIB);
        refresh(&tmp.0, 16.0, &grown, 2.0, &source, BATCH).unwrap();
        assert_eq!(reserved(&tmp.0).unwrap().unwrap().extra_ram, 0);
    }

    #[test]
    fn rss_history_clears_when_the_reservation_ends() {
        let tmp = Temp::new();
        let source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        refresh(&tmp.0, 12.0, &prior, 2.0, &Source::default(), BATCH).unwrap();
        assert!(reserved(&tmp.0).unwrap().is_none());
        let state: Observation = read(&tmp.0.join("observed")).unwrap().unwrap();
        assert!(state.rss_history.is_empty());

        let source = reserve_process(&tmp.0, 2 * GIB, GIB);
        refresh(&tmp.0, 14.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        assert_eq!(reserved(&tmp.0).unwrap().unwrap().extra_ram, GIB);
    }

    #[test]
    fn replacement_reservation_starts_fresh_without_an_idle_sample() {
        let tmp = Temp::new();
        let source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source, BATCH).unwrap();
        submit_with(
            &tmp.0,
            &["off".into()],
            || Ok(()),
            &source,
            || 11.0,
            || Ok(4 * GIB),
        )
        .unwrap();

        let source = reserve_process(&tmp.0, 2 * GIB, GIB);
        let state = reserved(&tmp.0).unwrap().unwrap();
        assert!(state.provisional);
        assert_eq!(state.extra_ram, GIB);
        assert_eq!(state.rss, 0);

        refresh(&tmp.0, 12.0, &prior, 2.0, &source, BATCH).unwrap();
        assert_eq!(reserved(&tmp.0).unwrap().unwrap().extra_ram, 0);
    }

    #[test]
    fn discover_excludes_instance_batch_slice() {
        let mut source = Source {
            process: Some(Process {
                pid: 123,
                start: 55,
                ticks: 100,
                rss: GIB,
                name: "renderer".into(),
            }),
            group: format!("0::/background.slice/{BATCH}/hrTest-job-1.service\n"),
        };
        let (prior, _) = discover(&source, &Samples::new(), 2.0, BATCH).unwrap();
        source.process.as_mut().unwrap().ticks += 300;
        assert!(discover(&source, &prior, 2.0, BATCH).unwrap().1.is_none());
        assert_eq!(
            discover(&source, &prior, 2.0, "background-headroom.slice")
                .unwrap()
                .1,
            source.process
        );
    }

    #[test]
    fn quota_applies_and_restores_original_limit() {
        let tmp = Temp::new();
        let target = tmp.0.join("cpu.max");
        fs::write(&target, "250000 100000\n").unwrap();
        quota_with_cpus(&tmp.0, &target, Some(2.5), 4).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "150000 100000");
        let saved: serde_json::Value = read(&tmp.0.join("batch-quota")).unwrap().unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"original": "250000 100000", "applied": "150000 100000"})
        );
        quota_with_cpus(&tmp.0, &target, Some(1.0), 4).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "250000 100000");
        quota_with_cpus(&tmp.0, &target, Some(2.0), 4).unwrap();
        quota_with_cpus(&tmp.0, &target, None, 4).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "250000 100000");
        assert!(!tmp.0.join("batch-quota").exists());

        fs::write(&target, "max 100000\n").unwrap();
        quota_with_cpus(&tmp.0, &target, Some(4.0), 4).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "10000 100000");
        fs::write(&target, "300000 100000\n").unwrap();
        quota_with_cpus(&tmp.0, &target, None, 4).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "300000 100000\n");
    }

    #[test]
    fn cpu_file_is_sibling_of_watcher() {
        let tmp = Temp::new();
        fs::create_dir(tmp.0.join("self")).unwrap();
        fs::write(
            tmp.0.join("self/cgroup"),
            "0::/user.slice/background.slice/headroom-watch.service\n",
        )
        .unwrap();
        assert_eq!(
            cpu_file(&tmp.0, Path::new("/sys/fs/cgroup"), BATCH).unwrap(),
            Path::new("/sys/fs/cgroup/user.slice/background.slice")
                .join(BATCH)
                .join("cpu.max")
        );
    }
}

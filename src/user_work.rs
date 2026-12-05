//! User reservations and the batch CPU quota.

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
use std::time::Instant;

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
    pub hold_until: Option<f64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Request {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hold_until: Option<f64>,
    initial_ram: i64,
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
    submit_with(
        control,
        args,
        notify,
        &source,
        crate::host::wall_time,
        || available_ram(source.directory),
    )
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
        let duration = match args {
            [] => "30m",
            [duration] => duration,
            _ => return Err(invalid(USER_USAGE)),
        };
        let seconds = duration_seconds(duration).ok_or_else(|| invalid(USER_USAGE))?;
        request.hold_until = Some(now() + seconds as f64);
        format!(
            "Holding new jobs and limiting the batch to one CPU for {seconds}s. Run hr user off to release."
        )
    };
    let path = directory.join(format!("{}.json", nonce()?));
    if request.identity.is_some() {
        request.initial_ram = available()? / 4;
    }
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

pub fn refresh(
    control: &Path,
    now: f64,
    previous: &Samples,
    elapsed: f64,
    source: &impl ProcessSource,
) -> io::Result<Samples> {
    let former = read::<Observation>(&control.join("observed"))?.unwrap_or_default();
    let mut samples = Samples::new();
    let mut state = Observation::default();
    let mut pending_ram = 0;
    let mut floor_ram = 0;
    let mut growth = 0;
    let mut continuing = false;
    let mut members = BTreeSet::new();
    let hz = source.ticks_per_second();
    for (path, request) in read_requests(control)? {
        if request.hold_until.is_some_and(|until| now < until) {
            continue;
        }
        let Some(identity) = request.identity else {
            // Expired holds and pre-upgrade discovery requests have no tracked PID.
            remove(&path)?;
            continue;
        };
        let id = request_id(&path);
        continuing |= former.sampled.contains(&id);
        let p = source
            .process(identity.pid)?
            .filter(|p| p.start == identity.start);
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

pub fn reserved(control: &Path, now: f64) -> io::Result<Option<Observation>> {
    let mut requests = read_requests(control)?;
    let hold_until = requests
        .iter()
        .filter_map(|(_, request)| request.hold_until)
        .filter(|until| now < *until)
        .max_by(f64::total_cmp);
    requests.retain(|(_, request)| request.identity.is_some());
    if requests.is_empty() {
        return Ok(hold_until.map(|until| Observation {
            hold_until: Some(until),
            ..Observation::default()
        }));
    }
    let mut state = read::<Observation>(&control.join("observed"))?.unwrap_or_default();
    let mut floor_ram = 0;
    let mut pending_ram = None;
    let mut continuing = false;
    for (path, request) in requests {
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
    state.hold_until = hold_until;
    state.provisional |= pending_ram.is_some();
    state.extra_ram = state
        .extra_ram
        .max(pending_ram.unwrap_or(0))
        .max(floor_ram.saturating_sub(state.rss));
    Ok(Some(state))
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

pub fn watch(control: &Path) -> io::Result<()> {
    let source = Procfs {
        directory: Path::new("/proc"),
    };
    let mut previous = Samples::new();
    let mut last = Instant::now();
    while !requests(control)?.is_empty() {
        let now = Instant::now();
        let wall = crate::host::wall_time();
        previous = refresh(
            control,
            wall,
            &previous,
            (now - last).as_secs_f64(),
            &source,
        )?;
        last = now;
        let Some(state) = reserved(control, wall)? else {
            break;
        };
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

    #[test]
    fn timed_reservations_expire_and_off_releases_all() {
        let tmp = Temp::new();
        let source = Source::default();
        for (args, began) in [(vec![], 100.), (vec!["30s".into()], 200.)] {
            submit_with(
                &tmp.0,
                &args,
                || Ok(()),
                &source,
                || began,
                || unreachable!(),
            )
            .unwrap();
        }
        assert_eq!(
            reserved(&tmp.0, 100.).unwrap().unwrap().hold_until,
            Some(1900.)
        );
        assert!(reserved(&tmp.0, 1900.).unwrap().is_none());
        refresh(&tmp.0, 1900., &Samples::new(), 2., &source).unwrap();
        assert!(requests(&tmp.0).unwrap().is_empty());
        submit_with(
            &tmp.0,
            &["1h".into()],
            || Ok(()),
            &source,
            || 1900.,
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(
            reserved(&tmp.0, 1900.).unwrap().unwrap().hold_until,
            Some(5500.)
        );
        submit_with(
            &tmp.0,
            &["off".into()],
            || Ok(()),
            &source,
            || 1901.,
            || unreachable!(),
        )
        .unwrap();
        assert!(reserved(&tmp.0, 1901.).unwrap().is_none());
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
        assert!(reserved(&tmp.0, 100.).unwrap().is_none());
        refresh(&tmp.0, 100., &Samples::new(), 2., &Source::default()).unwrap();
        assert!(!path.exists());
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
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source).unwrap();
        assert!(reserved(&tmp.0, 0.).unwrap().unwrap().provisional);
        let p = source.process.as_mut().unwrap();
        p.ticks += 300;
        p.rss += 4096;
        refresh(&tmp.0, 12.0, &prior, 2.0, &source).unwrap();
        let state = reserved(&tmp.0, 0.).unwrap().unwrap();
        assert!(!state.provisional);
        assert_eq!(state.cpu, 1.5);
        assert_eq!(state.extra_ram, 4096);

        source.process.as_mut().unwrap().start += 1;
        refresh(&tmp.0, 14.0, &prior, 2.0, &source).unwrap();
        assert!(reserved(&tmp.0, 14.0).unwrap().is_none());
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
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source).unwrap();
        source.process.as_mut().unwrap().rss = 2 * GIB;
        let current = refresh(&tmp.0, 12.0, &prior, 2.0, &source).unwrap();
        refresh(&tmp.0, 14.0, &current, 2.0, &source).unwrap();
        let state = reserved(&tmp.0, 0.).unwrap().unwrap();
        assert_eq!(state.rss, 2 * GIB);
        assert_eq!(state.extra_ram, 6 * GIB);
        assert!(!state.provisional);
    }

    #[test]
    fn rss_peak_expires_after_five_minutes() {
        let tmp = Temp::new();
        let mut source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source).unwrap();
        source.process.as_mut().unwrap().rss = 2 * GIB;
        let current = refresh(&tmp.0, 310.0, &prior, 300.0, &source).unwrap();
        assert_eq!(reserved(&tmp.0, 0.).unwrap().unwrap().extra_ram, 6 * GIB);
        refresh(&tmp.0, 312.0, &current, 2.0, &source).unwrap();
        let state = reserved(&tmp.0, 0.).unwrap().unwrap();
        assert_eq!(state.extra_ram, 0);
        assert_eq!(state.rss_history.len(), 2);
    }

    #[test]
    fn initial_ram_remains_a_floor_after_sampling() {
        let tmp = Temp::new();
        let mut source = reserve_process(&tmp.0, 2 * GIB, 6 * GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source).unwrap();
        let state = reserved(&tmp.0, 0.).unwrap().unwrap();
        assert_eq!(state.extra_ram, 6 * GIB);
        assert!(state.provisional);

        let current = refresh(&tmp.0, 12.0, &prior, 2.0, &source).unwrap();
        let state = reserved(&tmp.0, 0.).unwrap().unwrap();
        assert!(!state.provisional);
        assert_eq!(state.extra_ram, 4 * GIB);

        let observed = tmp.0.join("observed");
        let mut legacy: serde_json::Value = read(&observed).unwrap().unwrap();
        legacy.as_object_mut().unwrap().remove("rss_history");
        legacy["extra_ram"] = 0.into();
        atomic(&observed, &legacy).unwrap();
        assert_eq!(reserved(&tmp.0, 0.).unwrap().unwrap().extra_ram, 4 * GIB);

        source.process.as_mut().unwrap().rss = 7 * GIB;
        let grown = refresh(&tmp.0, 14.0, &current, 2.0, &source).unwrap();
        assert_eq!(reserved(&tmp.0, 0.).unwrap().unwrap().extra_ram, 5 * GIB);
        refresh(&tmp.0, 16.0, &grown, 2.0, &source).unwrap();
        assert_eq!(reserved(&tmp.0, 0.).unwrap().unwrap().extra_ram, 0);
    }

    #[test]
    fn rss_history_clears_when_the_reservation_ends() {
        let tmp = Temp::new();
        let source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source).unwrap();
        refresh(&tmp.0, 12.0, &prior, 2.0, &Source::default()).unwrap();
        assert!(reserved(&tmp.0, 0.).unwrap().is_none());
        let state: Observation = read(&tmp.0.join("observed")).unwrap().unwrap();
        assert!(state.rss_history.is_empty());

        let source = reserve_process(&tmp.0, 2 * GIB, GIB);
        refresh(&tmp.0, 14.0, &Samples::new(), 2.0, &source).unwrap();
        assert_eq!(reserved(&tmp.0, 0.).unwrap().unwrap().extra_ram, GIB);
    }

    #[test]
    fn replacement_reservation_starts_fresh_without_an_idle_sample() {
        let tmp = Temp::new();
        let source = reserve_process(&tmp.0, 8 * GIB, GIB);
        let prior = refresh(&tmp.0, 10.0, &Samples::new(), 2.0, &source).unwrap();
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
        let state = reserved(&tmp.0, 0.).unwrap().unwrap();
        assert!(state.provisional);
        assert_eq!(state.extra_ram, GIB);
        assert_eq!(state.rss, 0);

        refresh(&tmp.0, 12.0, &prior, 2.0, &source).unwrap();
        assert_eq!(reserved(&tmp.0, 0.).unwrap().unwrap().extra_ram, 0);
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

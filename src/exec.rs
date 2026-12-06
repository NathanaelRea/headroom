use crate::{
    db::Fallible,
    proto::{self, Payload, Request},
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::{ffi::OsStringExt, fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(data)
}

pub fn exec_job(id: i64, runtime: &Path, instance: &str) -> Fallible<()> {
    let file = runtime.join("env").join(id.to_string());
    let bytes = fs::read(&file)?;
    fs::remove_file(file)?;
    let payload: Payload = serde_json::from_slice(&bytes)?;
    let raw_env = payload
        .raw_env
        .into_iter()
        .map(|(key, value)| (OsString::from_vec(key), OsString::from_vec(value)));
    // Command's Unix exec uses the configured child PATH for executable lookup.
    Err(Command::new(&payload.argv[0])
        .args(&payload.argv[1..])
        .env_clear()
        .env("PATH", "/bin:/usr/bin")
        .envs(payload.env)
        .envs(raw_env)
        .env("HEADROOM_ACTIVE", "1")
        .env("HEADROOM_JOB", id.to_string())
        .env("HEADROOM_INSTANCE", instance)
        .exec()
        .into())
}

pub fn cgroup() -> io::Result<PathBuf> {
    let contents = fs::read_to_string("/proc/self/cgroup")?;
    let path = contents
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| io::Error::other("unified cgroup missing"))?;
    Ok(Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

#[derive(Serialize, Deserialize)]
pub struct ResultRecord {
    #[serde(default)]
    pub finished: Option<f64>,
    #[serde(default)]
    pub host_ticks: Option<crate::host::CpuTicks>,
    #[serde(default)]
    pub batch_usage_usec: Option<u64>,
    #[serde(default)]
    pub batch_throttled: Option<u64>,
    #[serde(default)]
    pub batch_cpu_max: Option<String>,
    pub service_result: String,
    pub exit_kind: String,
    pub exit_status: String,
    pub peak_rss_bytes: Option<u64>,
    pub job_cpu_seconds: Option<f64>,
}

impl ResultRecord {
    pub fn code(&self) -> i32 {
        match self.exit_kind.as_str() {
            "exited" => self.exit_status.parse().unwrap_or(1),
            "killed" | "dumped" => 128 + signal_number(&self.exit_status).unwrap_or(1),
            _ => 1,
        }
    }
}

unsafe extern "C" {
    fn sigabbrev_np(number: libc::c_int) -> *const libc::c_char;
}
fn signal_number(status: &str) -> Option<i32> {
    if let Ok(number) = status.parse() {
        return Some(number);
    }
    let name = status.strip_prefix("SIG").unwrap_or(status);
    (1..libc::SIGRTMIN())
        .find(|&number| {
            // glibc returns a static abbreviation or null for an unknown signal.
            let abbreviation = unsafe { sigabbrev_np(number) };
            !abbreviation.is_null()
                && unsafe { std::ffi::CStr::from_ptr(abbreviation) }.to_bytes() == name.as_bytes()
        })
        .or_else(|| {
            if name == "RTMIN" {
                return Some(libc::SIGRTMIN());
            }
            if name == "RTMAX" {
                return Some(libc::SIGRTMAX());
            }
            if let Some(offset) = name
                .strip_prefix("RTMIN+")
                .and_then(|value| value.parse::<i32>().ok())
            {
                return Some(libc::SIGRTMIN() + offset);
            }
            name.strip_prefix("RTMAX-")
                .and_then(|value| value.parse::<i32>().ok())
                .map(|offset| libc::SIGRTMAX() - offset)
        })
}

pub fn record(id: i64, runtime: &Path, state: &Path) -> Fallible<()> {
    let cg = cgroup().ok();
    let read = |file| fs::read_to_string(cg.as_ref()?.join(file)).ok();
    let batch = cg
        .as_deref()
        .and_then(Path::parent)
        .and_then(|group| crate::host::cpu_stat(group).ok());
    let result = ResultRecord {
        finished: Some(crate::host::wall_time()),
        host_ticks: crate::host::host_ticks(Path::new("/proc")).ok(),
        batch_usage_usec: batch.map(|stat| stat.usage_usec),
        batch_throttled: batch.and_then(|stat| stat.nr_throttled),
        batch_cpu_max: cg
            .as_deref()
            .and_then(Path::parent)
            .and_then(|group| fs::read_to_string(group.join("cpu.max")).ok())
            .map(|text| text.trim().to_owned()),
        service_result: env::var("SERVICE_RESULT").unwrap_or_default(),
        exit_kind: env::var("EXIT_CODE").unwrap_or_default(),
        exit_status: env::var("EXIT_STATUS").unwrap_or_default(),
        peak_rss_bytes: read("memory.peak").and_then(|value| value.trim().parse().ok()),
        job_cpu_seconds: read("cpu.stat")
            .and_then(|value| {
                value
                    .lines()
                    .find_map(|line| line.strip_prefix("usage_usec "))?
                    .parse::<f64>()
                    .ok()
            })
            .map(|usec| usec / 1e6),
    };
    let results = state.join("results");
    let temp = results.join(format!(".{id}.{}.tmp", std::process::id()));
    write_private(&temp, &serde_json::to_vec(&result)?)?;
    fs::rename(temp, results.join(format!("{id}.json")))?;
    let _ = poke(&runtime.join("sock"));
    Ok(())
}

pub fn poke(path: &Path) -> io::Result<()> {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let fd = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    net::connect(&fd, &SocketAddrUnix::new(path)?)?;
    let socket = UnixStream::from(fd);
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_millis(100)))?;
    proto::send(&socket, &Request::Poke, &[])
}

//! See docs/scheduler-redesign.md.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub type CpuTicks = (u64, u64);
pub type CpuSample = BTreeMap<usize, CpuTicks>;
pub type CpuTopology = BTreeMap<usize, BTreeSet<usize>>;

#[derive(Clone, Debug, Default)]
pub struct HostSnapshot {
    pub mem_total_bytes: u64,
    pub mem_available_bytes: u64,
    pub memory_some_avg10: f64,
    pub cpus: CpuSample,
    pub batch_used_bytes: u64,
    pub job_non_file_bytes: BTreeMap<(i64, u32), u64>,
    pub batch_non_file_bytes: u64,
    pub cgroups: Vec<CgroupMemory>,
}

#[derive(Clone, Debug)]
pub struct CgroupMemory {
    pub name: String,
    pub used_bytes: u64,
    pub memory_max: Option<u64>,
    pub memory_high: Option<u64>,
}

impl HostSnapshot {
    pub fn read(proc_root: &Path, cgroup_root: &Path, batch: &Path) -> io::Result<Self> {
        Ok(Self::read_with_ticks(proc_root, cgroup_root, batch)?.0)
    }

    pub fn read_with_ticks(
        proc_root: &Path,
        cgroup_root: &Path,
        batch: &Path,
    ) -> io::Result<(Self, CpuTicks)> {
        let data = fs::read_to_string(proc_root.join("stat"))?;
        let (mem_total_bytes, mem_available_bytes) = host_memory(proc_root)?;
        let (batch_non_file_bytes, batch_used_bytes, cgroups) = cgroup_memory(cgroup_root, batch)?;
        Ok((
            Self {
                mem_total_bytes,
                mem_available_bytes,
                memory_some_avg10: memory_pressure(proc_root)?,
                cpus: parse_cpu_sample(&data)?,
                batch_used_bytes,
                job_non_file_bytes: BTreeMap::new(),
                batch_non_file_bytes,
                cgroups,
            },
            parse_host_ticks(&data)?,
        ))
    }
}

fn invalid(field: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid or missing {field}"),
    )
}

fn number<T: std::str::FromStr>(value: Option<&str>, field: &str) -> io::Result<T> {
    value
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| invalid(field))
}

pub fn host_memory(proc_root: &Path) -> io::Result<(u64, u64)> {
    let data = fs::read_to_string(proc_root.join("meminfo"))?;
    let read = |key: &str| -> io::Result<u64> {
        let kib: u64 = number(
            data.lines()
                .find_map(|line| line.strip_prefix(key))
                .and_then(|rest| rest.split_whitespace().next()),
            key,
        )?;
        kib.checked_mul(1024).ok_or_else(|| invalid(key))
    };
    Ok((read("MemTotal:")?, read("MemAvailable:")?))
}

pub fn memory_pressure(proc_root: &Path) -> io::Result<f64> {
    let data = fs::read_to_string(proc_root.join("pressure/memory"))?;
    number(
        data.lines()
            .find_map(|line| line.strip_prefix("some "))
            .and_then(|rest| {
                rest.split_whitespace()
                    .find_map(|field| field.strip_prefix("avg10="))
            }),
        "some avg10",
    )
}

fn cpu_ticks(mut fields: impl Iterator<Item = impl AsRef<str>>) -> io::Result<CpuTicks> {
    let mut counts = [0_u64; 8];
    for count in &mut counts {
        *count = number(
            fields.next().as_ref().map(AsRef::as_ref),
            "/proc/stat CPU ticks",
        )?;
    }
    Ok((counts.iter().sum(), counts[3] + counts[4]))
}

fn parse_cpu_sample(data: &str) -> io::Result<CpuSample> {
    data.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let cpu = fields.next()?.strip_prefix("cpu")?.parse::<usize>().ok()?;
            Some(cpu_ticks(fields).map(|ticks| (cpu, ticks)))
        })
        .collect()
}

pub fn host_ticks(proc_root: &Path) -> io::Result<CpuTicks> {
    let data = fs::read_to_string(proc_root.join("stat"))?;
    parse_host_ticks(&data)
}

fn parse_host_ticks(data: &str) -> io::Result<CpuTicks> {
    let mut fields = data.split_whitespace();
    if fields.next() != Some("cpu") {
        return Err(invalid("/proc/stat aggregate CPU line"));
    }
    cpu_ticks(fields)
}

pub fn wall_time() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn interval_ticks(before: CpuTicks, after: CpuTicks) -> Option<(u64, u64)> {
    let total = after.0.checked_sub(before.0).filter(|total| *total > 0)?;
    let idle = after.1.saturating_sub(before.1).min(total);
    Some((total, total - idle))
}

fn keyed<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    data.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == key).then(|| fields.next()).flatten()
    })
}

pub fn cgroup_used(group: &Path) -> io::Result<u64> {
    Ok(cgroup_usage(group)?.1)
}

pub fn cgroup_non_file(group: &Path) -> io::Result<u64> {
    Ok(cgroup_usage(group)?.0)
}

fn cgroup_usage(group: &Path) -> io::Result<(u64, u64)> {
    let current = number::<u64>(
        Some(fs::read_to_string(group.join("memory.current"))?.trim()),
        "memory.current",
    )?;
    let stats = fs::read_to_string(group.join("memory.stat"))?;
    let file = number(keyed(&stats, "file"), "file")?;
    let inactive_file = number(keyed(&stats, "inactive_file"), "inactive_file")?;
    Ok((
        current.saturating_sub(file),
        current.saturating_sub(inactive_file),
    ))
}

fn limit(group: &Path, name: &str) -> io::Result<Option<u64>> {
    let value = fs::read_to_string(group.join(name))?;
    match value.trim() {
        "max" => Ok(None),
        value => number(Some(value), name).map(Some),
    }
}

/// Return actual batch usage (zero if absent) and the nearest existing ancestor chain,
/// ordered from the batch toward the cgroup v2 mount and excluding the mount itself.
fn cgroup_memory(root: &Path, batch: &Path) -> io::Result<(u64, u64, Vec<CgroupMemory>)> {
    let relative = batch
        .strip_prefix(root)
        .map_err(|_| invalid("batch cgroup path"))?;
    if relative
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(invalid("batch cgroup path"));
    }
    let mut chain = Vec::new();
    let mut batch_non_file = 0;
    let mut batch_used = 0;
    for group in batch.ancestors().take_while(|group| *group != root) {
        let sample = || -> io::Result<(u64, CgroupMemory)> {
            let (non_file_bytes, used_bytes) = cgroup_usage(group)?;
            Ok((
                non_file_bytes,
                CgroupMemory {
                    name: group
                        .file_name()
                        .ok_or_else(|| invalid("cgroup name"))?
                        .to_string_lossy()
                        .into_owned(),
                    used_bytes,
                    memory_max: limit(group, "memory.max")?,
                    memory_high: limit(group, "memory.high")?,
                },
            ))
        };
        match sample() {
            Ok((non_file_bytes, memory)) => {
                if group == batch {
                    batch_non_file = non_file_bytes;
                    batch_used = memory.used_bytes;
                }
                chain.push(memory);
            }
            // A transient slice can disappear between any two reads.
            Err(error) if error.kind() == io::ErrorKind::NotFound && !group.try_exists()? => (),
            Err(error) => return Err(error),
        }
    }
    Ok((batch_non_file, batch_used, chain))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuStat {
    pub usage_usec: u64,
    pub nr_throttled: Option<u64>,
}

pub fn cpu_stat(group: &Path) -> io::Result<CpuStat> {
    let data = fs::read_to_string(group.join("cpu.stat"))?;
    Ok(CpuStat {
        usage_usec: number(keyed(&data, "usage_usec"), "usage_usec")?,
        nr_throttled: keyed(&data, "nr_throttled")
            .map(|value| number(Some(value), "nr_throttled"))
            .transpose()?,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub start: u64,
    pub ticks: u64,
    pub rss: u64,
    pub name: String,
    pub exec_stack: u64,
}

#[derive(Clone, Debug)]
pub struct CgroupProcess {
    pub parent: u32,
    pub rss: u64,
}

fn page_size() -> u64 {
    // SAFETY: sysconf with this constant takes no additional arguments.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
}

fn parse_stat(data: &str) -> io::Result<(&str, Vec<&str>)> {
    let (name, rest) = data
        .rsplit_once(") ")
        .ok_or_else(|| invalid("process stat"))?;
    let (_, name) = name
        .split_once('(')
        .ok_or_else(|| invalid("process stat name"))?;
    Ok((name, rest.split_whitespace().collect()))
}

pub fn process(proc_root: &Path, pid: u32) -> io::Result<Option<Process>> {
    let path = proc_root.join(pid.to_string());
    let read = || -> io::Result<Option<Process>> {
        // SAFETY: getuid has no preconditions.
        if fs::metadata(&path)?.uid() != unsafe { libc::getuid() } {
            return Ok(None);
        }
        process_stat(pid, &fs::read(path.join("stat"))?)
    };
    match read() {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        result => result,
    }
}

pub fn process_stat(pid: u32, data: &[u8]) -> io::Result<Option<Process>> {
    let data = String::from_utf8_lossy(data);
    let (name, fields) = parse_stat(&data)?;
    if matches!(fields.first(), Some(&("Z" | "X"))) {
        return Ok(None);
    }
    let field = |index: usize| fields.get(index).copied();
    Ok(Some(Process {
        pid,
        start: number(field(19), "starttime")?,
        ticks: number::<u64>(field(11), "utime")? + number::<u64>(field(12), "stime")?,
        rss: rss_bytes(field(21))?,
        name: name.into(),
        exec_stack: field(25).and_then(|field| field.parse().ok()).unwrap_or(0),
    }))
}

fn rss_bytes(field: Option<&str>) -> io::Result<u64> {
    Ok(number::<i64>(field, "rss")?.max(0) as u64 * page_size())
}

pub fn cgroup_processes(
    proc_root: &Path,
    group: &Path,
) -> io::Result<BTreeMap<u32, CgroupProcess>> {
    let data = fs::read_to_string(group.join("cgroup.procs"))?;
    let mut processes = BTreeMap::new();
    for pid in data.split_whitespace() {
        let pid = number(Some(pid), "cgroup.procs PID")?;
        if let std::collections::btree_map::Entry::Vacant(entry) = processes.entry(pid) {
            let read = || -> io::Result<CgroupProcess> {
                let data = fs::read(proc_root.join(format!("{pid}/stat")))?;
                let data = String::from_utf8_lossy(&data);
                let (_, fields) = parse_stat(&data)?;
                Ok(CgroupProcess {
                    parent: number(fields.get(1).copied(), "ppid")?,
                    rss: rss_bytes(fields.get(21).copied())?,
                })
            };
            if let Ok(process) = read() {
                entry.insert(process);
            }
        }
    }
    Ok(processes)
}

pub fn process_tree_rss(processes: &BTreeMap<u32, CgroupProcess>, root_pid: u32) -> Option<u64> {
    processes.get(&root_pid)?;
    let mut children = BTreeMap::<_, Vec<_>>::new();
    for (&pid, process) in processes {
        children.entry(process.parent).or_default().push(pid);
    }
    let mut seen = BTreeSet::new();
    let mut pending = vec![root_pid];
    let mut rss = 0;
    while let Some(pid) = pending.pop() {
        if seen.insert(pid) {
            rss += processes[&pid].rss;
            pending.extend(children.get(&pid).into_iter().flatten().copied());
        }
    }
    Some(rss)
}

pub fn tree_rss_bytes(proc_root: &Path, group: &Path, root_pid: u32) -> io::Result<Option<u64>> {
    Ok(process_tree_rss(
        &cgroup_processes(proc_root, group)?,
        root_pid,
    ))
}

pub fn cgroup_tree_processes(
    proc_root: &Path,
    group: &Path,
) -> io::Result<BTreeMap<u32, CgroupProcess>> {
    let mut processes = cgroup_processes(proc_root, group)?;
    for child in fs::read_dir(group)? {
        let child = child?;
        if child.file_type()?.is_dir()
            && let Ok(descendants) = cgroup_tree_processes(proc_root, &child.path())
        {
            processes.extend(descendants);
        }
    }
    Ok(processes)
}

pub fn cpu_topology(sys_root: &Path, cpus: &BTreeSet<usize>) -> CpuTopology {
    cpus.iter()
        .map(|&cpu| {
            let path = sys_root.join(format!(
                "devices/system/cpu/cpu{cpu}/topology/thread_siblings"
            ));
            let siblings = fs::read_to_string(path)
                .ok()
                .and_then(|mask| parse_siblings(&mask))
                .unwrap_or_else(|| BTreeSet::from([cpu]));
            (cpu, siblings)
        })
        .collect()
}

fn parse_siblings(mask: &str) -> Option<BTreeSet<usize>> {
    let digits = mask.trim().replace(',', "");
    if digits.is_empty() {
        return None;
    }
    let mut cpus = BTreeSet::new();
    for (nibble, digit) in digits.chars().rev().enumerate() {
        let bits = digit.to_digit(16)?;
        for bit in 0..4 {
            if bits & (1 << bit) != 0 {
                cpus.insert(nibble * 4 + bit);
            }
        }
    }
    Some(cpus)
}

pub fn sched_getaffinity(pid: libc::pid_t) -> io::Result<BTreeSet<usize>> {
    let word_bytes = std::mem::size_of::<libc::c_ulong>();
    let word_bits = word_bytes * 8;
    let mut words = vec![0 as libc::c_ulong; 1024 / word_bits];
    loop {
        // SAFETY: the aligned buffer is writable for the supplied byte count.
        let result = unsafe {
            libc::sched_getaffinity(pid, words.len() * word_bytes, words.as_mut_ptr().cast())
        };
        if result == 0 {
            return Ok(words
                .iter()
                .enumerate()
                .flat_map(|(i, &word)| {
                    (0..word_bits)
                        .filter(move |bit| word & (1 << bit) != 0)
                        .map(move |bit| i * word_bits + bit)
                })
                .collect());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINVAL) {
            return Err(error);
        }
        words.resize(words.len() * 2, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_uses_nearest_existing_batch_ancestor() {
        let dir = std::env::temp_dir().join(format!("hr-snapshot-{}", std::process::id()));
        let proc_root = dir.join("proc");
        let cgroup_root = dir.join("cgroup");
        let parent = cgroup_root.join("background.slice");
        fs::create_dir_all(proc_root.join("pressure")).unwrap();
        fs::create_dir_all(&parent).unwrap();
        for (path, data) in [
            (
                proc_root.join("meminfo"),
                "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
            ),
            (
                proc_root.join("pressure/memory"),
                "some avg10=2.5 avg60=1.0\n",
            ),
            (
                proc_root.join("stat"),
                "cpu 1 2 3 4 5 6 7 8 100 200\ncpu4 1 2 3 4 5 6 7 8\n",
            ),
            (parent.join("memory.current"), "150\n"),
            (parent.join("memory.stat"), "file 80\ninactive_file 50\n"),
            (parent.join("memory.max"), "200\n"),
            (parent.join("memory.high"), "max\n"),
            (parent.join("cpu.stat"), "usage_usec 12\nnr_throttled 2\n"),
        ] {
            fs::write(path, data).unwrap();
        }
        let batch = parent.join("background-headroomDev.slice");
        let snapshot = HostSnapshot::read(&proc_root, &cgroup_root, &batch).unwrap();
        assert_eq!(snapshot.mem_total_bytes, 1024 * 1024);
        assert_eq!(snapshot.mem_available_bytes, 512 * 1024);
        assert_eq!(snapshot.memory_some_avg10, 2.5);
        assert_eq!(snapshot.cpus, BTreeMap::from([(4, (36, 9))]));
        assert_eq!(host_ticks(&proc_root).unwrap(), (36, 9));
        assert_eq!(snapshot.batch_non_file_bytes, 0);
        assert_eq!(snapshot.batch_used_bytes, 0);
        assert_eq!(snapshot.cgroups.len(), 1);
        let ancestor = &snapshot.cgroups[0];
        assert_eq!(ancestor.name, "background.slice");
        assert_eq!(ancestor.used_bytes, 100);
        assert_eq!(ancestor.memory_max, Some(200));
        assert_eq!(ancestor.memory_high, None);
        assert_eq!(
            cpu_stat(&parent).unwrap(),
            CpuStat {
                usage_usec: 12,
                nr_throttled: Some(2)
            }
        );
        assert_eq!(
            parse_siblings("00000001,00000010\n"),
            Some(BTreeSet::from([4, 32]))
        );
        let snapshot = HostSnapshot::read(&proc_root, &cgroup_root, &parent).unwrap();
        assert_eq!(snapshot.batch_non_file_bytes, 70);
        assert_eq!(snapshot.batch_used_bytes, 100);
        assert_eq!(cgroup_used(&parent).unwrap(), 100);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tree_memory_excludes_other_commands_and_counts_children() {
        let dir = std::env::temp_dir().join(format!("hr-tree-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("cgroup.procs"), "10 11 12 13 13 14").unwrap();
        for (pid, parent, pages) in [(10, 1, 20), (11, 10, 30), (12, 11, 5), (13, 1, 100)] {
            let path = dir.join(pid.to_string());
            fs::create_dir(&path).unwrap();
            fs::write(
                path.join("stat"),
                format!(
                    "{pid} (unusual ) name) S {parent} {}{pages}",
                    "0 ".repeat(19)
                ),
            )
            .unwrap();
        }
        let members = cgroup_processes(&dir, &dir).unwrap();
        assert_eq!(process_tree_rss(&members, 10), Some(55 * page_size()));
        assert_eq!(
            cgroup_tree_processes(&dir, &dir)
                .unwrap()
                .values()
                .map(|process| process.rss)
                .sum::<u64>(),
            155 * page_size()
        );
        assert_eq!(process(&dir, 10).unwrap().unwrap().name, "unusual ) name");
        fs::remove_dir_all(dir).unwrap();
    }
}

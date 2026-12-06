//! Queue and history display.
use crate::{
    admission::Reservation,
    control,
    db::{self, Fallible},
    host,
    paths::Paths,
    user_work,
};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::{
    io::{self, IsTerminal, Write},
    path::Path,
};

pub(crate) const GIB: f64 = 1_073_741_824.0;
pub const LIVE_ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l";
pub const LIVE_EXIT: &str = "\x1b[?7h\x1b[?25h\x1b[?1049l";
pub const LIVE_REFRESH: std::time::Duration = std::time::Duration::from_secs(1);
const RECENT_LAUNCH_SECONDS: f64 = 300.0;

#[derive(Clone, Copy, Default)]
pub struct Display {
    /// None means output is redirected.
    pub width: Option<usize>,
    pub color: bool,
}

impl Display {
    pub fn stdout() -> Self {
        let tty = io::stdout().is_terminal();
        Self {
            width: tty.then(|| {
                let mut size: libc::winsize = unsafe { std::mem::zeroed() };
                // TIOCGWINSZ initializes size on a terminal.
                unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
                std::env::var("COLUMNS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .filter(|&v| v > 0)
                    .unwrap_or(if size.ws_col == 0 {
                        80
                    } else {
                        size.ws_col.into()
                    })
            }),
            color: tty
                && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
                && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref()),
        }
    }
}

pub(crate) fn styled(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.into()
    }
}

fn bar(used: f64, total: f64, width: usize, color: &str, remainder: &str, ansi: bool) -> String {
    let filled = if total > 0.0 {
        (width as f64 * (used / total).clamp(0.0, 1.0)).round_ties_even() as usize
    } else {
        0
    };
    let segment = |count: usize, mark: &str, code| {
        if count == 0 {
            String::new()
        } else {
            styled(&mark.repeat(count), code, ansi)
        }
    };
    format!(
        "[{}{}]",
        segment(filled, "#", color),
        segment(width - filled, ".", remainder)
    )
}

fn general(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    if !(-4..6).contains(&exponent) {
        return format!(
            "{}e{exponent:+03}",
            mantissa.trim_end_matches('0').trim_end_matches('.')
        );
    }
    let fixed = format!("{value:.*}", (5 - exponent) as usize);
    if fixed.contains('.') {
        fixed.trim_end_matches('0').trim_end_matches('.').into()
    } else {
        fixed
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Executing,
    Waiting,
    Starting,
    Queued,
    Finished,
    Interrupted,
    Canceled,
}

pub struct StatusRow {
    pub id: i64,
    pub state: State,
    pub exit_code: Option<i32>,
    pub oom: bool,
    pub memory_gib: f64,
    pub spike_gib: Option<f64>,
    pub memory_sample_runs: Option<i64>,
    pub used_bytes: Option<u64>,
    pub quiet: bool,
    pub exclusive: Vec<String>,
    pub pin_cpu: Option<u32>,
    pub reason: String,
    pub attempt: u32,
    pub retry_reason: Option<String>,
    pub error_message: Option<String>,
    pub argv: Vec<String>,
    pub label: String,
    pub cwd: String,
    pub blocking: bool,
    pub submitted: f64,
    pub started: Option<f64>,
    pub finished: Option<f64>,
}

impl StatusRow {
    fn launch_error(&self) -> Option<&str> {
        self.error_message
            .as_deref()
            .filter(|_| self.state == State::Interrupted)
    }
}

#[derive(Default)]
pub struct StatusSnapshot {
    pub rows: Vec<StatusRow>,
    pub now: f64,
    pub host_memory: Option<(u64, u64)>,
    pub batch_used_bytes: Option<u64>,
    pub admission_reason: String,
    pub reservation: Option<(Reservation, Option<f64>)>,
    pub tracked: Vec<user_work::Tracked>,
    pub outside: Option<user_work::OutsideStatus>,
}

pub(crate) fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty()
                || !arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
            {
                format!("'{}'", arg.replace('\'', "'\"'\"'"))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.into();
    }
    text.chars()
        .take(width.saturating_sub(1))
        .chain(['…'])
        .collect()
}

pub fn render_status(
    out: &mut impl Write,
    snapshot: &StatusSnapshot,
    id: Option<i64>,
    all: bool,
    display: Display,
) -> Fallible<()> {
    let StatusSnapshot {
        rows,
        now,
        host_memory,
        batch_used_bytes,
        admission_reason,
        reservation,
        tracked,
        outside,
    } = snapshot;
    let visible = |row: &&StatusRow| row.state != State::Canceled || row.started.is_some();
    let mut selected: Vec<_> = rows
        .iter()
        .filter(visible)
        .filter(|row| id.is_none_or(|id| id == row.id))
        .collect();
    if let Some(id) = id {
        if selected.is_empty() {
            return Err(format!("unknown job {id}").into());
        }
    } else {
        let count = |state| rows.iter().filter(|row| row.state == state).count();
        writeln!(
            out,
            "{}",
            styled(
                &format!(
                    "{} executing   {} waiting for admission   {} queued",
                    count(State::Executing),
                    count(State::Waiting),
                    count(State::Queued)
                ),
                "1",
                display.color
            )
        )?;
    }
    if let Some((total, available)) = host_memory {
        let used = total.saturating_sub(*available) as f64;
        writeln!(
            out,
            "RAM {}  {:.1} used / {:.1} available GiB",
            bar(used, *total as f64, 20, "34", "32", display.color),
            used / GIB,
            *available as f64 / GIB
        )?;
    }
    let committed: f64 = rows
        .iter()
        .filter(|row| matches!(row.state, State::Executing | State::Starting))
        .map(|row| row.memory_gib)
        .sum();
    let recent_failure = rows
        .iter()
        .filter(|row| {
            row.started.is_some()
                && (matches!(row.state, State::Executing | State::Finished)
                    || row.launch_error().is_some())
        })
        .max_by(|a, b| {
            a.started
                .unwrap_or_default()
                .total_cmp(&b.started.unwrap_or_default())
                .then(a.id.cmp(&b.id))
        })
        .filter(|row| {
            row.finished
                .is_some_and(|finished| *now - finished <= RECENT_LAUNCH_SECONDS)
        })
        .and_then(StatusRow::launch_error);
    let broken;
    let admission = if let Some(error) = recent_failure {
        let summary = error.lines().next().unwrap_or_default();
        broken = styled(
            &format!("broken — last launch failed: {summary}"),
            "31",
            display.color,
        );
        &broken
    } else if !admission_reason.is_empty() {
        admission_reason
    } else if reservation.is_some() {
        "limited by user reservation"
    } else {
        "open"
    };
    if let Some(used) = batch_used_bytes {
        let used = *used as f64;
        writeln!(
            out,
            "Jobs {}  {:.1} allocated / {} committed GiB",
            bar(
                used,
                committed * GIB,
                20,
                if used > committed * GIB { "33" } else { "36" },
                "90",
                display.color
            ),
            used / GIB,
            general(committed)
        )?;
        writeln!(out, "Admission: {admission}")?;
    } else {
        writeln!(
            out,
            "Admission: {admission}   |   {} GiB committed",
            general(committed)
        )?;
    }
    if let Some((reservation, until)) = reservation {
        write!(out, "User reservation: {}", reservation.description())?;
        if let Some(until) = until {
            let seconds = (until - *now).ceil() as u64;
            if seconds >= 60 {
                write!(out, " | {}m {:02}s remaining", seconds / 60, seconds % 60)?;
            } else {
                write!(out, " | {seconds}s remaining")?;
            }
        }
        writeln!(out)?;
    }
    for process in tracked {
        let pid = process.identity.pid;
        if process.name.is_empty() {
            writeln!(out, "User process: PID {pid} | awaiting sample")?;
        } else {
            let phase = if process.measured {
                "handed off"
            } else {
                "awaiting activity"
            };
            writeln!(
                out,
                "User process: {} ({pid}) | {:.1} CPUs, {:.2} GiB RSS | {phase}",
                process.name,
                process.cpu,
                process.rss as f64 / GIB
            )?;
        }
    }
    if let Some(outside) = outside {
        writeln!(
            out,
            "Outside load: {:.1} CPUs / {:.1} GiB",
            outside.cpus,
            outside.memory_bytes as f64 / GIB
        )?;
    }
    let rank = |state: State| state.min(State::Finished);
    selected.sort_by_key(|row| (rank(row.state), row.id));
    let hidden = if id.is_none() && !all {
        let finished = selected
            .iter()
            .filter(|row| row.state >= State::Finished)
            .count();
        let hidden = finished.saturating_sub(5);
        let active = selected.len() - finished;
        selected.drain(active..active + hidden);
        hidden
    } else {
        0
    };
    if selected.is_empty() {
        return Ok(());
    }
    let earlier_quiet = rows
        .iter()
        .filter(|row| row.quiet && row.state < State::Finished)
        .min_by_key(|row| row.id);
    let cells: Vec<_> = selected
        .iter()
        .map(|row| {
            let (badge, color) = match row.state {
                State::Executing => ("Executing".into(), "32"),
                State::Waiting => ("Waiting".into(), "33"),
                State::Starting => ("Starting".into(), "39"),
                State::Queued => ("Queued".into(), "36"),
                State::Interrupted if row.launch_error().is_some() => {
                    ("Failed to start".into(), "31")
                }
                State::Interrupted => ("Interrupted".into(), "31"),
                State::Canceled => ("Canceled".into(), "39"),
                State::Finished if row.oom => ("Failed (oom)".into(), "31"),
                State::Finished if row.exit_code.unwrap_or(0) != 0 => {
                    (format!("Failed ({})", row.exit_code.unwrap()), "31")
                }
                State::Finished => ("Done".into(), "39"),
            };
            let mut request = general(row.memory_gib);
            if let Some(spike) = row.spike_gib.filter(|&spike| spike > 0.) {
                request.push('+');
                request.push_str(&general(spike));
            }
            let (memory, meter) = match row.used_bytes.filter(|_| row.state == State::Executing) {
                Some(used) => (
                    format!("{:.1}/{request}", used as f64 / GIB),
                    bar(
                        used as f64,
                        row.memory_gib * GIB,
                        6,
                        if used as f64 > row.memory_gib * GIB {
                            "33"
                        } else {
                            "36"
                        },
                        "90",
                        display.color,
                    ),
                ),
                None => (request, String::new()),
            };
            let wait = format!(
                "{}s",
                (row.started.or(row.finished).unwrap_or(*now) - row.submitted) as i64
            );
            (badge, color, memory, meter, wait)
        })
        .collect();
    let bar_width = if cells.iter().any(|cell| !cell.3.is_empty()) {
        8
    } else {
        0
    };
    let memory_header = if bar_width == 0 {
        "REQ GiB"
    } else {
        "RSS/REQ GiB"
    };
    let iw = selected
        .iter()
        .map(|row| row.id.to_string().len() + 1)
        .max()
        .unwrap()
        .max(6);
    let sw = cells.iter().map(|cell| cell.0.len()).max().unwrap().max(9);
    let mw = cells
        .iter()
        .map(|cell| cell.2.len())
        .max()
        .unwrap()
        .max(memory_header.len());
    let ww = cells.iter().map(|cell| cell.4.len()).max().unwrap().max(6);
    let header = format!(
        "{:<iw$} {:<sw$} {memory_header:>mw$}{}  {:>ww$}  MODE   COMMAND / DETAILS",
        "ID",
        "STATE",
        " ".repeat(bar_width),
        "WAIT"
    );
    writeln!(out, "{}", styled(&header, "1", display.color))?;
    for (row, (badge, color, memory, meter, wait)) in selected.into_iter().zip(cells) {
        let task_id = format!("#{}", row.id);
        let mode = if row.quiet { "quiet" } else { "" };
        let suffix = format!("  {wait:>ww$}  {mode:<5}  ");
        let padding = " ".repeat(sw - badge.len());
        let meter = if meter.is_empty() {
            " ".repeat(bar_width)
        } else {
            meter
        };
        let prefix = format!(
            "{task_id:<iw$} {}{padding} {memory:>mw$}{meter}{suffix}",
            styled(&badge, color, display.color)
        );
        let mut command = if row.argv.is_empty() {
            row.label.clone()
        } else {
            shell_join(&row.argv)
        };
        let mut note = match row.state {
            State::Executing => row
                .pin_cpu
                .map(|cpu| format!("pinned to CPU {cpu}"))
                .unwrap_or_default(),
            State::Waiting => row.reason.clone(),
            State::Interrupted => row.launch_error().unwrap_or_default().to_owned(),
            _ => String::new(),
        };
        if note == "waiting for an earlier quiet benchmark"
            && let Some(earlier) = earlier_quiet.filter(|earlier| earlier.id < row.id)
        {
            note.push_str(&format!(" #{}", earlier.id));
        }
        if row.state == State::Waiting
            && let Some(reason) = &row.retry_reason
        {
            let retry = format!("attempt {} after {reason}", row.attempt);
            note = if note.is_empty() {
                retry
            } else {
                format!("{retry}; {note}")
            };
        }
        if id.is_some() {
            writeln!(out, "{prefix}{command}")?;
            writeln!(
                out,
                "       memory source = {}",
                crate::history_model::memory_source(row.memory_sample_runs)
            )?;
            if !note.is_empty() {
                writeln!(out, "       {}", styled(&note, color, display.color))?;
            }
            if !row.exclusive.is_empty() {
                writeln!(out, "       exclusive = {:?}", row.exclusive)?;
            }
            let duration = row
                .started
                .map(|start| format!(" slot={}s", (row.finished.unwrap_or(*now) - start) as i64))
                .unwrap_or_default();
            writeln!(
                out,
                "       wait={wait}{duration}  {}\n       {}",
                row.cwd, row.label
            )?;
            if row.blocking {
                writeln!(out, "       Output went to the caller.")?;
            }
            if row.state != State::Interrupted
                && let Some(message) = &row.error_message
            {
                writeln!(out, "       {message}")?;
            }
        } else {
            let width = display.width.map(|width| {
                width
                    .saturating_sub(iw + sw + mw + 2 + bar_width + suffix.len())
                    .max(1)
            });
            if let Some(width) = width {
                if note.chars().count() > width
                    && let Some((available, needed)) = note.split_once(" GiB available; ")
                    && let Some(needed) = needed.split_once(" GiB needed including desktop reserve")
                {
                    let (needed, suffix) = needed;
                    note = if let Some(spike) = suffix
                        .strip_prefix(" and ")
                        .and_then(|s| s.strip_suffix(" GiB spike buffer"))
                    {
                        format!("{available}/{needed} GiB (+{spike} spike)")
                    } else {
                        format!("{available}/{needed} GiB avail/need")
                    };
                }
                if !note.is_empty() && note.chars().count() + 3 >= width {
                    command.clear();
                }
            }
            let details = match (note.is_empty(), command.is_empty()) {
                (false, false) => format!("{note} | {command}"),
                (false, true) => note,
                _ => command,
            };
            let details = details
                .replace("\r\n", "\n")
                .split_inclusive([
                    '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}',
                    '\u{2029}',
                ])
                .map(|line| {
                    line.trim_end_matches([
                        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}',
                        '\u{2029}',
                    ])
                })
                .collect::<Vec<_>>()
                .join("\\n")
                .replace('\t', "\\t");
            writeln!(
                out,
                "{prefix}{}",
                width.map_or_else(|| details.clone(), |width| clip(&details, width))
            )?;
        }
    }
    if hidden != 0 {
        writeln!(
            out,
            "({hidden} older finished jobs hidden; headroom status --all)"
        )?;
    }
    Ok(())
}

pub fn render_live_frame(
    out: &mut impl Write,
    snapshot: &StatusSnapshot,
    id: Option<i64>,
    all: bool,
    display: Display,
    height: usize,
    clock: &str,
) -> Fallible<()> {
    let mut frame = Vec::new();
    render_status(&mut frame, snapshot, id, all, display)?;
    write!(out, "\x1b[HLive queue   {clock}   Ctrl-C to exit\x1b[K")?;
    for line in std::str::from_utf8(&frame)?
        .lines()
        .take(height.saturating_sub(1))
    {
        write!(out, "\n{line}\x1b[K")?;
    }
    write!(out, "\x1b[J")?;
    Ok(())
}

/// Read the queue using the current DB schema. The daemon integration supplies
/// the same snapshot to the live renderer on each refresh.
pub fn snapshot(paths: &Paths) -> Fallible<StatusSnapshot> {
    let db = db::read_only(paths)?;
    // The admission migration added both wait_category and error_message.
    let (has_category, has_exclusive, has_memory_source, has_attempts, has_spike): (
        bool,
        bool,
        bool,
        bool,
        bool,
    ) = db.query_row(
        "SELECT coalesce(max(name='wait_category'),0),coalesce(max(name='exclusive_resources'),0),
                coalesce(max(name='memory_sample_runs'),0),coalesce(max(name='attempt'),0),
                coalesce(max(name='spike_gib'),0)
         FROM pragma_table_info('jobs')",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    let admission_columns = if has_category {
        "wait_category,error_message"
    } else {
        "NULL,NULL"
    };
    let exclusive_column = if has_exclusive {
        "exclusive_resources"
    } else {
        "'[]'"
    };
    let memory_source_column = if has_memory_source {
        "memory_sample_runs"
    } else {
        "NULL"
    };
    let (queued_column, attempt_columns) = if has_attempts {
        ("coalesce(queued_at,submitted)", "attempt,retry_reason")
    } else {
        ("submitted", "1,NULL")
    };
    let spike_column = if has_spike { "spike_gib" } else { "NULL" };
    let mut query = db.prepare(&format!(
        "SELECT id,state,exit_code,service_result,memory_gib,quiet,pin_cpu,wait_reason,
                argv,label,cwd,blocking,{queued_column},started,finished,{admission_columns},
                {exclusive_column},{memory_source_column},{attempt_columns},{spike_column} FROM jobs"
    ))?;
    let root = Path::new("/sys/fs/cgroup");
    let uid = rustix::process::getuid().as_raw();
    let user_slice = format!("user-{uid}.slice");
    let manager = format!("user@{uid}.service");
    let batch = root
        .join("user.slice")
        .join(user_slice)
        .join(manager)
        .join("background.slice")
        .join(&paths.slice);
    let mut rows = query.query([])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        let state = match row.get::<_, String>(1)?.as_str() {
            "running" => State::Executing,
            "launching" => State::Starting,
            "done" | "oom" => State::Finished,
            "interrupted" => State::Interrupted,
            "canceled" => State::Canceled,
            "waiting" if row.get::<_, Option<String>>(15)?.as_deref() == Some("max_parallel") => {
                State::Queued
            }
            _ => State::Waiting,
        };
        let id = row.get(0)?;
        let attempt = row.get(19)?;
        let used_bytes = (state == State::Executing)
            .then(|| host::cgroup_used(&batch.join(paths.unit(id, attempt))).ok())
            .flatten();
        jobs.push(StatusRow {
            id,
            state,
            used_bytes,
            exit_code: row.get(2)?,
            oom: row.get::<_, Option<String>>(3)?.as_deref() == Some("oom-kill")
                || row.get::<_, String>(1)? == "oom",
            memory_gib: row.get(4)?,
            spike_gib: row.get(21)?,
            memory_sample_runs: row.get(18)?,
            quiet: row.get(5)?,
            exclusive: serde_json::from_str(&row.get::<_, String>(17)?)?,
            pin_cpu: row.get(6)?,
            reason: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            attempt,
            retry_reason: row.get(20)?,
            error_message: row.get(16)?,
            argv: serde_json::from_str(&row.get::<_, String>(8)?)?,
            label: row.get(9)?,
            cwd: row.get(10)?,
            blocking: row.get(11)?,
            submitted: row.get(12)?,
            started: row.get(13)?,
            finished: row.get(14)?,
        });
    }
    let now = host::wall_time();
    let host_memory = host::host_memory(Path::new("/proc")).ok();
    let outside = user_work::OutsideStatus::read(&paths.runtime)?;
    let reservations = user_work::reserved(&paths.control, now)?;
    let reservation = if reservations.active() {
        let config = crate::client::load_config(&paths.config).unwrap_or_default();
        let cpus = match &outside {
            Some(outside) => outside.affinity_cpus,
            None => host::sched_getaffinity(0)?.len(),
        };
        host_memory.map(|(total, _)| (Reservation::new(&config, cpus, total), reservations.until()))
    } else {
        None
    };
    let mut seen = std::collections::BTreeSet::new();
    let tracked = reservations
        .tracked
        .into_values()
        .filter(|process| seen.insert(process.identity.pid))
        .collect();
    Ok(StatusSnapshot {
        rows: jobs,
        now,
        host_memory,
        batch_used_bytes: host::cgroup_used(&batch).ok(),
        admission_reason: control::hold_reason(&paths.control)?.into(),
        reservation,
        tracked,
        outside,
    })
}

pub fn show(paths: &Paths, id: Option<i64>, all: bool) -> Fallible<()> {
    let snapshot = snapshot(paths)?;
    render_status(
        &mut io::stdout().lock(),
        &snapshot,
        id,
        all,
        Display::stdout(),
    )
}

/// Preserve the stored field order in JSON and detail rows.
pub(crate) enum Json {
    Object(Vec<(String, Json)>),
    Array(Vec<Json>),
    Scalar(Value),
}

mod ordered {
    use super::Json;
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    use std::fmt;
    struct Ordered(Json);
    impl<'de> serde::Deserialize<'de> for Ordered {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(OrderedVisitor).map(Self)
        }
    }
    struct OrderedVisitor;
    impl<'de> Visitor<'de> for OrderedVisitor {
        type Value = Json;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("JSON")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Json, M::Error> {
            let mut fields = Vec::new();
            while let Some((key, Ordered(value))) = map.next_entry()? {
                fields.push((key, value));
            }
            Ok(Json::Object(fields))
        }
        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Json, S::Error> {
            let mut values = Vec::new();
            while let Some(Ordered(value)) = seq.next_element()? {
                values.push(value);
            }
            Ok(Json::Array(values))
        }
        fn visit_bool<E: de::Error>(self, value: bool) -> Result<Json, E> {
            Ok(Json::Scalar(value.into()))
        }
        fn visit_i64<E: de::Error>(self, value: i64) -> Result<Json, E> {
            Ok(Json::Scalar(value.into()))
        }
        fn visit_u64<E: de::Error>(self, value: u64) -> Result<Json, E> {
            Ok(Json::Scalar(value.into()))
        }
        fn visit_f64<E: de::Error>(self, value: f64) -> Result<Json, E> {
            Ok(Json::Scalar(value.into()))
        }
        fn visit_str<E: de::Error>(self, value: &str) -> Result<Json, E> {
            Ok(Json::Scalar(value.into()))
        }
        fn visit_unit<E: de::Error>(self) -> Result<Json, E> {
            Ok(Json::Scalar(serde_json::Value::Null))
        }
    }
    pub(super) fn parse(raw: &str) -> serde_json::Result<Json> {
        serde_json::from_str::<Ordered>(raw).map(|ordered| ordered.0)
    }
}

fn json_string(value: &str) -> String {
    let encoded = serde_json::to_string(value).unwrap();
    let mut output = String::new();
    for character in encoded.chars() {
        if character <= '~' {
            output.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                use std::fmt::Write as _;
                write!(output, "\\u{unit:04x}").unwrap();
            }
        }
    }
    output
}

impl Json {
    pub(crate) fn parse(raw: &str) -> serde_json::Result<Self> {
        ordered::parse(raw)
    }
    pub(crate) fn fields(&self) -> &[(String, Self)] {
        match self {
            Self::Object(fields) => fields,
            _ => &[],
        }
    }
    pub(crate) fn get(&self, key: &str) -> &Self {
        self.fields()
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
            .unwrap_or(&Self::Scalar(Value::Null))
    }
    pub(crate) fn value(&self) -> &Value {
        match self {
            Self::Scalar(value) => value,
            _ => &Value::Null,
        }
    }
    pub(crate) fn dump(&self) -> String {
        match self {
            Self::Object(fields) => format!(
                "{{{}}}",
                fields
                    .iter()
                    .map(|(key, value)| format!("{}: {}", json_string(key), value.dump()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Array(items) => format!(
                "[{}]",
                items.iter().map(Self::dump).collect::<Vec<_>>().join(", ")
            ),
            Self::Scalar(Value::String(text)) => json_string(text),
            Self::Scalar(Value::Number(number)) if number.is_f64() => {
                let value = format!("{:?}", number.as_f64().unwrap());
                if let Some((mantissa, exponent)) = value.split_once('e') {
                    format!("{mantissa}e{:+03}", exponent.parse::<i32>().unwrap())
                } else {
                    value
                }
            }
            Self::Scalar(value) => value.to_string(),
        }
    }
}

#[derive(Clone, Copy)]
pub enum HistoryFormat {
    Table,
    Details,
    Json,
}

pub(crate) fn local_timestamp(time: f64) -> String {
    let whole = time.floor();
    let carry = ((time - whole) * 1_000_000.0).round_ties_even() == 1_000_000.0;
    let seconds = whole as libc::time_t + i64::from(carry);
    let mut date = std::mem::MaybeUninit::uninit();
    // localtime_r uses the process timezone.
    if unsafe { libc::localtime_r(&seconds, date.as_mut_ptr()) }.is_null() {
        return "-".into();
    }
    let date = unsafe { date.assume_init() };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        date.tm_year + 1900,
        date.tm_mon + 1,
        date.tm_mday,
        date.tm_hour,
        date.tm_min,
        date.tm_sec
    )
}

/// Each record is the original stored JSON object.
pub fn render_history(
    out: &mut impl Write,
    records: &[String],
    format: HistoryFormat,
    quiet_only: bool,
    display: Display,
) -> Fallible<()> {
    let mut records = records
        .iter()
        .map(|raw| Json::parse(raw))
        .collect::<Result<Vec<_>, _>>()?;
    let timestamp = |row: &Json| {
        row.get("started")
            .value()
            .as_f64()
            .filter(|v| *v != 0.0)
            .or_else(|| row.get("canceled_at").value().as_f64())
            .unwrap_or_default()
    };
    records.sort_by(|a, b| timestamp(a).total_cmp(&timestamp(b)));
    if quiet_only {
        records.retain(|row| row.get("quiet").value().as_bool() == Some(true));
    }
    if matches!(format, HistoryFormat::Json) {
        writeln!(out, "{}", Json::Array(records).dump())?;
        return Ok(());
    }
    if records.is_empty() {
        writeln!(out, "No matching job history.")?;
        return Ok(());
    }
    let narrow = display.width.is_some_and(|width| width < 110);
    let details = matches!(format, HistoryFormat::Details);
    let mut header = "STARTED              RESULT      WAIT(s)   RUN(s)   CPUs  AVG GiB  PEAK GiB  REQ GiB  MODE".to_owned();
    if !narrow {
        header.push_str("   COMMAND");
    }
    writeln!(out, "{}", styled(&header, "1", display.color))?;
    for row in &records {
        let fmt = |key, width, precision, divisor| {
            row.get(key).value().as_f64().map_or_else(
                || format!("{:>width$}", "-"),
                |value| format!("{:>width$.precision$}", value / divisor),
            )
        };
        let code = row.get("exit_code").value();
        let discarded = row.get("outcome").value().as_str() == Some("disturbed_retry");
        let (result, color) = if discarded {
            ("Discarded".into(), "33")
        } else if row.get("started").value().is_null() {
            ("Canceled".into(), "33")
        } else if code.as_i64() == Some(0) {
            ("OK".into(), "32")
        } else {
            (format!("Exit {code}"), "31")
        };
        let mode = if row.get("quiet").value().as_bool() == Some(true) {
            "quiet"
        } else {
            "batch"
        };
        let padding = " ".repeat(9_usize.saturating_sub(result.len()));
        let date = local_timestamp(timestamp(row));
        let fields = format!(
            " {}  {}  {}  {}  {}  {}  {mode:<5}  ",
            fmt("wait_seconds", 7, 1, 1.0),
            fmt("run_seconds", 7, 1, 1.0),
            fmt("job_cpus", 5, 1, 1.0),
            fmt("mean_rss_bytes", 7, 2, GIB),
            fmt("peak_rss_bytes", 8, 2, GIB),
            fmt("memory_gib", 7, 1, 1.0)
        );
        let prefix_width = date.len() + 2 + result.len() + padding.len() + fields.len();
        let summary = format!(
            "{date}  {}{padding}{fields}",
            styled(&result, color, display.color)
        );
        let mut command = match row.get("command") {
            Json::Array(argv) => shell_join(
                &argv
                    .iter()
                    .filter_map(|arg| arg.value().as_str().map(str::to_owned))
                    .collect::<Vec<_>>(),
            ),
            _ => String::new(),
        };
        if let Some(attempt) = row
            .get("attempt")
            .value()
            .as_i64()
            .filter(|&n| n > 1 || discarded)
        {
            command = format!("[#{} attempt {attempt}] {command}", row.get("id").value());
        }
        if !details && let Some(width) = display.width {
            command = clip(
                &command,
                width
                    .saturating_sub(if narrow { 2 } else { prefix_width })
                    .max(16),
            );
        }
        if narrow {
            writeln!(out, "{}\n  {command}", summary.trim_end())?;
        } else {
            writeln!(out, "{summary}{command}")?;
        }
        if details {
            writeln!(
                out,
                "  CPU   OPEN% {}   HOST% {}   UNDER50% {}   BACKLOG/LOW% {}   JOB% {}",
                fmt("opening_host_pct", 1, 1, 1.0),
                fmt("host_pct", 1, 1, 1.0),
                fmt("time_under_50_pct", 1, 1, 1.0),
                fmt("backlog_pct_of_low", 1, 1, 1.0),
                fmt("job_host_cpu_pct", 1, 1, 1.0)
            )?;
            let waits = row.get("wait_seconds_by_reason").fields();
            if !waits.is_empty() {
                writeln!(
                    out,
                    "  Waits: {}",
                    waits
                        .iter()
                        .map(|(key, value)| format!(
                            "{key} {:.1}s",
                            value.value().as_f64().unwrap_or_default()
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
            }
            for (limit, shortfall) in row.get("max_memory_shortfall_gib").fields() {
                writeln!(
                    out,
                    "  {limit} maximum shortfall: {:.2} GiB",
                    shortfall.value().as_f64().unwrap_or_default()
                )?;
            }
            let diag = row.get("quiet_diagnostics");
            if !diag.fields().is_empty() {
                writeln!(out, "  Quiet: {}", diag.dump())?;
            }
        }
    }
    Ok(())
}

pub fn show_history(paths: &Paths, format: HistoryFormat, quiet_only: bool) -> Fallible<()> {
    let records = if paths.database().try_exists()? {
        db::history_records(&db::read_only(paths)?)?
    } else {
        Vec::new()
    };
    render_history(
        &mut io::stdout().lock(),
        &records,
        format,
        quiet_only,
        Display::stdout(),
    )
}

pub fn show_profile(paths: &Paths, id: i64, json: bool) -> Fallible<()> {
    let run = if paths.database().try_exists()? {
        db::finished_profiles(&db::read_only(paths)?, Some(id), None)?.pop()
    } else {
        None
    };
    let mut out = io::stdout().lock();
    let Some(run) = run else {
        if json {
            writeln!(out, "null")?;
        } else {
            writeln!(out, "No recorded resource profile for job {id}.")?;
        }
        return Ok(());
    };
    let summary = run.profile.summary(run.runtime);
    if json {
        let mut value = profile_run_json(&run, &summary);
        value["points"] = Value::Array(
            run.profile
                .points
                .iter()
                .map(|point| {
                    serde_json::json!({
                        "elapsed_seconds": point.elapsed_seconds,
                        "peak_rss_bytes": point.peak_rss_bytes,
                        "peak_elapsed_seconds": point.peak_elapsed_seconds,
                        "rss_coverage_seconds": point.rss_seconds,
                        "mean_cpus": point.mean_cpus(),
                        "cpu_coverage_seconds": point.cpu_coverage_seconds,
                    })
                })
                .collect(),
        );
        writeln!(out, "{value}")?;
        return Ok(());
    }
    let partial = if run.profile.partial {
        " (partial)"
    } else {
        ""
    };
    let token = crate::paths::attempt_token(run.job_id, run.attempt);
    writeln!(out, "Job {token}{partial}  {}", run.command.join(" "))?;
    writeln!(
        out,
        "Runtime {:.1}s  Mean RSS {} GiB  Peak RSS {} GiB  Mean CPU {} CPUs",
        run.runtime,
        profile_number(summary.mean_rss_bytes.map(|rss| rss / GIB)),
        profile_number(summary.peak_rss_bytes.map(|rss| rss as f64 / GIB)),
        profile_number(summary.mean_cpus),
    )?;
    if !run.profile.points.is_empty() {
        writeln!(out, "\n  END(s)  PEAK RSS(GiB)  MEAN CPUs")?;
        for points in run
            .profile
            .points
            .chunks(run.profile.points.len().div_ceil(20))
        {
            let rss = points.iter().filter_map(|point| point.peak_rss_bytes).max();
            let cpu_seconds: f64 = points.iter().map(|point| point.cpu_seconds).sum();
            let cpu_coverage: f64 = points.iter().map(|point| point.cpu_coverage_seconds).sum();
            let cpus = (cpu_coverage > 0.0).then(|| cpu_seconds / cpu_coverage);
            writeln!(
                out,
                "{:>8.1}  {:>13}  {:>9}",
                points.last().unwrap().elapsed_seconds,
                profile_number(rss.map(|rss| rss as f64 / GIB)),
                profile_number(cpus),
            )?;
        }
    }
    writeln!(
        out,
        "\nRSS sampled over {:.1}s of runtime.",
        summary.rss_coverage_seconds
    )?;
    for (level, seconds, percent) in [
        (
            90,
            summary.seconds_at_90_percent,
            summary.runtime_percent_at_90_percent,
        ),
        (
            75,
            summary.seconds_at_75_percent,
            summary.runtime_percent_at_75_percent,
        ),
    ] {
        let limit = if summary.downsampled { "≤" } else { "" };
        let value = seconds.zip(percent).map_or_else(
            || "-".into(),
            |(seconds, percent)| format!("{limit}{seconds:.1}s ({limit}{percent:.1}%)"),
        );
        writeln!(out, "time ≥ {level}% of peak RSS: {value}")?;
    }
    Ok(())
}

fn profile_number(value: Option<f64>) -> String {
    value.map_or_else(|| "-".into(), |value| format!("{value:.2}"))
}

fn profile_run_json(run: &db::ProfileRun, summary: &crate::profile::Summary) -> Value {
    serde_json::json!({
        "job_id": run.job_id, "attempt": run.attempt, "rule_id": run.rule_id,
        "command": run.command, "runtime_seconds": run.runtime,
        "partial": run.profile.partial, "summary": summary,
    })
}

pub fn show_rule_profiles(paths: &Paths, selector: &str, json: bool) -> Fallible<()> {
    let mut runs = Vec::new();
    let mut learned = None;
    if paths.database().try_exists()? {
        let db = db::read_only(paths)?;
        let rule = match selector.parse::<i64>() {
            Ok(id) => db
                .query_row("SELECT rule_id FROM jobs WHERE id=?", [id], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .optional()?
                .flatten(),
            Err(_) => Some(selector.to_owned()),
        };
        if let Some(rule) = rule {
            runs = db::finished_profiles(&db, None, Some(&rule))?;
            if !json {
                let config = crate::client::load_config(&paths.config)?;
                let rules = crate::config::heavy_rules(&paths.config)?;
                let fraction = rules
                    .rule_by_id(&rule)
                    .and_then(|rule| rule.steady_time_fraction)
                    .unwrap_or(config.steady_time_fraction);
                learned = crate::history_model::learned_memory(&db, &rule, fraction)?;
            }
        }
    }
    let mut out = io::stdout().lock();
    if json {
        let values: Vec<_> = runs
            .iter()
            .map(|run| profile_run_json(run, &run.profile.summary(run.runtime)))
            .collect();
        writeln!(out, "{}", Value::Array(values))?;
        return Ok(());
    }
    if let Some(memory) = learned {
        let shape = match memory.plateau {
            Some(true) => "plateau",
            Some(false) => "brief peak",
            None => "insufficient complete profiles",
        };
        writeln!(
            out,
            "Learned reservation {:.2} GiB steady + {:.2} GiB spike ({shape})",
            memory.gib, memory.spike_gib
        )?;
    }
    if runs.is_empty() {
        writeln!(out, "No recorded resource profiles for rule {selector}.")?;
    } else {
        writeln!(
            out,
            "JOB       PEAK GiB  ≥90%(s)  ≥75%(s)  PEAK AT  COVERAGE"
        )?;
        for run in runs {
            let summary = run.profile.summary(run.runtime);
            let duration = |seconds: Option<f64>| {
                let limit = if summary.downsampled && seconds.is_some() {
                    "≤"
                } else {
                    ""
                };
                format!("{limit}{}", profile_number(seconds))
            };
            let peak_at = summary
                .peak_runtime_percent
                .map_or_else(|| "-".into(), |percent| format!("{percent:.1}%"));
            writeln!(
                out,
                "{:<8}  {:>8}  {:>7}  {:>7}  {:>7}  {:.1}/{:.1}s{}",
                crate::paths::attempt_token(run.job_id, run.attempt),
                profile_number(summary.peak_rss_bytes.map(|rss| rss as f64 / GIB)),
                duration(summary.seconds_at_90_percent),
                duration(summary.seconds_at_75_percent),
                peak_at,
                summary.rss_coverage_seconds,
                run.runtime,
                if run.profile.partial {
                    " (partial)"
                } else {
                    ""
                },
            )?;
        }
    }
    Ok(())
}

pub fn show_live(paths: &Paths, id: Option<i64>, all: bool) -> Fallible<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut interrupt =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
            let terminal = io::stdout().is_terminal()
                && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref());
            let mut out = io::stdout().lock();
            if terminal {
                write!(out, "{LIVE_ENTER}")?;
                out.flush()?;
            }
            let result: Fallible<()> = async {
                loop {
                    let start = tokio::time::Instant::now();
                    let snapshot = snapshot(paths)?;
                    let display = Display::stdout();
                    if terminal {
                        let clock = local_timestamp(snapshot.now);
                        let clock = clock.split_once('T').map_or("-", |(_, clock)| clock);
                        render_live_frame(
                            &mut out,
                            &snapshot,
                            id,
                            all,
                            display,
                            terminal_lines(),
                            clock,
                        )?;
                    } else {
                        render_status(&mut out, &snapshot, id, all, display)?;
                        writeln!(out)?;
                    }
                    out.flush()?;
                    tokio::select! {
                        _ = interrupt.recv() => return Ok(()),
                        _ = tokio::time::sleep_until(start + LIVE_REFRESH) => {}
                    }
                }
            }
            .await;
            if terminal {
                let restore = write!(out, "{LIVE_EXIT}").and_then(|()| out.flush());
                result?;
                restore?;
            } else {
                result?;
            }
            Ok(())
        })
}

fn terminal_lines() -> usize {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // TIOCGWINSZ initializes size on a terminal.
    unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
    std::env::var("LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(if size.ws_row == 0 {
            24
        } else {
            size.ws_row.into()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_compacts_admission_reasons_on_narrow_terminals() {
        let reason =
            "4.5 GiB available; 6.7 GiB needed including desktop reserve and 3.0 GiB spike buffer";
        let make_row = |id, state, argv: &[&str]| StatusRow {
            id,
            state,
            exit_code: (id == 3).then_some(1),
            oom: false,
            memory_gib: 4.0,
            spike_gib: (id == 1).then_some(3.),
            memory_sample_runs: None,
            used_bytes: (id == 1).then_some(2 << 30),
            quiet: id == 2,
            exclusive: Vec::new(),
            pin_cpu: (id == 1).then_some(4),
            reason: if id == 2 {
                reason.into()
            } else {
                String::new()
            },
            error_message: None,
            attempt: 1,
            retry_reason: None,
            argv: argv.iter().map(|arg| (*arg).into()).collect(),
            cwd: "/tmp".into(),
            label: "fixture".into(),
            blocking: false,
            submitted: 1_000.0,
            started: (id != 2).then_some(1_003.0),
            finished: (id == 3).then_some(1_006.0),
        };
        let snapshot = StatusSnapshot {
            now: 1_010.0,
            host_memory: Some((16 << 30, 4 << 30)),
            batch_used_bytes: Some(2 << 30),
            rows: vec![
                make_row(3, State::Finished, &["first\nsecond"]),
                make_row(2, State::Waiting, &["bench", "two words"]),
                make_row(1, State::Executing, &["build"]),
            ],
            ..StatusSnapshot::default()
        };
        for width in [80, 160] {
            let mut actual = Vec::new();
            render_status(
                &mut actual,
                &snapshot,
                None,
                false,
                Display {
                    width: Some(width),
                    color: false,
                },
            )
            .unwrap();
            let output = String::from_utf8(actual).unwrap();
            let jobs: Vec<_> = output
                .lines()
                .filter(|line| line.starts_with('#'))
                .collect();
            assert!(jobs[0].starts_with("#1") && jobs[0].contains("Executing"));
            assert!(jobs[0].contains("2.0/4+3"));
            assert!(jobs[1].starts_with("#2") && jobs[1].contains("Waiting"));
            assert!(jobs[2].starts_with("#3") && jobs[2].contains("Failed (1)"));
            assert!(jobs[2].contains(r"first\nsecond"));
            if width == 80 {
                assert!(jobs[1].contains("4.5/6.7 GiB (+3.0 spike)"));
            } else {
                assert!(jobs[1].contains(reason) && jobs[1].contains("bench 'two words'"));
            }
        }
    }

    #[test]
    fn status_modes_keep_recent_results_and_restore_details() {
        let row = |id, state| StatusRow {
            id,
            state,
            exit_code: Some(0),
            oom: id == 6,
            memory_gib: 4.0,
            spike_gib: None,
            memory_sample_runs: None,
            used_bytes: None,
            quiet: id == 8,
            exclusive: Vec::new(),
            pin_cpu: None,
            reason: "waiting for an earlier quiet benchmark".into(),
            error_message: None,
            attempt: 1,
            retry_reason: None,
            argv: vec!["cmd".into()],
            label: "fixture".into(),
            cwd: "/tmp".into(),
            blocking: id == 9,
            submitted: 1000.0,
            started: (id <= 7).then_some(1001.0),
            finished: (id <= 7).then_some(1002.0),
        };
        let snapshot = StatusSnapshot {
            rows: (1..=6)
                .map(|id| row(id, State::Finished))
                .chain([
                    row(7, State::Interrupted),
                    row(8, State::Executing),
                    row(9, State::Waiting),
                    row(10, State::Queued),
                    row(11, State::Canceled),
                ])
                .collect(),
            now: 1010.0,
            ..StatusSnapshot::default()
        };
        let mut output = Vec::new();
        render_status(&mut output, &snapshot, None, false, Display::default()).unwrap();
        let recent = String::from_utf8(output).unwrap();
        assert!(recent.ends_with("(2 older finished jobs hidden; headroom status --all)\n"));
        assert!(recent.contains("Failed (oom)"));
        assert!(recent.contains("Interrupted"));
        assert!(recent.contains("waiting for an earlier quiet benchmark #8"));
        assert!(!recent.contains("#11"));
        let mut output = Vec::new();
        render_status(&mut output, &snapshot, None, true, Display::default()).unwrap();
        let all = String::from_utf8(output).unwrap();
        assert!(all.lines().any(|line| line.starts_with("#1 ")));
        assert!(!all.contains("older finished jobs hidden"));

        let mut output = Vec::new();
        render_status(&mut output, &snapshot, Some(9), false, Display::default()).unwrap();
        let single = String::from_utf8(output).unwrap();
        assert!(single.ends_with(
            "       wait=10s  /tmp\n       fixture\n       Output went to the caller.\n"
        ));
        assert!(single.contains("       waiting for an earlier quiet benchmark #8"));

        let mut output = Vec::new();
        render_live_frame(
            &mut output,
            &snapshot,
            None,
            false,
            Display {
                width: Some(80),
                color: true,
            },
            2,
            "12:34:56",
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "\x1b[HLive queue   12:34:56   Ctrl-C to exit\x1b[K\n",
                "\x1b[1m1 executing   1 waiting for admission   1 queued\x1b[0m\x1b[K\x1b[J"
            )
        );
    }

    #[test]
    fn history_renders_metrics_and_filters_quiet_runs() {
        let records = [
            r#"{"started":2000.5,"exit_code":75,"quiet":true,"command":["bench","café 😀"],"memory_gib":4.0,"mean_rss_bytes":1073741824,"peak_rss_bytes":2147483648,"wait_seconds":9.3,"job_cpus":1.1,"wait_seconds_by_reason":{"max_parallel":2.0,"hold":5.6},"max_memory_shortfall_gib":{"host":1.23},"quiet_diagnostics":{"x":1e-07},"max_process_rss_bytes":null}"#.to_owned(),
            r#"{"started":null,"canceled_at":1000.0,"exit_code":125,"quiet":false,"command":["cancel","a'b"],"wait_seconds":4.0}"#.to_owned(),
        ];
        for (format, quiet, width) in [
            (HistoryFormat::Table, false, 140),
            (HistoryFormat::Table, false, 95),
            (HistoryFormat::Details, false, 140),
            (HistoryFormat::Table, true, 140),
            (HistoryFormat::Json, false, 140),
        ] {
            let mut actual = Vec::new();
            render_history(
                &mut actual,
                &records,
                format,
                quiet,
                Display {
                    width: Some(width),
                    color: false,
                },
            )
            .unwrap();
            let output = String::from_utf8(actual).unwrap();
            if matches!(format, HistoryFormat::Json) {
                let rows: Vec<Value> = serde_json::from_str(&output).unwrap();
                assert_eq!(rows[0]["command"][0], "cancel");
                assert_eq!(rows[1]["command"][1], "café 😀");
                assert!(rows[1]["max_process_rss_bytes"].is_null());
                continue;
            }
            assert!(output.contains("Exit 75") && output.contains("PEAK GiB"));
            assert_eq!(output.contains("Canceled"), !quiet);
            assert_eq!(output.contains("\n  bench"), width == 95);
            if matches!(format, HistoryFormat::Details) {
                assert!(output.contains("max_parallel 2.0s, hold 5.6s"));
                assert!(output.contains("host maximum shortfall: 1.23 GiB"));
            }
        }
    }
}

//! Scheduler sample storage and rendering.
use crate::{
    db::Fallible,
    status::{Display, Json, styled},
};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::io::{self, Write};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS samples
    (started REAL, seconds REAL, host_pct REAL, state TEXT)";

#[derive(Serialize)]
pub struct SchedulerState {
    pub slot_limit: usize,
    pub occupied_slots: usize,
    pub executing: usize,
    pub executing_tokens: Vec<String>,
    pub queue_depth: usize,
    pub next_job: Option<i64>,
    pub would_admit: Option<bool>,
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_memory_gib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_quiet: Option<bool>,
}

pub fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)
}

pub fn insert(
    db: &Connection,
    started: f64,
    seconds: f64,
    host_pct: Option<f64>,
    state: &SchedulerState,
) -> Fallible<()> {
    db.execute(
        "INSERT INTO samples VALUES (?,?,?,?)",
        params![started, seconds, host_pct, serde_json::to_string(state)?],
    )?;
    Ok(())
}

pub struct Sample {
    pub started: f64,
    pub seconds: f64,
    pub host_pct: Option<f64>,
    /// The state JSON object as stored.
    pub state: String,
}

fn has_table(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        [name],
        |row| row.get(0),
    )
}

pub fn samples(db: &Connection) -> rusqlite::Result<Vec<Sample>> {
    if !has_table(db, "samples")? {
        return Ok(Vec::new());
    }
    let mut query =
        db.prepare("SELECT started, seconds, host_pct, state FROM samples ORDER BY rowid")?;
    query
        .query_map([], |row| {
            Ok(Sample {
                started: row.get(0)?,
                seconds: row.get(1)?,
                host_pct: row.get(2)?,
                state: row.get(3)?,
            })
        })?
        .collect()
}

pub fn render(
    out: &mut impl Write,
    samples: &[Sample],
    as_json: bool,
    display: Display,
) -> Fallible<()> {
    let (mut eligible, mut observed, mut unknown) = (0.0, 0.0, 0.0);
    let mut blocked: Vec<(String, f64)> = Vec::new();
    if as_json {
        write!(out, "[")?;
    }
    for (index, sample) in samples.iter().enumerate() {
        let state = Json::parse(&sample.state)?;
        if as_json {
            let mut fields = vec![
                ("started".into(), Json::Scalar(sample.started.into())),
                ("seconds".into(), Json::Scalar(sample.seconds.into())),
                (
                    "host_pct".into(),
                    Json::Scalar(sample.host_pct.map_or(serde_json::Value::Null, Into::into)),
                ),
            ];
            if let Json::Object(rest) = state {
                fields.extend(rest);
            }
            write!(
                out,
                "{}{}",
                if index == 0 { "" } else { "," },
                Json::Object(fields).dump()
            )?;
            continue;
        }
        let count = |key| state.get(key).value().as_u64().unwrap_or_default();
        if sample.host_pct.is_none_or(|cpu| cpu >= 50.0)
            || count("occupied_slots") < count("slot_limit")
            || count("queue_depth") == 0
        {
            continue;
        }
        let duration = sample.seconds;
        match state.get("would_admit").value().as_bool() {
            None => unknown += duration,
            Some(true) => {
                observed += duration;
                eligible += duration;
            }
            Some(false) => {
                observed += duration;
                let reason = state
                    .get("reason")
                    .value()
                    .as_str()
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("unspecified");
                let reason = if state.get("reason_category").value().as_str() == Some("outside_cpu")
                {
                    "outside_cpu"
                } else if reason.contains("GiB available;") {
                    "host memory"
                } else if let Some((_, limit)) = reason.split_once(" GiB under ") {
                    limit
                } else if reason.starts_with("host memory pressure") {
                    "host memory pressure"
                } else {
                    reason
                };
                if let Some((_, total)) = blocked.iter_mut().find(|(label, _)| label == reason) {
                    *total += duration;
                } else {
                    blocked.push((reason.into(), duration));
                }
            }
        }
    }
    if as_json {
        writeln!(out, "]")?;
        return Ok(());
    }
    writeln!(
        out,
        "{}",
        styled(
            "CPU below 50% with all slots occupied and work queued",
            "1",
            display.color
        )
    )?;
    writeln!(out, "  Time observed       {:9.1}s", observed + unknown)?;
    let share = if observed != 0.0 {
        format!("  ({:.1}% of known time)", eligible / observed * 100.0)
    } else {
        String::new()
    };
    writeln!(
        out,
        "{}",
        styled(
            &format!("  Extra job eligible  {eligible:9.1}s{share}"),
            "32",
            display.color
        )
    )?;
    blocked.sort_by(|left, right| right.1.total_cmp(&left.1));
    for (reason, duration) in blocked {
        writeln!(out, "  Blocked             {duration:9.1}s  {reason}")?;
    }
    if unknown != 0.0 {
        writeln!(out, "  Eligibility unknown {unknown:9.1}s")?;
    }
    Ok(())
}

pub fn show(paths: &crate::paths::Paths, as_json: bool) -> Fallible<()> {
    let rows = if paths.database().try_exists()? {
        samples(&crate::db::read_only(paths)?)?
    } else {
        Vec::new()
    };
    render(&mut io::stdout().lock(), &rows, as_json, Display::stdout())
}

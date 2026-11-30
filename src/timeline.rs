//! Scheduler sample storage, rendering and cutover import.
use crate::{
    db::Fallible,
    status::{Display, Json, styled},
};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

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
    /// The state JSON object as stored, preserving the keys of legacy samples.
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
                let reason = if reason.contains("GiB available;") {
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

/// Copy a drained legacy instance into an initialized destination database.
/// Keep legacy token keys separate from the new history table's job foreign key.
pub fn import_legacy(source_state: &Path, destination: &mut Connection) -> Fallible<()> {
    let source_state = source_state.canonicalize()?;
    let path = source_state.join("scheduler.sqlite3");
    let same_db = destination
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| Path::new(path).canonicalize().ok())
        .is_some_and(|destination| destination == path);
    let source = match !same_db && path.try_exists()? {
        true => Some(Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?),
        false => None,
    };
    let tx = destination.transaction()?;
    init(&tx)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS legacy_history (token TEXT PRIMARY KEY, record TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS legacy_timeline_imports (source BLOB PRIMARY KEY)",
    )?;
    if let Some(source) = source {
        let added = tx.execute(
            "INSERT OR IGNORE INTO legacy_timeline_imports VALUES (?)",
            [source_state.as_os_str().as_encoded_bytes()],
        )?;
        if added != 0 {
            let mut insert = tx.prepare("INSERT INTO samples VALUES (?,?,?,?)")?;
            for sample in samples(&source)? {
                insert.execute(params![
                    sample.started,
                    sample.seconds,
                    sample.host_pct,
                    sample.state
                ])?;
            }
        }
    }
    match fs::read_dir(source_state.join("history")) {
        Ok(entries) => {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO legacy_history VALUES (?,?)")?;
            for entry in entries {
                let path = entry?.path();
                if path.extension().is_none_or(|extension| extension != "json") {
                    continue;
                }
                let record = fs::read_to_string(path)?;
                let parsed = Json::parse(&record)?;
                let token = parsed
                    .get("token")
                    .value()
                    .as_str()
                    .ok_or("legacy history record has no token")?;
                insert.execute(params![token, record])?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    tx.commit()?;
    Ok(())
}

pub fn history_records(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut records = Vec::new();
    for table in ["history", "legacy_history"] {
        if has_table(db, table)? {
            records.extend(
                db.prepare(&format!("SELECT record FROM {table} ORDER BY rowid"))?
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()?,
            );
        }
    }
    Ok(records)
}

pub fn show(paths: &crate::paths::Paths, as_json: bool) -> Fallible<()> {
    let rows = if paths.database().try_exists()? {
        samples(&crate::db::read_only(paths)?)?
    } else {
        Vec::new()
    };
    render(&mut io::stdout().lock(), &rows, as_json, Display::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::tests::python;

    #[test]
    fn timeline_matches_python_and_import_is_repeatable() {
        let dir = std::env::temp_dir().join(format!("hr-timeline-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("scheduler.sqlite3");
        let source = Connection::open(&path).unwrap();
        init(&source).unwrap();
        for (index, (cpu, would_admit, reason)) in [
            (Some(10.0), Some(true), None),
            (
                Some(20.0),
                Some(false),
                Some("2 GiB available; 4 GiB needed"),
            ),
            (Some(30.0), None, None),
            (None, Some(false), Some("ignored")),
        ]
        .into_iter()
        .enumerate()
        {
            insert(
                &source,
                1000.0 + index as f64,
                1.5,
                cpu,
                &SchedulerState {
                    slot_limit: 2,
                    occupied_slots: 2,
                    executing: 2,
                    executing_tokens: vec!["old".into(), "older".into()],
                    queue_depth: 1,
                    next_job: Some(3),
                    would_admit,
                    reason: reason.map(str::to_owned),
                    next_token: Some("next".into()),
                    next_memory_gib: Some(4.0),
                    next_quiet: Some(false),
                },
            )
            .unwrap();
        }
        fs::create_dir(dir.join("history")).unwrap();
        let history = r#"{"token":"legacy","started":1000.0}"#;
        fs::write(dir.join("history/legacy.json"), history).unwrap();
        let mut destination = Connection::open_in_memory().unwrap();
        import_legacy(&dir, &mut destination).unwrap();
        import_legacy(&dir, &mut destination).unwrap();
        let rows = samples(&destination).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(history_records(&destination).unwrap(), [history]);
        for json in [false, true] {
            let expected = python(
                r#"
import sys
from pathlib import Path
from unittest.mock import patch
from test_headroom import hr
with patch.object(hr, 'timeline_db', return_value=Path(sys.argv[1])):
    hr.timeline_history(sys.argv[2] == 'json')
"#,
                &[path.to_str().unwrap(), if json { "json" } else { "text" }],
            );
            let mut actual = Vec::new();
            render(&mut actual, &rows, json, Display::default()).unwrap();
            assert_eq!(
                String::from_utf8(actual).unwrap(),
                String::from_utf8(expected).unwrap()
            );
        }
    }
}

use crate::profile::Profile;
use crate::{exec::ResultRecord, paths::Paths, proto::Submission};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::error::Error;
pub type Fallible<T> = Result<T, Box<dyn Error>>;

#[derive(Clone, Serialize)]
pub struct Job {
    pub id: i64,
    pub state: String,
    pub cwd: String,
    pub memory_gib: f64,
    pub spike_gib: Option<f64>,
    pub rule_id: Option<String>,
    pub pin_cpu: Option<u32>,
    pub pin_request: Option<u32>,
    pub label: String,
    pub exit_code: Option<i32>,
    pub log_path: String,
    pub blocking: bool,
    pub quiet: bool,
    pub exclusive: Vec<String>,
    pub client_pid: Option<u32>,
    pub client_start: Option<i64>,
    pub wait_reason: Option<String>,
    pub wait_category: Option<String>,
    pub service_result: Option<String>,
    pub error_message: Option<String>,
    pub disturbed: bool,
    pub attempt: u32,
    pub queued_at: Option<f64>,
    pub activity_generation: Option<String>,
    pub disturbance_reason: Option<String>,
    pub caller_gone: bool,
    pub cancel_requested: bool,
    /// Wall-clock launch time of the current attempt.
    pub started: Option<f64>,
    /// Predicted runtime when this attempt was launched ahead of a waiting quiet job.
    pub backfill_seconds: Option<f64>,
}

impl Job {
    pub fn finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "canceled" | "interrupted")
    }
}

pub fn open(paths: &Paths) -> Fallible<Connection> {
    let mut db = Connection::open(paths.database())?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    migrate(&mut db)?;
    Ok(db)
}

fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    let migration = db.transaction()?;
    migration
        .execute_batch("CREATE TABLE IF NOT EXISTS migrations (version INTEGER PRIMARY KEY)")?;
    let version: i64 = migration.query_row(
        "SELECT coalesce(max(version),0) FROM migrations",
        [],
        |row| row.get(0),
    )?;
    if version == 0 {
        migration.execute_batch("
            CREATE TABLE jobs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                state TEXT NOT NULL CHECK(state IN ('waiting','launching','running','done','canceled','interrupted')),
                argv TEXT NOT NULL, cwd TEXT NOT NULL, memory_gib REAL NOT NULL,
                quiet INTEGER NOT NULL, pin_cpu INTEGER, label TEXT NOT NULL,
                blocking INTEGER NOT NULL, client_pid INTEGER, client_start INTEGER,
                submitted REAL NOT NULL, started REAL, finished REAL,
                exit_code INTEGER, service_result TEXT, wait_reason TEXT, log_path TEXT NOT NULL
            );
            CREATE TABLE history (job_id INTEGER PRIMARY KEY REFERENCES jobs(id), record TEXT NOT NULL);
            INSERT INTO migrations VALUES (1);
        ")?;
    }
    if version < 2 {
        migration.execute_batch(
            "
            ALTER TABLE jobs ADD COLUMN wait_category TEXT;
            ALTER TABLE jobs ADD COLUMN wait_since REAL;
            ALTER TABLE jobs ADD COLUMN wait_seconds_by_reason TEXT NOT NULL DEFAULT '{}';
            ALTER TABLE jobs ADD COLUMN max_memory_shortfall_gib REAL NOT NULL DEFAULT 0;
            ALTER TABLE jobs ADD COLUMN error_message TEXT;
            ALTER TABLE jobs ADD COLUMN disturbed INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE jobs ADD COLUMN caller_gone INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE jobs ADD COLUMN activity_generation TEXT;
            INSERT INTO migrations VALUES (2);
        ",
        )?;
    }
    if version < 3 {
        migration.execute_batch("
            ALTER TABLE jobs ADD COLUMN memory_shortfalls TEXT NOT NULL DEFAULT '{}';
            ALTER TABLE jobs ADD COLUMN measurement TEXT NOT NULL DEFAULT '{}';
            ALTER TABLE jobs ADD COLUMN last_wait_reason TEXT;
            UPDATE jobs SET last_wait_reason=wait_reason,
                memory_shortfalls=CASE WHEN wait_category IS NOT NULL AND max_memory_shortfall_gib > 0
                    THEN json_object(wait_category,max_memory_shortfall_gib) ELSE '{}' END;
            INSERT INTO migrations VALUES (3);
        ")?;
    }
    if version < 4 {
        migration.execute_batch(
            "
            ALTER TABLE jobs ADD COLUMN exclusive_resources TEXT NOT NULL DEFAULT '[]';
            INSERT INTO migrations VALUES (4);
        ",
        )?;
    }
    if version < 5 {
        migration.execute_batch(
            "
            ALTER TABLE jobs ADD COLUMN rule_id TEXT;
            ALTER TABLE jobs ADD COLUMN memory_sample_runs INTEGER;
            CREATE INDEX jobs_rule_success ON jobs(rule_id)
                WHERE rule_id IS NOT NULL AND state='done' AND exit_code=0 AND disturbed=0;
            INSERT INTO migrations VALUES (5);
        ",
        )?;
    }
    if version < 6 {
        migration.execute_batch(
            "
            CREATE TABLE outside_processes (
                boot_id TEXT NOT NULL, pid INTEGER NOT NULL, start_ticks INTEGER NOT NULL,
                command TEXT NOT NULL, peak_rss_bytes INTEGER NOT NULL, cpu_seconds REAL NOT NULL,
                duration_seconds REAL NOT NULL, last_seen REAL NOT NULL,
                PRIMARY KEY (boot_id,pid,start_ticks)
            ) WITHOUT ROWID;
            INSERT INTO migrations VALUES (6);
        ",
        )?;
    }
    if version < 7 {
        migration.execute_batch(
            "
            ALTER TABLE jobs ADD COLUMN pin_request INTEGER;
            UPDATE jobs SET pin_request=pin_cpu;
            ALTER TABLE jobs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1;
            ALTER TABLE jobs ADD COLUMN queued_at REAL;
            ALTER TABLE jobs ADD COLUMN retry_reason TEXT;
            ALTER TABLE jobs ADD COLUMN disturbance_reason TEXT;
            ALTER TABLE jobs ADD COLUMN cancel_requested INTEGER NOT NULL DEFAULT 0;
            CREATE TABLE history_attempts (
                job_id INTEGER NOT NULL REFERENCES jobs(id),
                attempt INTEGER NOT NULL,
                record TEXT NOT NULL,
                PRIMARY KEY (job_id, attempt)
            );
            INSERT INTO migrations VALUES (7);
        ",
        )?;
    }
    if version < 8 {
        migration.execute_batch(
            "
            ALTER TABLE jobs ADD COLUMN backfill_seconds REAL;
            INSERT INTO migrations VALUES (8);
        ",
        )?;
    }
    if version < 9 {
        migration.execute_batch("
            CREATE TABLE job_profiles (
                job_id INTEGER NOT NULL REFERENCES jobs(id),
                attempt INTEGER NOT NULL,
                rule_id TEXT,
                finished REAL,
                runtime REAL,
                profile TEXT NOT NULL,
                PRIMARY KEY (job_id, attempt)
            );
            CREATE INDEX job_profiles_recent ON job_profiles(rule_id, finished DESC, job_id DESC, attempt DESC)
                WHERE finished IS NOT NULL;
            INSERT INTO migrations VALUES (9);
        ")?;
    }
    if version < 10 {
        migration.execute_batch(
            "ALTER TABLE jobs ADD COLUMN spike_gib REAL;
             INSERT INTO migrations VALUES (10);",
        )?;
    }
    migration.commit()
}

pub fn read_only(paths: &Paths) -> Fallible<Connection> {
    Ok(Connection::open_with_flags(
        paths.database(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

pub fn history_records(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let has_attempts: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name='history_attempts')",
        [],
        |row| row.get(0),
    )?;
    let query = if has_attempts {
        "SELECT record FROM history_attempts UNION ALL SELECT record FROM history"
    } else {
        "SELECT record FROM history ORDER BY rowid"
    };
    db.prepare(query)?
        .query_map([], |row| row.get(0))?
        .collect()
}

pub fn insert(
    db: &Connection,
    job: &Submission,
    memory: crate::history_model::MemoryEstimate,
) -> Fallible<i64> {
    Ok(db.query_row(
        "INSERT INTO jobs(state,argv,cwd,memory_gib,quiet,pin_request,label,blocking,exclusive_resources,
                          rule_id,memory_sample_runs,spike_gib,submitted,log_path)
         VALUES ('waiting',?,?,?,?,?,?,?,?,?,?,?,unixepoch('subsec'),'') RETURNING id",
        params![serde_json::to_string(&job.payload.argv)?,job.cwd,memory.gib,job.quiet,job.pin_cpu,
                job.label,job.blocking,serde_json::to_string(&job.exclusive)?,job.rule_id,memory.sample_runs,
                (memory.spike_gib > 0.).then_some(memory.spike_gib)],
        |row| row.get(0),
    )?)
}

pub fn jobs(db: &Connection, id: Option<i64>) -> Fallible<Vec<Job>> {
    select_jobs(db, id, false)
}

pub fn active(db: &Connection) -> Fallible<Vec<Job>> {
    select_jobs(db, None, true)
}

fn select_jobs(db: &Connection, id: Option<i64>, active: bool) -> Fallible<Vec<Job>> {
    let mut query = db.prepare_cached("SELECT id,state,cwd,pin_cpu,label,exit_code,log_path,memory_gib,blocking,quiet,client_pid,client_start,wait_reason,wait_category,service_result,error_message,disturbed,exclusive_resources,rule_id,
        pin_request,attempt,activity_generation,disturbance_reason,caller_gone,cancel_requested,queued_at,started,backfill_seconds,spike_gib
        FROM jobs WHERE (?1 IS NULL OR id=?1) AND (NOT ?2 OR state IN ('waiting','launching','running')) ORDER BY id")?;
    let mut rows = query.query(params![id, active])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        jobs.push(Job {
            id: row.get(0)?,
            state: row.get(1)?,
            cwd: row.get(2)?,
            pin_cpu: row.get(3)?,
            label: row.get(4)?,
            exit_code: row.get(5)?,
            log_path: row.get(6)?,
            memory_gib: row.get(7)?,
            blocking: row.get(8)?,
            quiet: row.get(9)?,
            client_pid: row.get(10)?,
            client_start: row.get(11)?,
            wait_reason: row.get(12)?,
            wait_category: row.get(13)?,
            service_result: row.get(14)?,
            error_message: row.get(15)?,
            disturbed: row.get(16)?,
            exclusive: serde_json::from_str(&row.get::<_, String>(17)?)?,
            rule_id: row.get(18)?,
            pin_request: row.get(19)?,
            attempt: row.get(20)?,
            activity_generation: row.get(21)?,
            disturbance_reason: row.get(22)?,
            caller_gone: row.get(23)?,
            cancel_requested: row.get(24)?,
            queued_at: row.get(25)?,
            started: row.get(26)?,
            backfill_seconds: row.get(27)?,
            spike_gib: row.get(28)?,
        });
    }
    Ok(jobs)
}

pub fn job(db: &Connection, id: i64) -> Fallible<Option<Job>> {
    Ok(jobs(db, Some(id))?.pop())
}

pub fn finish(
    db: &mut Connection,
    id: i64,
    state: &str,
    outcome: &str,
    code: i32,
    record: Option<&ResultRecord>,
    message: Option<&str>,
) -> Fallible<()> {
    let tx = db.transaction()?;
    wait_reason(&tx, id, None)?;
    let result = record.map(|record| record.service_result.as_str());
    let updated = tx.execute(
        "UPDATE jobs SET state=?,exit_code=?,service_result=?,error_message=coalesce(?,error_message),
            finished=unixepoch('subsec')
        WHERE id=? AND state IN ('waiting','launching','running')",
        params![state, code, result, message, id],
    )?;
    if updated != 0 {
        let history = history_record(&tx, id, state, outcome, code, record)?;
        tx.execute("INSERT INTO history VALUES (?,?)", params![id, history])?;
        finish_profile(&tx, id, record)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn requeue(
    db: &mut Connection,
    job: &Job,
    reason: &str,
    record: &ResultRecord,
) -> Fallible<()> {
    let tx = db.transaction()?;
    let history = history_record(
        &tx,
        job.id,
        &job.state,
        "disturbed_retry",
        record.code(),
        Some(record),
    )?;
    tx.execute(
        "INSERT INTO history_attempts VALUES (?,?,?)",
        params![job.id, job.attempt, history],
    )?;
    finish_profile(&tx, job.id, Some(record))?;
    tx.execute(
        "UPDATE jobs SET state='waiting',attempt=attempt+1,queued_at=unixepoch('subsec'),
            started=NULL,backfill_seconds=NULL,pin_cpu=NULL,disturbed=0,disturbance_reason=NULL,activity_generation=NULL,
            retry_reason=?,measurement='{}',wait_seconds_by_reason='{}',last_wait_reason=NULL,
            max_memory_shortfall_gib=0,memory_shortfalls='{}'
         WHERE id=?",
        params![reason, job.id],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn load_profile(db: &Connection, id: i64, attempt: u32) -> Fallible<Option<Profile>> {
    let json: Option<String> = db
        .query_row(
            "SELECT profile FROM job_profiles WHERE job_id=? AND attempt=? AND finished IS NULL",
            params![id, attempt],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.as_deref().map(serde_json::from_str).transpose()?)
}

pub fn checkpoint_profile(
    db: &Connection,
    id: i64,
    attempt: u32,
    profile: &Profile,
) -> Fallible<()> {
    db.execute(
        "INSERT INTO job_profiles (job_id,attempt,profile) VALUES (?,?,?)
         ON CONFLICT(job_id,attempt) DO UPDATE SET profile=excluded.profile WHERE finished IS NULL",
        params![id, attempt, serde_json::to_string(profile)?],
    )?;
    Ok(())
}

pub struct ProfileRun {
    pub job_id: i64,
    pub attempt: u32,
    pub rule_id: Option<String>,
    pub command: Vec<String>,
    pub runtime: f64,
    pub profile: Profile,
}

pub fn finished_profiles(
    db: &Connection,
    id: Option<i64>,
    rule: Option<&str>,
) -> Fallible<Vec<ProfileRun>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name='job_profiles')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT p.job_id,p.attempt,p.rule_id,j.argv,p.runtime,p.profile
         FROM job_profiles p JOIN jobs j ON j.id=p.job_id
         WHERE p.finished IS NOT NULL AND (p.job_id=?1 OR p.rule_id=?2)
         ORDER BY p.finished DESC,p.job_id DESC,p.attempt DESC LIMIT ?3",
    )?;
    let mut rows = statement.query(params![id, rule, if id.is_some() { 1 } else { 20 }])?;
    let mut runs = Vec::new();
    while let Some(row) = rows.next()? {
        runs.push(ProfileRun {
            job_id: row.get(0)?,
            attempt: row.get(1)?,
            rule_id: row.get(2)?,
            command: serde_json::from_str(row.get_ref(3)?.as_str()?)?,
            runtime: row.get(4)?,
            profile: serde_json::from_str(row.get_ref(5)?.as_str()?)?,
        });
    }
    Ok(runs)
}

fn finish_profile(db: &Connection, id: i64, record: Option<&ResultRecord>) -> Fallible<()> {
    let (attempt, rule, started, finished): (u32, Option<String>, Option<f64>, Option<f64>) = db
        .query_row(
            "SELECT attempt,rule_id,started,finished FROM jobs WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    let Some(started) = started else {
        return Ok(());
    };
    let finished = record
        .and_then(|record| record.finished)
        .or(finished)
        .unwrap_or_else(crate::host::wall_time);
    let mut profile = load_profile(db, id, attempt)?.unwrap_or_default();
    profile.partial |= record.is_none() || !profile.has_rss();
    checkpoint_profile(db, id, attempt, &profile)?;
    db.execute(
        "UPDATE job_profiles SET rule_id=?,finished=?,runtime=? WHERE job_id=? AND attempt=?",
        params![rule, finished, (finished - started).max(0.0), id, attempt],
    )?;
    db.execute(
        "DELETE FROM job_profiles WHERE (job_id,attempt) IN (
            SELECT job_id,attempt FROM job_profiles WHERE rule_id IS ? AND finished IS NOT NULL
            ORDER BY finished DESC,job_id DESC,attempt DESC LIMIT -1 OFFSET ?
        )",
        params![rule, if rule.is_some() { 20 } else { 200 }],
    )?;
    Ok(())
}

fn history_record(
    db: &Connection,
    id: i64,
    state: &str,
    outcome: &str,
    code: i32,
    record: Option<&ResultRecord>,
) -> Fallible<String> {
    let (attempt, raw): (u32, String) = db.query_row(
        "SELECT attempt,json_object('id',id,'command',json(argv),
            'quiet',json(CASE WHEN quiet THEN 'true' ELSE 'false' END),
            'memory_gib',memory_gib,'spike_gib',spike_gib,'submitted',submitted,'started',started,
            'attempt',attempt,'disturbed',json(CASE WHEN disturbed THEN 'true' ELSE 'false' END),
            'wait_seconds',max(0,coalesce(started,finished)-coalesce(queued_at,submitted)),
            'wait_seconds_by_reason',json(wait_seconds_by_reason),
            'max_memory_shortfall_gib',json(memory_shortfalls))
         FROM jobs WHERE id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut history: serde_json::Value = serde_json::from_str(&raw)?;
    history["token"] = crate::paths::attempt_token(id, attempt).into();
    history["exit_code"] = code.into();
    history["outcome"] = outcome.into();
    if state == "canceled" {
        history["exit_code"] = serde_json::Value::Null;
        history["canceled_at"] = db
            .query_row("SELECT finished FROM jobs WHERE id=?", [id], |row| {
                row.get::<_, f64>(0)
            })?
            .into();
    }
    if let Some(record) = record {
        let (pin, elapsed, last_reason, measured): (Option<u32>, f64, Option<String>, String) = db
            .query_row(
                "SELECT pin_cpu,max(0,?2-coalesce(started,?2)),last_wait_reason,measurement
                 FROM jobs WHERE id=?1",
                params![id, record.finished.unwrap_or_else(crate::host::wall_time)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let measured: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&measured)?;
        let job_cpus = record
            .job_cpu_seconds
            .filter(|_| elapsed > 0.0)
            .map(|cpu| cpu / elapsed);
        // SAFETY: sysconf takes only this selector.
        let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        let metrics = serde_json::json!({
            "quiet_diagnostics": null, "pin_cpu": pin, "cpu_max_at_start": null,
            "last_wait_reason": last_reason, "prelaunch_host_pct": null,
            "service_throttled_periods": null, "mean_rss_bytes": null, "rss_samples": 0,
            "peak_rss_bytes": record.peak_rss_bytes, "max_process_rss_bytes": null,
            "sampled_tree_peak_rss_bytes": null, "run_seconds": elapsed,
            "admission_seconds": history["wait_seconds"],
            "opening_host_pct": null, "host_pct": null, "time_under_50_pct": null,
            "low_queue_known_seconds": 0.0, "low_host_seconds": 0.0,
            "low_with_slot_queue_seconds": 0.0, "low_with_admission_wait_seconds": 0.0,
            "low_with_backlog_seconds": 0.0, "backlog_pct_of_low": null,
            "job_host_cpu_pct": job_cpus.filter(|_| cpus > 0).map(|load| load * 100.0 / cpus as f64),
            "job_cpu_seconds": record.job_cpu_seconds, "job_cpus": job_cpus,
            "service_result": record.service_result,
        });
        let fields = history.as_object_mut().unwrap();
        fields.extend(metrics.as_object().unwrap().clone());
        fields.extend(measured);
    }
    Ok(history.to_string())
}

pub fn wait_reason(
    db: &Connection,
    id: i64,
    reason: Option<&crate::admission::WaitReason>,
) -> Fallible<()> {
    let category = reason.map(|reason| reason.category.as_str());
    let message = reason.map(|reason| reason.message.as_str());
    let shortfall = reason.and_then(|reason| reason.shortfall_gib);
    db.execute(
        "UPDATE jobs SET wait_seconds_by_reason=CASE
            WHEN wait_category IS NOT NULL AND wait_category IS NOT ?2 THEN
                json_set(wait_seconds_by_reason, '$.' || json_quote(wait_category),
                    coalesce(json_extract(wait_seconds_by_reason, '$.' || json_quote(wait_category)), 0)
                    + max(0, unixepoch('subsec') - wait_since))
            ELSE wait_seconds_by_reason END,
            wait_since=CASE WHEN ?2 IS NULL THEN NULL WHEN wait_category IS NOT ?2
                THEN unixepoch('subsec') ELSE wait_since END,
            wait_category=?2,wait_reason=?3,last_wait_reason=coalesce(?3,last_wait_reason),
            max_memory_shortfall_gib=max(max_memory_shortfall_gib,coalesce(?4,0)),
            memory_shortfalls=CASE WHEN ?4 IS NOT NULL THEN
                json_set(memory_shortfalls, '$.' || json_quote(?2),
                    max(coalesce(json_extract(memory_shortfalls, '$.' || json_quote(?2)),0),?4))
                ELSE memory_shortfalls END
         WHERE id=?1 AND (wait_category IS NOT ?2 OR wait_reason IS NOT ?3 OR coalesce(json_extract(memory_shortfalls, '$.' || json_quote(?2)), -1) < ?4)",
        params![id, category, message, shortfall],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_nullable_spikes_to_existing_jobs() {
        let mut db = Connection::open_in_memory().unwrap();
        migrate(&mut db).unwrap();
        db.execute_batch(
            "ALTER TABLE jobs DROP COLUMN spike_gib;
             DELETE FROM migrations WHERE version=10;
             INSERT INTO jobs (id,state,argv,cwd,memory_gib,quiet,label,blocking,submitted,log_path)
             VALUES (1,'waiting','[]','/',4,0,'',0,0,'');",
        )
        .unwrap();
        migrate(&mut db).unwrap();
        migrate(&mut db).unwrap();
        let job = job(&db, 1).unwrap().unwrap();
        assert_eq!(job.memory_gib, 4.);
        assert_eq!(job.spike_gib, None);
    }

    #[test]
    fn finished_profiles_retain_the_newest_runs_in_each_group() {
        let mut db = Connection::open_in_memory().unwrap();
        migrate(&mut db).unwrap();
        db.execute_batch(r#"
            WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<225)
            INSERT INTO jobs (id,state,argv,cwd,memory_gib,quiet,label,blocking,submitted,started,log_path,rule_id)
            SELECT id,'running','["build"]','/',1,0,'',0,0,1,'',
                CASE WHEN id<=22 THEN 'build-rule' WHEN id=23 THEN 'other-rule' END
            FROM ids;
        "#).unwrap();
        let mut profile = Profile::default();
        profile.observe(1.0, 1.0, Some(1024), Some(0.25));
        for id in 1..=225 {
            checkpoint_profile(&db, id, 1, &profile).unwrap();
            let loaded = load_profile(&db, id, 1).unwrap().unwrap();
            assert_eq!(loaded.summary(1.0).peak_rss_bytes, Some(1024));
            finish(&mut db, id, "interrupted", "interrupted", 1, None, None).unwrap();
        }

        let runs = finished_profiles(&db, None, Some("build-rule")).unwrap();
        assert_eq!(runs.len(), 20);
        assert_eq!(runs[0].job_id, 22);
        assert_eq!(runs[19].job_id, 3);
        assert!(runs[0].profile.partial);
        assert_eq!(runs[0].profile.summary(1.0).mean_cpus, Some(0.25));
        assert_eq!(
            finished_profiles(&db, None, Some("other-rule"))
                .unwrap()
                .len(),
            1
        );
        assert!(finished_profiles(&db, Some(25), None).unwrap().is_empty());
        assert_eq!(finished_profiles(&db, Some(26), None).unwrap().len(), 1);
        assert!(load_profile(&db, 26, 1).unwrap().is_none());
        assert_eq!(history_records(&db).unwrap().len(), 225);
    }
}

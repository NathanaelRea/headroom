//! Per-rule estimates from successful job measurements.

use crate::{db, paths::Paths};
use rusqlite::Connection;

const GIB: f64 = (1_u64 << 30) as f64;
const MIN_MEMORY_RUNS: i64 = 3;
const MIN_LEARNED_GIB: f64 = 0.125;

#[derive(Debug, Default, PartialEq)]
pub struct RuleStats {
    pub successful_runs: i64,
    pub memory_runs: i64,
    pub memory_gib: Option<f64>,
    pub median_run_seconds: Option<f64>,
    pub p90_run_seconds: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemoryEstimate {
    pub gib: f64,
    pub sample_runs: Option<i64>,
}

pub fn memory_source(sample_runs: Option<i64>) -> String {
    match sample_runs {
        Some(runs) => format!("learned from {runs} runs"),
        None => "configured".to_owned(),
    }
}

fn positive(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && *value > 0.)
}

fn p90(sorted: &[f64]) -> Option<f64> {
    sorted
        .get((sorted.len() * 9).div_ceil(10).saturating_sub(1))
        .copied()
}

fn median(sorted: &[f64]) -> Option<f64> {
    let high = *sorted.get(sorted.len() / 2)?;
    let low = sorted[(sorted.len() - 1) / 2];
    Some(low + (high - low) / 2.)
}

pub fn rule_stats(db: &Connection, rule_id: &str) -> rusqlite::Result<RuleStats> {
    let mut query = db.prepare_cached(
        "SELECT json_extract(history.record, '$.mean_rss_bytes'),
                json_extract(history.record, '$.sampled_tree_peak_rss_bytes'),
                json_extract(history.record, '$.run_seconds')
         FROM jobs JOIN history ON history.job_id=jobs.id
         WHERE rule_id=? AND state='done' AND exit_code=0 AND disturbed=0",
    )?;
    let mut rows = query.query([rule_id])?;
    let mut stats = RuleStats::default();
    let mut rss_sum_gib = 0.;
    let mut peaks = Vec::new();
    let mut runtimes = Vec::new();
    while let Some(row) = rows.next()? {
        stats.successful_runs += 1;
        if let Some(mean) = positive(row.get(0)?) {
            stats.memory_runs += 1;
            rss_sum_gib += mean / GIB;
            if let Some(peak) = positive(row.get(1)?) {
                peaks.push(peak);
            }
        }
        if let Some(runtime) = positive(row.get(2)?) {
            runtimes.push(runtime);
        }
    }
    peaks.sort_unstable_by(f64::total_cmp);
    runtimes.sort_unstable_by(f64::total_cmp);
    if stats.memory_runs != 0 {
        let mean_with_margin = rss_sum_gib / stats.memory_runs as f64 * 1.25;
        stats.memory_gib = Some(mean_with_margin.max(p90(&peaks).unwrap_or(0.) / GIB));
    }
    stats.median_run_seconds = median(&runtimes);
    stats.p90_run_seconds = p90(&runtimes);
    Ok(stats)
}

pub fn estimate(
    db: &Connection,
    rule_id: Option<&str>,
    prior_gib: f64,
) -> rusqlite::Result<MemoryEstimate> {
    if let Some(rule_id) = rule_id {
        let stats = rule_stats(db, rule_id)?;
        if stats.memory_runs >= MIN_MEMORY_RUNS
            && let Some(gib) = stats.memory_gib
        {
            return Ok(MemoryEstimate {
                gib: gib.max(MIN_LEARNED_GIB),
                sample_runs: Some(stats.memory_runs),
            });
        }
    }
    Ok(MemoryEstimate {
        gib: prior_gib,
        sample_runs: None,
    })
}

pub fn preview(paths: &Paths, rule_id: &str, prior_gib: f64) -> db::Fallible<MemoryEstimate> {
    if paths.database().try_exists()? {
        let db = db::read_only(paths)?;
        let has_rule_id: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('jobs') WHERE name='rule_id')",
            [],
            |row| row.get(0),
        )?;
        return Ok(estimate(&db, has_rule_id.then_some(rule_id), prior_gib)?);
    }
    Ok(MemoryEstimate {
        gib: prior_gib,
        sample_runs: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE jobs (id INTEGER PRIMARY KEY, rule_id TEXT, state TEXT,
                                exit_code INTEGER, disturbed INTEGER);
             CREATE TABLE history (job_id INTEGER PRIMARY KEY, record TEXT);",
        )
        .unwrap();
        db
    }

    #[test]
    fn models_successful_runs_for_one_rule_with_resident_samples() {
        let db = database();
        db.execute_batch(
            r#"INSERT INTO jobs VALUES
                (1,'run','done',0,0), (2,'run','done',0,0), (3,'run','done',0,0),
                (4,'run','done',0,0), (5,'run','done',1,0), (6,'run','done',0,1),
                (7,'other','done',0,0), (8,'run','canceled',0,0), (9,'run','running',0,0);
               INSERT INTO history VALUES
                (1,'{"mean_rss_bytes":1073741824,"sampled_tree_peak_rss_bytes":3221225472,"run_seconds":4}'),
                (2,'{"mean_rss_bytes":2147483648,"run_seconds":1}'),
                (3,'{"mean_rss_bytes":1073741824,"run_seconds":10}'),
                (4,'{"mean_rss_bytes":null,"run_seconds":2}'),
                (5,'{"mean_rss_bytes":9000000000,"run_seconds":100}'),
                (6,'{"mean_rss_bytes":9000000000}'), (7,'{"mean_rss_bytes":9000000000}'),
                (8,'{"mean_rss_bytes":9000000000}');"#,
        )
        .unwrap();
        assert_eq!(
            rule_stats(&db, "run").unwrap(),
            RuleStats {
                successful_runs: 4,
                memory_runs: 3,
                memory_gib: Some(3.),
                median_run_seconds: Some(3.),
                p90_run_seconds: Some(10.),
            }
        );
        assert_eq!(rule_stats(&db, "new").unwrap(), RuleStats::default());
    }

    #[test]
    fn switches_after_three_measured_successes_and_keeps_a_floor() {
        let db = database();
        for id in 1..=3 {
            assert_eq!(estimate(&db, Some("run"), 4.).unwrap().sample_runs, None);
            db.execute("INSERT INTO jobs VALUES (?,'run','done',0,0)", [id])
                .unwrap();
            db.execute(
                r#"INSERT INTO history VALUES (?,'{"mean_rss_bytes":1024}')"#,
                [id],
            )
            .unwrap();
        }
        assert_eq!(
            estimate(&db, Some("run"), 4.).unwrap(),
            MemoryEstimate {
                gib: MIN_LEARNED_GIB,
                sample_runs: Some(3),
            }
        );
        db.execute(
            r#"UPDATE history SET record='{"mean_rss_bytes":1073741824}'"#,
            [],
        )
        .unwrap();
        assert_eq!(estimate(&db, Some("run"), 4.).unwrap().gib, 1.25);
        assert_eq!(estimate(&db, None, 0.05).unwrap().gib, 0.05);
    }
}

//! Per-rule estimates from successful job measurements.

use crate::{
    config::{self, HeavyRules, RepositoryScope, ShimMatch},
    db,
    paths::Paths,
};
use rusqlite::{Connection, params};
use std::{collections::HashMap, path::Path};

const GIB: f64 = (1_u64 << 30) as f64;
const MIN_MEMORY_RUNS: i64 = 3;
const MIN_RUNTIME_RUNS: i64 = 3;
const MIN_LEARNED_GIB: f64 = 0.125;

#[derive(Debug, Default, PartialEq)]
pub struct RuleStats {
    pub successful_runs: i64,
    pub memory_runs: i64,
    pub memory_gib: Option<f64>,
    peak_gib: Option<f64>,
    mean_with_margin_gib: Option<f64>,
    pub median_run_seconds: Option<f64>,
    pub p90_run_seconds: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemoryEstimate {
    pub gib: f64,
    pub spike_gib: f64,
    pub plateau: Option<bool>,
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
        stats.peak_gib = p90(&peaks).map(|bytes| bytes / GIB);
        stats.mean_with_margin_gib = Some(mean_with_margin);
        stats.memory_gib = Some(mean_with_margin.max(stats.peak_gib.unwrap_or(0.)));
    }
    stats.median_run_seconds = median(&runtimes);
    stats.p90_run_seconds = p90(&runtimes);
    Ok(stats)
}

/// Predicted runtime for scheduling: the 90th percentile of successful runs, once
/// the rule has enough of them.
pub fn predicted_runtime(db: &Connection, rule_id: &str) -> rusqlite::Result<Option<f64>> {
    let stats = rule_stats(db, rule_id)?;
    Ok(stats
        .p90_run_seconds
        .filter(|_| stats.successful_runs >= MIN_RUNTIME_RUNS))
}

fn profile_levels(
    db: &Connection,
    rule_id: &str,
    steady_time_fraction: f64,
) -> db::Fallible<Option<(f64, bool)>> {
    if !db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name='job_profiles')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let mut query = db.prepare_cached(
        "SELECT p.runtime,p.profile FROM job_profiles p JOIN jobs j ON j.id=p.job_id
         WHERE p.rule_id=? AND p.finished IS NOT NULL AND p.attempt=j.attempt
               AND j.state='done' AND j.exit_code=0 AND j.disturbed=0",
    )?;
    let mut rows = query.query([rule_id])?;
    let mut sustained_levels = Vec::new();
    let mut near_peak_percentages = Vec::new();
    while let Some(row) = rows.next()? {
        let profile: crate::profile::Profile = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        if profile.partial {
            continue;
        }
        let summary = profile.summary(row.get(0)?);
        let Some(near_peak) = summary.runtime_percent_at_75_percent else {
            continue;
        };
        let target = summary.rss_coverage_seconds * steady_time_fraction;
        if summary.rss_coverage_seconds <= 0. {
            continue;
        }
        let mut buckets: Vec<_> = profile
            .points
            .iter()
            .filter_map(|point| Some((point.peak_rss_bytes?, point.rss_seconds)))
            .collect();
        buckets.sort_unstable_by_key(|bucket| std::cmp::Reverse(bucket.0));
        let sustained = if steady_time_fraction == 1.0 {
            // Full coverage includes the lowest bucket regardless of summation order.
            buckets.last()
        } else {
            let mut covered = 0.;
            buckets.iter().find(|&&(_, seconds)| {
                covered += seconds;
                covered >= target
            })
        };
        if let Some(&(rss, _)) = sustained {
            sustained_levels.push(rss as f64 / GIB);
            near_peak_percentages.push(near_peak);
        }
    }
    if sustained_levels.len() < MIN_MEMORY_RUNS as usize {
        return Ok(None);
    }
    sustained_levels.sort_unstable_by(f64::total_cmp);
    near_peak_percentages.sort_unstable_by(f64::total_cmp);
    Ok(Some((
        p90(&sustained_levels).unwrap(),
        median(&near_peak_percentages).unwrap() >= 25.,
    )))
}

pub fn learned_memory(
    db: &Connection,
    rule_id: &str,
    steady_time_fraction: f64,
) -> db::Fallible<Option<MemoryEstimate>> {
    let stats = rule_stats(db, rule_id)?;
    let Some(gib) = stats
        .memory_gib
        .filter(|_| stats.memory_runs >= MIN_MEMORY_RUNS)
    else {
        return Ok(None);
    };
    let mut estimate = MemoryEstimate {
        gib: gib.max(MIN_LEARNED_GIB),
        spike_gib: 0.,
        plateau: None,
        sample_runs: Some(stats.memory_runs),
    };
    if let Some((sustained, plateau)) = profile_levels(db, rule_id, steady_time_fraction)? {
        estimate.plateau = Some(plateau);
        if !plateau {
            // Keep the combined reservation at the historical estimate.
            estimate.gib = sustained
                .max(stats.mean_with_margin_gib.unwrap_or_default())
                .max(MIN_LEARNED_GIB)
                .min(estimate.gib);
            estimate.spike_gib = (stats.peak_gib.unwrap_or_default() - estimate.gib).max(0.);
        }
    }
    Ok(Some(estimate))
}

pub fn estimate(
    db: &Connection,
    rule_id: Option<&str>,
    prior_gib: f64,
    steady_time_fraction: f64,
) -> db::Fallible<MemoryEstimate> {
    if let Some(rule_id) = rule_id
        && let Some(estimate) = learned_memory(db, rule_id, steady_time_fraction)?
    {
        return Ok(estimate);
    }
    Ok(MemoryEstimate {
        gib: prior_gib,
        spike_gib: 0.,
        plateau: None,
        sample_runs: None,
    })
}

/// Tag finished jobs that have no rule with the rule that matches them now, so older
/// history feeds learned memory and runtime predictions. A job stays untagged when its
/// match could depend on the caller environment, which history does not keep.
pub fn link_untagged(db: &Connection, rules: &HeavyRules) -> db::Fallible<usize> {
    let any_env = rules.matched_environment(|_, _| true);
    let mut scopes: HashMap<String, RepositoryScope> = HashMap::new();
    let untagged: Vec<(i64, String, String)> = db
        .prepare("SELECT id,argv,cwd FROM jobs WHERE rule_id IS NULL AND state='done'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut update = db.prepare("UPDATE jobs SET rule_id=? WHERE id=?")?;
    let mut linked = 0;
    for (id, argv, cwd) in untagged {
        let Ok(argv) = serde_json::from_str::<Vec<String>>(&argv) else {
            continue;
        };
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let scope = scopes
            .entry(cwd)
            .or_insert_with_key(|cwd| RepositoryScope::resolve(Path::new(cwd)));
        let identity = |env| match config::classify_in_repo(&argv, rules, env, Some(scope)) {
            ShimMatch::Rule { repo, rule, .. } => Some(rule.identity(repo)),
            _ => None,
        };
        if let Some(rule_id) = identity(&HashMap::new())
            && identity(&any_env).as_ref() == Some(&rule_id)
        {
            update.execute(params![rule_id, id])?;
            linked += 1;
        }
    }
    Ok(linked)
}

pub fn preview(
    paths: &Paths,
    rule_id: &str,
    prior_gib: f64,
    steady_time_fraction: f64,
) -> db::Fallible<MemoryEstimate> {
    if paths.database().try_exists()? {
        let db = db::read_only(paths)?;
        let has_rule_id: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('jobs') WHERE name='rule_id')",
            [],
            |row| row.get(0),
        )?;
        return estimate(
            &db,
            has_rule_id.then_some(rule_id),
            prior_gib,
            steady_time_fraction,
        );
    }
    Ok(MemoryEstimate {
        gib: prior_gib,
        spike_gib: 0.,
        plateau: None,
        sample_runs: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_fraction() -> f64 {
        config::Config::default().steady_time_fraction
    }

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
                peak_gib: Some(3.),
                mean_with_margin_gib: Some(4. / 3. * 1.25),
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
            assert_eq!(
                estimate(&db, Some("run"), 4., default_fraction())
                    .unwrap()
                    .sample_runs,
                None
            );
            db.execute("INSERT INTO jobs VALUES (?,'run','done',0,0)", [id])
                .unwrap();
            db.execute(
                r#"INSERT INTO history VALUES (?,'{"mean_rss_bytes":1024}')"#,
                [id],
            )
            .unwrap();
        }
        assert_eq!(
            estimate(&db, Some("run"), 4., default_fraction()).unwrap(),
            MemoryEstimate {
                gib: MIN_LEARNED_GIB,
                spike_gib: 0.,
                plateau: None,
                sample_runs: Some(3),
            }
        );
        db.execute(
            r#"UPDATE history SET record='{"mean_rss_bytes":1073741824}'"#,
            [],
        )
        .unwrap();
        assert_eq!(
            estimate(&db, Some("run"), 4., default_fraction())
                .unwrap()
                .gib,
            1.25
        );
        assert_eq!(
            estimate(&db, None, 0.05, default_fraction()).unwrap().gib,
            0.05
        );
    }
    #[test]
    fn learns_brief_peaks_only_with_three_complete_eligible_profiles() {
        let db = database();
        db.execute_batch(
            "CREATE TABLE job_profiles (job_id INTEGER, attempt INTEGER, rule_id TEXT,
                                        finished REAL, runtime REAL, profile TEXT);
             ALTER TABLE jobs ADD COLUMN attempt INTEGER DEFAULT 1;",
        )
        .unwrap();
        for id in 1..=6 {
            db.execute(
                "INSERT INTO jobs VALUES (?1,'build','done',?2,?3,1)",
                params![id, i32::from(id == 5), id == 6],
            )
            .unwrap();
            db.execute(
                r#"INSERT INTO history VALUES (?,'{"mean_rss_bytes":4294967296,
                    "sampled_tree_peak_rss_bytes":9663676416}')"#,
                [id],
            )
            .unwrap();
        }
        let save = |id, attempt, near_peak, partial| {
            let mut profile = crate::profile::Profile::default();
            profile.partial = partial;
            profile.observe(100. - near_peak, 100. - near_peak, Some(6 << 30), None);
            profile.observe(100., near_peak, Some(9 << 30), None);
            db.execute(
                "INSERT OR REPLACE INTO job_profiles VALUES (?,?,'build',1,100,?)",
                params![id, attempt, serde_json::to_string(&profile).unwrap()],
            )
            .unwrap();
        };
        let estimate_build = || estimate(&db, Some("build"), 4., default_fraction()).unwrap();
        save(1, 1, 5., false);
        save(2, 1, 5., false);
        save(3, 1, 5., true);
        save(4, 0, 5., false);
        save(5, 1, 5., false);
        save(6, 1, 5., false);
        assert_eq!((estimate_build().gib, estimate_build().spike_gib), (9., 0.));
        assert_eq!(estimate_build().plateau, None);

        save(4, 1, 5., false);
        let spiky = estimate_build();
        assert_eq!(
            (spiky.gib, spiky.spike_gib, spiky.plateau),
            (6., 3., Some(false))
        );

        db.execute("DELETE FROM job_profiles WHERE job_id <= 4", [])
            .unwrap();
        for id in 1..=3 {
            save(id, 1, 15., false);
        }
        let default = estimate_build();
        let higher = estimate(&db, Some("build"), 4., 0.20).unwrap();
        assert_eq!((default.gib, default.spike_gib), (9., 0.));
        assert_eq!((higher.gib, higher.spike_gib), (6., 3.));
        assert_eq!(estimate(&db, Some("build"), 4., 1.0).unwrap(), higher);
        assert_eq!(
            default.gib + default.spike_gib,
            higher.gib + higher.spike_gib
        );

        db.execute("DELETE FROM job_profiles WHERE job_id <= 3", [])
            .unwrap();
        save(1, 1, 5., false);
        save(2, 1, 25., false);
        save(3, 1, 35., false);
        let plateau = estimate_build();
        assert_eq!(
            (plateau.gib, plateau.spike_gib, plateau.plateau),
            (9., 0., Some(true))
        );
    }

    #[test]
    fn links_earlier_jobs_unless_the_caller_environment_could_change_the_rule() {
        let dir = std::env::temp_dir().join(format!("hr-history-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("heavy.toml"),
            r#"
[[command]]
match = ["bench"]
when_env = { OMP_NUM_THREADS = "1" }
pin_cpu = "auto"

[[command]]
match = ["bench"]
quiet = true

[[command]]
match = ["uv", "run", "*run_tests.py"]
"#,
        )
        .unwrap();
        let rules = config::heavy_rules(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE jobs (id INTEGER PRIMARY KEY, argv TEXT, cwd TEXT, state TEXT,
                                  rule_id TEXT);
               INSERT INTO jobs VALUES
                (1,'["/usr/bin/uv","run","run_tests.py"]','/nonexistent','done',NULL),
                (2,'["/usr/bin/bench"]','/nonexistent','done',NULL),
                (3,'["make"]','/nonexistent','done',NULL),
                (4,'["uv","run","run_tests.py","--help"]','/nonexistent','done',NULL),
                (5,'["uv","run","run_tests.py"]','/nonexistent','waiting',NULL),
                (6,'["uv","run","run_tests.py"]','/nonexistent','done','kept');"#,
        )
        .unwrap();
        assert_eq!(link_untagged(&db, &rules).unwrap(), 1);
        let tagged: Vec<(i64, Option<String>)> = db
            .prepare("SELECT id,rule_id FROM jobs ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let tests_rule = serde_json::json!([1, null, ["uv", "run", "*run_tests.py"], [], {}]);
        assert_eq!(
            tagged,
            [
                (1, Some(tests_rule.to_string())),
                (2, None),
                (3, None),
                (4, None),
                (5, None),
                (6, Some("kept".into())),
            ]
        );
    }

    #[test]
    fn predicts_runtime_only_after_three_successes() {
        let db = database();
        for id in 1..=3 {
            assert_eq!(predicted_runtime(&db, "run").unwrap(), None);
            db.execute("INSERT INTO jobs VALUES (?,'run','done',0,0)", [id])
                .unwrap();
            db.execute(
                "INSERT INTO history VALUES (?, json_object('run_seconds', ?))",
                params![id, id * 10],
            )
            .unwrap();
        }
        assert_eq!(predicted_runtime(&db, "run").unwrap(), Some(30.));
    }
}

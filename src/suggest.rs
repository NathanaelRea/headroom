//! Turns observed outside workloads into candidate heavy.toml rules.

use crate::{
    config::{self, HeavyRules, ShimMatch},
    db::{self, Fallible},
    outside_work::{GIB, ObservedCommand},
    paths::Paths,
    status,
};
use rusqlite::Connection;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::{self, Write},
};

#[derive(Clone, Copy, Serialize)]
struct Usage {
    peak_rss_bytes: u64,
    cpu_seconds: f64,
    duration_seconds: f64,
    last_seen: f64,
}

#[derive(Serialize)]
struct Suggestion {
    repo_key: Option<String>,
    cwd: String,
    argv: Vec<String>,
    #[serde(rename = "match")]
    patterns: Vec<String>,
    memory_gib: f64,
    count: usize,
    #[serde(flatten)]
    usage: Usage,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Repository(String),
    Directory(String),
}

fn memory_gib(peak_rss_bytes: u64) -> f64 {
    (peak_rss_bytes as f64 / GIB * 4.).ceil().max(1.) / 4.
}

fn literal_glob(word: &str) -> String {
    let mut result = String::new();
    for ch in word.chars() {
        match ch {
            '*' => result.push_str("[*]"),
            '?' => result.push_str("[?]"),
            '[' => result.push_str("[[]"),
            _ => result.push(ch),
        }
    }
    result
}

fn suggestions(db: &Connection, rules: &HeavyRules) -> Fallible<Vec<Suggestion>> {
    let has_observations: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name='outside_processes' AND type='table')",
        [],
        |row| row.get(0),
    )?;
    if !has_observations {
        return Ok(Vec::new());
    }
    let mut query = db.prepare(
        "SELECT command,peak_rss_bytes,cpu_seconds,duration_seconds,last_seen FROM outside_processes",
    )?;
    let mut rows = query.query([])?;
    let mut groups = BTreeMap::<_, Suggestion>::new();
    while let Some(row) = rows.next()? {
        let command: ObservedCommand = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
        let mut argv: Vec<_> = command.argv.iter().map(String::as_str).collect();
        let Some(program) = argv.first_mut() else {
            continue;
        };
        *program = program.rsplit('/').next().unwrap_or_default();
        if config::classify_in_repo(&argv, rules, &command.matched_env, Some(&command.repo))
            != ShimMatch::Direct
        {
            continue;
        }
        let repo_key = command.repo.key().map(str::to_owned);
        let scope = repo_key.as_ref().map_or_else(
            || Scope::Directory(command.cwd.clone()),
            |key| Scope::Repository(key.clone()),
        );
        let patterns: Vec<_> = argv.into_iter().map(literal_glob).collect();
        let usage = Usage {
            peak_rss_bytes: u64::try_from(row.get::<_, i64>(1)?)?,
            cpu_seconds: row.get(2)?,
            duration_seconds: row.get(3)?,
            last_seen: row.get(4)?,
        };
        match groups.entry((scope, patterns.clone())) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Suggestion {
                    repo_key,
                    cwd: command.cwd,
                    argv: command.argv,
                    patterns,
                    memory_gib: memory_gib(usage.peak_rss_bytes),
                    count: 1,
                    usage,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                group.count += 1;
                group.usage.peak_rss_bytes = group.usage.peak_rss_bytes.max(usage.peak_rss_bytes);
                group.usage.cpu_seconds = group.usage.cpu_seconds.max(usage.cpu_seconds);
                group.usage.duration_seconds =
                    group.usage.duration_seconds.max(usage.duration_seconds);
                group.memory_gib = memory_gib(group.usage.peak_rss_bytes);
                if usage.last_seen > group.usage.last_seen {
                    group.usage.last_seen = usage.last_seen;
                    group.cwd = command.cwd;
                    group.argv = command.argv;
                }
            }
        }
    }
    let mut result: Vec<_> = groups.into_values().collect();
    result.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.usage.last_seen.total_cmp(&a.usage.last_seen))
    });
    Ok(result)
}

fn toml_quote(word: &str) -> String {
    // JSON and TOML basic strings share the escapes emitted by serde_json.
    serde_json::Value::String(word.to_owned())
        .to_string()
        .replace('\x7f', "\\u007f")
}

fn render(out: &mut impl Write, groups: &[Suggestion], json: bool) -> Fallible<()> {
    if json {
        serde_json::to_writer(&mut *out, groups)?;
        writeln!(out)?;
        return Ok(());
    }
    if groups.is_empty() {
        writeln!(out, "# No unmatched heavy agent commands observed.")?;
    }
    for (index, group) in groups.iter().enumerate() {
        if index > 0 {
            writeln!(out)?;
        }
        let mut example = String::new();
        for ch in status::shell_join(&group.argv).chars() {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                example.extend(ch.escape_default());
            } else {
                example.push(ch);
            }
        }
        writeln!(
            out,
            "# Seen {} time(s), last seen {}",
            group.count,
            status::local_timestamp(group.usage.last_seen)
        )?;
        writeln!(out, "# Example: {example}")?;
        if let Some(key) = &group.repo_key {
            writeln!(out, "[[repo.{}.command]]", toml_quote(key))?;
        } else {
            writeln!(out, "[[command]]")?;
        }
        let patterns: Vec<_> = group.patterns.iter().map(|word| toml_quote(word)).collect();
        writeln!(out, "match = [{}]", patterns.join(", "))?;
        writeln!(out, "memory = {}", group.memory_gib)?;
    }
    Ok(())
}

pub fn show(paths: &Paths, json: bool) -> Fallible<()> {
    let groups = if paths.database().try_exists()? {
        suggestions(&db::read_only(paths)?, &config::heavy_rules(&paths.config)?)?
    } else {
        Vec::new()
    };
    render(&mut io::stdout().lock(), &groups, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_pasteable_scoped_rules_with_literal_globs() {
        let key = "example.org/space \"and\\path";
        let argument = "fixtures/[case]*?\nnext\x7f";
        let glob = literal_glob(argument);
        let peak = (1 << 30) + 1;
        let scoped = Suggestion {
            repo_key: Some(key.into()),
            cwd: "/repo".into(),
            argv: vec!["/repo/.venv/bin/python".into(), argument.into()],
            patterns: vec!["python".into(), glob.clone()],
            memory_gib: memory_gib(peak),
            count: 3,
            usage: Usage {
                peak_rss_bytes: peak,
                cpu_seconds: 15.,
                duration_seconds: 20.,
                last_seen: 5000.,
            },
        };
        let mut out = Vec::new();
        render(&mut out, &[scoped], false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("# Seen 3 time(s), last seen "));
        assert!(text.contains("# Example: /repo/.venv/bin/python 'fixtures/[case]*?\\nnext"));
        // The repo may already have an explicit parent table in heavy.toml.
        let appended = format!("[repo.{}]\n\n{text}", toml_quote(key));
        let table: toml::Table = appended.parse().unwrap();
        let rule = &table["repo"][key]["command"].as_array().unwrap()[0];
        assert_eq!(rule["memory"].as_float(), Some(1.25));
        assert_eq!(
            rule["match"].as_array().unwrap()[1].as_str(),
            Some(glob.as_str())
        );
        assert!(config::fnmatchcase(argument, &glob));
        assert!(!config::fnmatchcase("fixtures/sneaky\nnext\x7f", &glob));
    }
}

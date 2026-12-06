//! Configuration, transparent command rules, and shim management.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use toml::{Table, Value};

pub const BASE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "LANG",
    "LC_*",
    "SHELL",
    "XDG_RUNTIME_DIR",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYTHONPATH",
    "LD_LIBRARY_PATH",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub desktop_reserve_floor_gib: f64,
    pub outside_memory_window_seconds: f64,
    pub outside_cpu_tolerance: f64,
    pub outside_cpu_window_seconds: f64,
    pub user_reserve_cpu_fraction: f64,
    pub user_reserve_memory_fraction: f64,
    pub user_handoff_memory_gib: f64,
    pub suggest_min_cpus: f64,
    pub suggest_min_rss_gib: f64,
    pub suggest_min_seconds: f64,
    pub default_job_gib: f64,
    pub concurrent_spikes: usize,
    pub steady_time_fraction: f64,
    pub memory_some_avg10_limit: f64,
    pub quiet_seconds: f64,
    pub quiet_idle_cpus: f64,
    pub quiet_core_busy_percent: f64,
    pub quiet_external_cpus: f64,
    pub quiet_max_attempts: u32,
    pub max_parallel: Option<f64>,
    pub memory_high_factor: Option<f64>,
    pub forward_env: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            desktop_reserve_floor_gib: 1.0,
            outside_memory_window_seconds: 300.0,
            outside_cpu_tolerance: 1.5,
            outside_cpu_window_seconds: 20.0,
            user_reserve_cpu_fraction: 0.5,
            user_reserve_memory_fraction: 0.5,
            user_handoff_memory_gib: 1.0,
            suggest_min_cpus: 0.75,
            suggest_min_rss_gib: 1.0,
            suggest_min_seconds: 10.0,
            concurrent_spikes: 1,
            steady_time_fraction: 0.10,
            default_job_gib: 4.0,
            memory_some_avg10_limit: 5.0,
            quiet_seconds: 10.0,
            quiet_idle_cpus: 1.5,
            quiet_core_busy_percent: 50.0,
            quiet_external_cpus: 1.5,
            quiet_max_attempts: 5,
            max_parallel: None,
            memory_high_factor: None,
            forward_env: Vec::new(),
        }
    }
}

impl Config {
    pub fn user_handoff_memory_bytes(&self) -> u64 {
        ((self.user_handoff_memory_gib * (1_u64 << 30) as f64) as u64).max(1)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn table(text: &str) -> io::Result<Table> {
    text.parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Float(n) => Some(*n),
        Value::Integer(n) => Some(*n as f64),
        Value::Boolean(n) => Some(u8::from(*n).into()),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub(crate) fn valid_steady_time_fraction(n: f64) -> bool {
    n > 0.0 && n <= 1.0
}

fn parse_steady_time_fraction(value: &Value, key: &str) -> io::Result<f64> {
    numeric(value)
        .filter(|&n| valid_steady_time_fraction(n))
        .ok_or_else(|| invalid(&format!("{key} must be a finite number in (0, 1]")))
}

fn positive(value: &Value) -> io::Result<f64> {
    numeric(value)
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| invalid("expected a positive finite number"))
}

fn nonnegative(value: &Value) -> io::Result<f64> {
    numeric(value)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| invalid("expected a nonnegative finite number"))
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

pub fn config(directory: &Path) -> io::Result<Config> {
    let mut raw = table(&fs::read_to_string(directory.join("config.toml"))?)?;
    let mut cfg = Config::default();
    if let Some(value) = raw.remove("forward_env") {
        cfg.forward_env = strings(&value)
            .ok_or_else(|| invalid("forward_env must be a list of variable names"))?;
    }
    let legacy_floor = raw.remove("desktop_reserve_gib");
    if let Some(value) = raw.remove("desktop_reserve_floor_gib").or(legacy_floor) {
        cfg.desktop_reserve_floor_gib = nonnegative(&value)?;
    }
    if let Some(value) = raw.remove("outside_memory_window_seconds") {
        cfg.outside_memory_window_seconds = nonnegative(&value).map_err(|_| {
            invalid("outside_memory_window_seconds must be a nonnegative finite number")
        })?;
    }
    if let Some(value) = raw.remove("outside_cpu_tolerance") {
        cfg.outside_cpu_tolerance = nonnegative(&value)?;
    }
    if let Some(value) = raw.remove("concurrent_spikes") {
        cfg.concurrent_spikes = value
            .as_integer()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid("concurrent_spikes must be a nonnegative integer"))?;
    }
    if let Some(value) = raw.remove("steady_time_fraction") {
        cfg.steady_time_fraction = parse_steady_time_fraction(&value, "steady_time_fraction")?;
    }
    if let Some(value) = raw.remove("quiet_max_attempts") {
        cfg.quiet_max_attempts = value
            .as_integer()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0)
            .ok_or_else(|| invalid("quiet_max_attempts must be a positive integer"))?;
    }
    for (key, fraction) in [
        (
            "user_reserve_cpu_fraction",
            &mut cfg.user_reserve_cpu_fraction,
        ),
        (
            "user_reserve_memory_fraction",
            &mut cfg.user_reserve_memory_fraction,
        ),
    ] {
        if let Some(value) = raw.remove(key) {
            *fraction = nonnegative(&value)?;
            if *fraction > 1.0 {
                return Err(invalid(&format!("{key} must be between 0 and 1")));
            }
        }
    }
    for (key, value) in raw {
        let number = positive(&value)?;
        match key.as_str() {
            "outside_cpu_window_seconds" => cfg.outside_cpu_window_seconds = number,
            "user_handoff_memory_gib" => cfg.user_handoff_memory_gib = number,
            "suggest_min_cpus" => cfg.suggest_min_cpus = number,
            "suggest_min_rss_gib" => cfg.suggest_min_rss_gib = number,
            "suggest_min_seconds" => cfg.suggest_min_seconds = number,
            "default_job_gib" => cfg.default_job_gib = number,
            "memory_some_avg10_limit" => cfg.memory_some_avg10_limit = number,
            "quiet_seconds" => cfg.quiet_seconds = number,
            "quiet_idle_cpus" => cfg.quiet_idle_cpus = number,
            "quiet_core_busy_percent" => cfg.quiet_core_busy_percent = number,
            "quiet_external_cpus" => cfg.quiet_external_cpus = number,
            "max_parallel" => cfg.max_parallel = Some(number),
            "memory_high_factor" => cfg.memory_high_factor = Some(number),
            _ => {}
        }
    }
    Ok(cfg)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinCpu {
    Auto,
    Fixed(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeavyRule {
    pub patterns: Vec<String>,
    pub unless: Vec<String>,
    pub when_env: BTreeMap<String, String>,
    pub pin_cpu: Option<PinCpu>,
    pub memory: Option<Value>,
    pub steady_time_fraction: Option<f64>,
    pub quiet: bool,
    pub exclusive: Vec<String>,
}

impl HeavyRule {
    pub fn identity(&self, repo: Option<&str>) -> String {
        // Match order matters. `unless` and `when_env` are sets of predicates.
        let unless: BTreeSet<_> = self.unless.iter().collect();
        serde_json::json!([1, repo, self.patterns, unless, self.when_env]).to_string()
    }

    pub fn memory_gib(&self) -> io::Result<Option<f64>> {
        self.memory
            .as_ref()
            .filter(|v| truthy(v))
            .map(positive)
            .transpose()
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.is_empty(),
        Value::Integer(n) => *n != 0,
        Value::Float(n) => *n != 0.0,
        Value::Boolean(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::Table(t) => !t.is_empty(),
        Value::Datetime(_) => true,
    }
}

#[derive(Debug)]
pub struct HeavyRules {
    skip: Vec<String>,
    global: Vec<HeavyRule>,
    repos: BTreeMap<String, Vec<HeavyRule>>,
}

impl Default for HeavyRules {
    fn default() -> Self {
        Self {
            skip: ["--help", "-h", "--version", "--list", "--dry-run"]
                .map(str::to_owned)
                .into(),
            global: Vec::new(),
            repos: BTreeMap::new(),
        }
    }
}

impl HeavyRules {
    pub fn rule_by_id(&self, id: &str) -> Option<&HeavyRule> {
        self.global
            .iter()
            .map(|rule| (None, rule))
            .chain(self.repos.iter().flat_map(|(repo, rules)| {
                rules.iter().map(move |rule| (Some(repo.as_str()), rule))
            }))
            .find(|(repo, rule)| rule.identity(*repo) == id)
            .map(|(_, rule)| rule)
    }

    pub fn matched_environment(
        &self,
        matches: impl Fn(&str, &str) -> bool,
    ) -> HashMap<String, String> {
        self.global
            .iter()
            .chain(self.repos.values().flatten())
            .flat_map(|rule| &rule.when_env)
            .filter(|(key, value)| matches(key, value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

pub fn heavy_rules(directory: &Path) -> io::Result<HeavyRules> {
    let text = match fs::read_to_string(directory.join("heavy.toml")) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(HeavyRules::default()),
        Err(err) => return Err(err),
    };
    let raw = table(&text)?;
    let mut rules = HeavyRules::default();
    if let Some(skip) = raw.get("skip") {
        rules.skip = strings(skip)
            .ok_or_else(|| invalid("skip in heavy.toml must be a list of arguments"))?;
    }
    rules.global = command_rules(&raw)?;
    if let Some(repos) = raw.get("repo") {
        let bad_repo = || invalid("repo in heavy.toml must contain tables keyed by repository");
        for (key, value) in repos.as_table().ok_or_else(bad_repo)? {
            rules.repos.insert(
                key.clone(),
                command_rules(value.as_table().ok_or_else(bad_repo)?)?,
            );
        }
    }
    Ok(rules)
}

fn command_rules(raw: &Table) -> io::Result<Vec<HeavyRule>> {
    let Some(commands) = raw.get("command") else {
        return Ok(Vec::new());
    };
    let bad_match = || invalid("each [[command]] in heavy.toml needs match = [\"program\", ...]");
    let commands = commands.as_array().ok_or_else(bad_match)?;
    let mut rules = Vec::with_capacity(commands.len());
    for entry in commands {
        let rule = entry.as_table().ok_or_else(bad_match)?;
        let patterns = rule
            .get("match")
            .and_then(strings)
            .filter(|patterns| !patterns.is_empty())
            .ok_or_else(bad_match)?;
        let unless = match rule.get("unless") {
            Some(value) => strings(value)
                .ok_or_else(|| invalid("unless in heavy.toml must be a list of globs"))?,
            None => Vec::new(),
        };
        let mut when_env = BTreeMap::new();
        if let Some(env) = rule.get("when_env") {
            let bad_env = || invalid("when_env in heavy.toml must map variable names to strings");
            for (key, value) in env.as_table().ok_or_else(bad_env)? {
                when_env.insert(key.clone(), value.as_str().ok_or_else(bad_env)?.to_owned());
            }
        }
        let pin_cpu = match rule.get("pin_cpu") {
            None => None,
            Some(Value::String(mode)) if mode == "auto" => Some(PinCpu::Auto),
            Some(Value::Integer(cpu)) if *cpu >= 0 => Some(PinCpu::Fixed(*cpu as u64)),
            _ => {
                return Err(invalid(
                    "pin_cpu in heavy.toml must be \"auto\" or a nonnegative logical CPU number",
                ));
            }
        };
        let exclusive = match rule.get("exclusive") {
            None => Vec::new(),
            Some(Value::String(name)) => vec![name.clone()],
            Some(value) => strings(value).ok_or_else(|| {
                invalid("exclusive in heavy.toml must be a resource name or a list of names")
            })?,
        };
        for name in &exclusive {
            validate_exclusive_name(name)?;
        }
        rules.push(HeavyRule {
            patterns,
            unless,
            when_env,
            pin_cpu,
            memory: rule.get("memory").cloned(),
            steady_time_fraction: rule
                .get("steady_time_fraction")
                .map(|value| {
                    parse_steady_time_fraction(value, "steady_time_fraction in heavy.toml")
                })
                .transpose()?,
            quiet: rule.get("quiet").is_some_and(truthy),
            exclusive,
        });
    }
    Ok(rules)
}

pub fn validate_exclusive_name(name: &str) -> io::Result<()> {
    if name.trim().is_empty() || name.starts_with("worktree:") {
        return Err(invalid(
            "exclusive resource names must be nonempty and cannot start with 'worktree:'",
        ));
    }
    Ok(())
}

pub fn exclusive_resources(names: &[String], cwd: &Path) -> Vec<String> {
    let mut resources: BTreeSet<_> = names.iter().cloned().collect();
    if resources.remove("worktree") {
        let output = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(cwd)
            // Git itself may be shimmed. This lookup must run directly.
            .env("HEADROOM_ACTIVE", "1")
            .output()
            .ok()
            .filter(|output| output.status.success());
        let root = output
            .as_ref()
            .and_then(|output| std::str::from_utf8(&output.stdout).ok())
            .and_then(|path| path.strip_suffix('\n'))
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .unwrap_or(cwd);
        resources.insert(format!("worktree:{}", root.display()));
    }
    resources.into_iter().collect()
}

fn git_common_dir(cwd: &Path) -> Option<PathBuf> {
    for directory in cwd.ancestors() {
        let dot_git = directory.join(".git");
        let git_dir = match fs::metadata(&dot_git) {
            Ok(metadata) if metadata.is_dir() => dot_git,
            Ok(metadata) if metadata.is_file() => {
                let marker = fs::read_to_string(dot_git).ok()?;
                let target = marker.strip_prefix("gitdir:")?.trim();
                if target.is_empty() {
                    return None;
                }
                directory.join(target)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            _ => return None,
        };
        let common_dir = match fs::read_to_string(git_dir.join("commondir")) {
            Ok(relative) if !relative.trim().is_empty() => git_dir.join(relative.trim()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => git_dir,
            _ => return None,
        };
        return common_dir.canonicalize().ok().filter(|path| path.is_dir());
    }
    None
}

fn git_config_value(value: &str) -> Option<String> {
    let mut chars = value.trim_start().chars();
    let mut result = String::new();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            '\\' => result.push(match chars.next()? {
                'n' => '\n',
                't' => '\t',
                'b' => '\x08',
                escaped @ ('"' | '\\') => escaped,
                _ => return None,
            }),
            _ => result.push(ch),
        }
    }
    (!quoted).then_some(result)
}

fn origin_url(git_config: &str) -> Option<String> {
    let mut origin = false;
    for line in git_config.lines().map(str::trim) {
        if let Some((section, _)) = line.strip_prefix('[').and_then(|line| line.split_once(']')) {
            let (kind, name) = section
                .trim()
                .split_once(char::is_whitespace)
                .unwrap_or((section, ""));
            origin = (kind.eq_ignore_ascii_case("remote") && name.trim() == "\"origin\"")
                || section.eq_ignore_ascii_case("remote.origin");
        } else if origin
            && let Some((key, value)) = line.split_once('=')
            && key.trim_end().eq_ignore_ascii_case("url")
        {
            return git_config_value(value);
        }
    }
    None
}

fn normalize_origin(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let (address, separator) = if let Some((_, address)) = url.split_once("://") {
        (address, Some(address.find('/').unwrap_or(address.len())))
    } else {
        // SCP-style URLs have a colon before the first slash, outside an IPv6 host.
        let prefix = url.split('/').next().unwrap_or_default();
        let host_end = match (prefix.find('['), prefix.find(']')) {
            (Some(open), Some(close)) if open < close && !prefix[..open].contains(':') => close + 1,
            _ => 0,
        };
        (
            url,
            prefix[host_end..].find(':').map(|colon| host_end + colon),
        )
    };
    let mut normalized = match separator {
        Some(index) => {
            let (authority, path) = address.split_at(index);
            let host = authority.rsplit('@').next().unwrap_or_default();
            if path.is_empty() {
                host.to_owned()
            } else {
                format!("{host}/{}", path[1..].trim_start_matches('/'))
            }
        }
        None => address.to_owned(),
    };
    if normalized.ends_with(".git") {
        normalized.truncate(normalized.len() - ".git".len());
    }
    normalized
}

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct RepositoryScope {
    pub common_dir: Option<String>,
    pub origin: Option<String>,
}

impl RepositoryScope {
    pub fn resolve(cwd: &Path) -> Self {
        let Some(common_dir) = git_common_dir(cwd) else {
            return Self::default();
        };
        let origin = fs::read_to_string(common_dir.join("config"))
            .ok()
            .and_then(|config| origin_url(&config))
            .map(|url| normalize_origin(&url))
            .filter(|key| !key.is_empty());
        Self {
            common_dir: common_dir.into_os_string().into_string().ok(),
            origin,
        }
    }

    pub fn key(&self) -> Option<&str> {
        self.origin.as_deref().or(self.common_dir.as_deref())
    }
}

struct CharacterClass {
    negated: bool,
    literals: Vec<char>,
    ranges: Vec<std::ops::RangeInclusive<char>>,
}

impl CharacterClass {
    fn parse(class: &[char]) -> Self {
        let (negated, class) = match class {
            ['!', rest @ ..] => (true, rest),
            _ => (false, class),
        };
        // A hyphen can form a range only with a character on either side.
        // Keep the intervening chunks so removing an inverted range preserves
        // any neighboring literal hyphens.
        let mut chunks = Vec::new();
        let mut start = 0;
        let mut search = 1;
        while search < class.len() {
            let Some(offset) = class[search..].iter().position(|&c| c == '-') else {
                break;
            };
            let end = search + offset;
            if end == class.len() - 1 {
                break;
            }
            chunks.push(class[start..end].to_vec());
            start = end + 1;
            search = end + 3;
        }
        chunks.push(class[start..].to_vec());
        for index in (1..chunks.len()).rev() {
            if chunks[index - 1].last() > chunks[index].first() {
                let right = chunks.remove(index);
                chunks[index - 1].pop();
                chunks[index - 1].extend_from_slice(&right[1..]);
            }
        }
        let mut ranges = Vec::new();
        for index in 1..chunks.len() {
            let last = chunks[index].remove(0);
            let first = chunks[index - 1].pop().expect("range has a left endpoint");
            ranges.push(first..=last);
        }
        Self {
            negated,
            literals: chunks.into_iter().flatten().collect(),
            ranges,
        }
    }

    fn contains(&self, ch: char) -> bool {
        self.negated
            != (self.literals.contains(&ch) || self.ranges.iter().any(|range| range.contains(&ch)))
    }
}

pub fn fnmatchcase(word: &str, pattern: &str) -> bool {
    let word: Vec<_> = word.chars().collect();
    let pattern: Vec<_> = pattern.chars().collect();
    let mut matches = vec![false; word.len() + 1];
    matches[0] = true;
    let mut index = 0;
    while let Some(&token) = pattern.get(index) {
        index += 1;
        if token == '*' {
            for pos in 1..matches.len() {
                matches[pos] |= matches[pos - 1];
            }
            continue;
        }
        let mut class = None;
        if token == '[' {
            let mut end = index;
            end += usize::from(pattern.get(end) == Some(&'!'));
            end += usize::from(pattern.get(end) == Some(&']'));
            if let Some(offset) = pattern
                .get(end..)
                .and_then(|tail| tail.iter().position(|c| *c == ']'))
            {
                end += offset;
                class = Some(CharacterClass::parse(&pattern[index..end]));
                index = end + 1;
            }
        }
        for pos in (1..matches.len()).rev() {
            let ch = word[pos - 1];
            matches[pos] = matches[pos - 1]
                && class
                    .as_ref()
                    .map_or(token == '?' || token == ch, |set| set.contains(ch));
        }
        matches[0] = false;
    }
    matches[word.len()]
}

#[derive(Debug, PartialEq)]
pub enum ShimMatch<'a> {
    Skip(&'a str),
    Rule {
        repo: Option<&'a str>,
        index: usize,
        rule: &'a HeavyRule,
    },
    Direct,
}

pub fn classify<'a>(
    argv: &[&str],
    rules: &'a HeavyRules,
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
) -> ShimMatch<'a> {
    let repo = cwd
        .filter(|_| !rules.repos.is_empty())
        .map(RepositoryScope::resolve);
    classify_in_repo(argv, rules, env, repo.as_ref())
}

pub fn classify_in_repo<'a>(
    argv: &[&str],
    rules: &'a HeavyRules,
    env: &HashMap<String, String>,
    repo: Option<&RepositoryScope>,
) -> ShimMatch<'a> {
    let Some((program, args)) = argv.split_first() else {
        return ShimMatch::Direct;
    };
    if let Some(skip) = rules.skip.iter().find(|skip| args.contains(&skip.as_str())) {
        return ShimMatch::Skip(skip);
    }

    let basename = program.rsplit('/').next().unwrap_or_default();
    let first_match = |commands: &'a [HeavyRule], repo| {
        commands.iter().enumerate().find_map(|(index, rule)| {
            let (first, rest) = rule.patterns.split_first()?;
            (fnmatchcase(basename, first)
                && rule
                    .when_env
                    .iter()
                    .all(|(key, value)| env.get(key) == Some(value))
                && !rule
                    .unless
                    .iter()
                    .any(|pattern| args.iter().any(|word| fnmatchcase(word, pattern)))
                && {
                    let mut words = args.iter();
                    rest.iter()
                        .all(|pattern| words.any(|word| fnmatchcase(word, pattern)))
                })
            .then_some(ShimMatch::Rule { repo, index, rule })
        })
    };
    let scoped_match = |key: &str| {
        let (key, commands) = rules.repos.get_key_value(key)?;
        first_match(commands, Some(key.as_str()))
    };
    if let Some(repo) = repo {
        if let Some(found) = repo.common_dir.as_deref().and_then(scoped_match) {
            return found;
        }
        if let Some(found) = repo.origin.as_deref().and_then(scoped_match) {
            return found;
        }
    }
    first_match(&rules.global, None).unwrap_or(ShimMatch::Direct)
}

pub fn forwarded(
    environ: &HashMap<String, String>,
    names: &[impl AsRef<str>],
) -> HashMap<String, String> {
    environ
        .iter()
        .filter(|(key, _)| {
            names.iter().any(|name| {
                let name = name.as_ref();
                name.strip_suffix('*')
                    .map_or(key.as_str() == name, |prefix| key.starts_with(prefix))
            })
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

// Resolve symlinks even when their final target is currently missing.
fn resolved(path: &Path) -> io::Result<PathBuf> {
    fn walk(path: &Path, depth: u32) -> io::Result<PathBuf> {
        if depth == 40 {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        if let Ok(path) = path.canonicalize() {
            return Ok(path);
        }
        let Some(parent) = path.parent() else {
            return Ok(path.to_owned());
        };
        let mut base = walk(parent, depth)?;
        let Some(name) = path.components().next_back() else {
            return Ok(base);
        };
        if name == std::path::Component::ParentDir {
            base.pop();
            return Ok(base);
        }
        let path = base.join(name);
        match fs::read_link(&path) {
            Ok(target) => walk(&base.join(target), depth + 1),
            Err(_) => Ok(path),
        }
    }
    walk(&std::path::absolute(path)?, 0)
}

pub fn real_program(name: &str, path: &OsStr, shim: &Path) -> io::Result<PathBuf> {
    let shim = resolved(shim)?;
    for directory in std::env::split_paths(path) {
        let candidate = directory.join(name);
        if candidate.is_file()
            && let Ok(c_path) = CString::new(candidate.as_os_str().as_bytes())
            // SAFETY: c_path is a valid NUL-terminated path for the duration of access.
            && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0
            && resolved(&candidate)? != shim
        {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("{name} not found on PATH"),
    ))
}

pub fn sync_shims(rules: &HeavyRules, shim_dir: &Path, shim_path: &Path) -> io::Result<i32> {
    let wanted: BTreeSet<_> = rules
        .global
        .iter()
        .chain(rules.repos.values().flatten())
        .filter_map(|rule| rule.patterns.first())
        .filter(|name| !name.contains(['*', '?', '[']))
        .map(String::as_str)
        .collect();
    fs::create_dir_all(shim_dir)?;
    let shim = resolved(shim_path)?;
    for entry in fs::read_dir(shim_dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_symlink()
            && resolved(&path)? == shim
            && !entry
                .file_name()
                .to_str()
                .is_some_and(|name| wanted.contains(name))
        {
            fs::remove_file(&path)?;
            println!("removed shim {}", path.display());
        }
    }
    for name in wanted {
        let path = shim_dir.join(name);
        if path.is_symlink() && resolved(&path)? == shim {
            continue;
        }
        match symlink(shim_path, &path) {
            Ok(()) => println!("linked shim {}", path.display()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                eprintln!(
                    "headroom: skipped {name}: {} already exists",
                    path.display()
                );
            }
            Err(err) => return Err(err),
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "hr-config-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn config_rejects_bad_forward_env() {
        let tmp = Temp::new();
        let file = tmp.0.join("config.toml");
        fs::write(&file, "default_job_gib = 4\nforward_env = \"MOJO_*\"\n").unwrap();
        assert_eq!(
            config(&tmp.0).unwrap_err().to_string(),
            "forward_env must be a list of variable names"
        );
        fs::write(&file, "").unwrap();
        assert_eq!(config(&tmp.0).unwrap(), Config::default());
        for value in ["0", "-2", "nan", "inf"] {
            fs::write(&file, format!("memory_high_factor = {value}")).unwrap();
            assert_eq!(
                config(&tmp.0).unwrap_err().to_string(),
                "expected a positive finite number"
            );
        }
    }

    #[test]
    fn user_reservation_config_accepts_fractions_and_memory_threshold() {
        let tmp = Temp::new();
        let path = tmp.0.join("config.toml");
        fs::write(
            &path,
            "user_reserve_cpu_fraction = 0\nuser_reserve_memory_fraction = 0.75\nuser_handoff_memory_gib = 2.5\n",
        )
        .unwrap();
        let cfg = config(&tmp.0).unwrap();
        assert_eq!(cfg.user_reserve_cpu_fraction, 0.);
        assert_eq!(cfg.user_reserve_memory_fraction, 0.75);
        assert_eq!(cfg.user_handoff_memory_bytes(), 5 << 29);
        fs::write(&path, "user_reserve_cpu_fraction = 1.01\n").unwrap();
        assert!(config(&tmp.0).is_err());
    }

    #[test]
    fn outside_memory_window_config_defaults_and_validates() {
        let tmp = Temp::new();
        let path = tmp.0.join("config.toml");
        fs::write(&path, "").unwrap();
        assert_eq!(config(&tmp.0).unwrap().outside_memory_window_seconds, 300.0);
        for (value, expected) in [("0", 0.0), ("12.5", 12.5)] {
            fs::write(&path, format!("outside_memory_window_seconds = {value}")).unwrap();
            assert_eq!(
                config(&tmp.0).unwrap().outside_memory_window_seconds,
                expected
            );
        }
        for value in ["-1", "nan", "inf", "-inf", "[]"] {
            fs::write(&path, format!("outside_memory_window_seconds = {value}")).unwrap();
            let error = config(&tmp.0).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "outside_memory_window_seconds must be a nonnegative finite number"
            );
        }
    }

    #[test]
    fn steady_time_fraction_config_defaults_and_validates() {
        let tmp = Temp::new();
        let path = tmp.0.join("config.toml");
        fs::write(&path, "").unwrap();
        assert_eq!(config(&tmp.0).unwrap().steady_time_fraction, 0.10);
        for (value, expected) in [("0.25", 0.25), ("1", 1.0)] {
            fs::write(&path, format!("steady_time_fraction = {value}")).unwrap();
            assert_eq!(config(&tmp.0).unwrap().steady_time_fraction, expected);
        }
        for value in ["0", "-0.1", "1.01", "nan", "inf", "-inf", "[]"] {
            fs::write(&path, format!("steady_time_fraction = {value}")).unwrap();
            let error = config(&tmp.0).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "steady_time_fraction must be a finite number in (0, 1]"
            );
        }
    }

    #[test]
    fn heavy_rules_validate() {
        let tmp = Temp::new();
        assert!(heavy_rules(&tmp.0).unwrap().global.is_empty());
        let file = tmp.0.join("heavy.toml");
        for (rule, expected) in [
            ("match = 'uv'", "each [[command]]"),
            ("match = []", "each [[command]]"),
            ("match = ['uv']\nunless = 'build'", "unless"),
            ("match = ['uv']\nwhen_env = { FOO = 1 }", "when_env"),
            ("match = ['uv']\npin_cpu = true", "pin_cpu"),
            ("match = ['uv']\npin_cpu = -1", "pin_cpu"),
            ("match = ['uv']\nexclusive = true", "exclusive"),
            ("match = ['uv']\nexclusive = ['gpu', 1]", "exclusive"),
            ("match = ['uv']\nexclusive = ''", "exclusive"),
            ("match = ['uv']\nexclusive = 'worktree:/tmp'", "exclusive"),
        ] {
            fs::write(&file, format!("[[command]]\n{rule}\n")).unwrap();
            assert!(
                heavy_rules(&tmp.0)
                    .unwrap_err()
                    .to_string()
                    .starts_with(expected)
            );
        }
        fs::write(
            &file,
            "[[command]]\nmatch = ['uv']\npin_cpu = 'auto'\nmemory = 6\nquiet = true\n",
        )
        .unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        assert_eq!(rules.global[0].pin_cpu, Some(PinCpu::Auto));
        assert_eq!(rules.global[0].memory_gib().unwrap(), Some(6.0));
        assert!(rules.global[0].quiet);
        fs::write(&file, "skip = [false]").unwrap();
        assert!(
            heavy_rules(&tmp.0)
                .unwrap_err()
                .to_string()
                .starts_with("skip")
        );
    }

    #[test]
    fn heavy_rule_steady_time_fraction_validates_and_preserves_identity() {
        let tmp = Temp::new();
        let path = tmp.0.join("heavy.toml");
        let repo = "github.com/owner/project";
        let source = "[[repo.'github.com/owner/project'.command]]\nmatch = ['build']\n";
        fs::write(&path, source).unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        let original = &rules.repos[repo][0];
        assert_eq!(original.steady_time_fraction, None);
        let id = original.identity(Some(repo));

        for (value, expected) in [("0.33", 0.33), ("1", 1.0)] {
            fs::write(&path, format!("{source}steady_time_fraction = {value}")).unwrap();
            let rules = heavy_rules(&tmp.0).unwrap();
            let rule = &rules.repos[repo][0];
            assert_eq!(rule.steady_time_fraction, Some(expected));
            assert_eq!(rule.identity(Some(repo)), id);
            assert_eq!(rules.rule_by_id(&id), Some(rule));
        }
        for value in ["0", "-0.1", "1.01", "nan", "inf", "-inf", "[]"] {
            fs::write(&path, format!("{source}steady_time_fraction = {value}")).unwrap();
            let error = heavy_rules(&tmp.0).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "steady_time_fraction in heavy.toml must be a finite number in (0, 1]"
            );
        }
    }

    #[test]
    fn rule_identity_tracks_match_predicates_and_scope() {
        let raw = table(
            r#"[[command]]
               match = ["uv", "run", "bench.py"]
               unless = ["--setup", "--fast"]
               when_env = { THREADS = "1", MODE = "test" }
               memory = 2"#,
        )
        .unwrap();
        let rule = command_rules(&raw).unwrap().pop().unwrap();
        let mut edited = rule.clone();
        edited.memory = Some(Value::Integer(8));
        edited.quiet = true;
        edited.unless.reverse();
        let key = rule.identity(Some("example.org/repo"));
        assert_eq!(key, edited.identity(Some("example.org/repo")));
        assert_ne!(key, edited.identity(None));
        edited.patterns.swap(1, 2);
        assert_ne!(key, edited.identity(Some("example.org/repo")));
        edited.patterns.swap(1, 2);
        edited.when_env.insert("THREADS".into(), "2".into());
        assert_ne!(key, edited.identity(Some("example.org/repo")));
    }

    #[test]
    fn exclusive_rules_accept_one_name_or_a_list_and_scope_to_cwd_outside_git() {
        let tmp = Temp::new();
        fs::write(
            tmp.0.join("heavy.toml"),
            "[[command]]\nmatch = ['bench']\nexclusive = 'gpu'\n\
             [[command]]\nmatch = ['build']\nexclusive = ['gpu', 'worktree', 'gpu']\n",
        )
        .unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        assert_eq!(rules.global[0].exclusive, ["gpu"]);
        assert_eq!(rules.global[1].exclusive, ["gpu", "worktree", "gpu"]);
        assert_eq!(
            exclusive_resources(&rules.global[1].exclusive, &tmp.0),
            ["gpu".to_owned(), format!("worktree:{}", tmp.0.display())]
        );
    }

    #[test]
    fn classify_matches_ordered_words_with_globs() {
        let tmp = Temp::new();
        fs::write(
            tmp.0.join("heavy.toml"),
            r#"
[[command]]
match = ["uv", "run", "mojo", "build"]
[[command]]
match = ["uv", "run", "*run_tests.py"]
memory = 6
[[command]]
match = ["bench"]
quiet = true
when_env = { MODE = "measure" }
"#,
        )
        .unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        let env = HashMap::new();
        for (command, expected) in [
            ("/usr/bin/uv run --frozen mojo build x", Some(0)),
            ("uv run scripts/run_tests.py -k x", Some(1)),
            ("uv run build mojo", None),
            ("uv sync", None),
            ("xuv run mojo build", None),
            ("bench", None),
        ] {
            let argv = command.split_whitespace().collect::<Vec<_>>();
            let expected = expected.map_or(ShimMatch::Direct, |index| ShimMatch::Rule {
                repo: None,
                index,
                rule: &rules.global[index],
            });
            assert_eq!(classify(&argv, &rules, &env, None), expected);
        }
        let env = HashMap::from([("MODE".into(), "measure".into())]);
        assert!(matches!(
            classify(&["bench"], &rules, &env, None),
            ShimMatch::Rule {
                repo: None,
                index: 2,
                ..
            }
        ));
    }

    #[test]
    fn skip_arguments_are_exact_and_the_override_replaces_defaults() {
        let tmp = Temp::new();
        let file = tmp.0.join("heavy.toml");
        let commands = "[[command]]\nmatch = ['*']\n";
        fs::write(&file, commands).unwrap();
        let env = HashMap::new();
        let rules = heavy_rules(&tmp.0).unwrap();
        for arg in ["--help", "-h", "--version", "--list", "--dry-run"] {
            assert_eq!(
                classify(&["bench", "run", arg], &rules, &env, None),
                ShimMatch::Skip(arg)
            );
        }
        for argv in [
            ["--help", "run"],
            ["bench", "--help=true"],
            ["bench", "-hx"],
        ] {
            assert!(matches!(
                classify(&argv, &rules, &env, None),
                ShimMatch::Rule { .. }
            ));
        }
        fs::write(&file, format!("skip = ['--probe']\n{commands}")).unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        assert_eq!(
            classify(&["bench", "--probe"], &rules, &env, None),
            ShimMatch::Skip("--probe")
        );
        assert!(matches!(
            classify(&["bench", "--help"], &rules, &env, None),
            ShimMatch::Rule { .. }
        ));
        fs::write(&file, format!("skip = []\n{commands}")).unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        assert!(matches!(
            classify(&["bench", "--help"], &rules, &env, None),
            ShimMatch::Rule { .. }
        ));
    }

    #[test]
    fn unless_uses_globs_and_continues_to_the_next_rule() {
        let tmp = Temp::new();
        fs::write(
            tmp.0.join("heavy.toml"),
            r#"
[[command]]
match = ["uv", "run", "*ci_benchmark.py"]
unless = ["prepare", "--sample=*"]
quiet = true
[[command]]
match = ["uv", "run", "*ci_benchmark.py"]
memory = 3
"#,
        )
        .unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        let env = HashMap::new();
        for (command, expected) in [
            ("uv run scripts/ci_benchmark.py compare", 0),
            ("uv run scripts/ci_benchmark.py prepare", 1),
            ("uv run --sample=quick scripts/ci_benchmark.py", 1),
        ] {
            let argv = command.split_whitespace().collect::<Vec<_>>();
            assert_eq!(
                classify(&argv, &rules, &env, None),
                ShimMatch::Rule {
                    repo: None,
                    index: expected,
                    rule: &rules.global[expected],
                }
            );
        }
    }

    #[test]
    fn normalizes_origin_urls() {
        for url in [
            "git@github.com:owner/strut.git",
            "https://github.com/owner/strut",
            "ssh://git@github.com/owner/strut.git/",
            "git://github.com/owner/strut.git",
        ] {
            assert_eq!(normalize_origin(url), "github.com/owner/strut", "{url}");
        }
        assert_eq!(
            normalize_origin("ssh://git@example.com:2222/org/name@2.git"),
            "example.com:2222/org/name@2"
        );
        assert_eq!(normalize_origin("git@[::1]:org/name.git"), "[::1]/org/name");
        assert_eq!(normalize_origin("file:///repos/strut.git"), "/repos/strut");
    }

    #[test]
    fn worktree_uses_common_dir_and_scoped_rules_take_precedence() {
        let tmp = Temp::new();
        let checkout = tmp.0.join("main");
        let common = checkout.join(".git");
        let git_dir = common.join("worktrees/linked");
        let worktree = tmp.0.join("linked");
        let cwd = worktree.join("nested");
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../main/.git/worktrees/linked\n",
        )
        .unwrap();
        fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        fs::write(
            common.join("config"),
            r#"
[remote "upstream"]
    url = https://github.com/other/strut.git
[Remote "origin"] # primary
    URL = "git@github.com:owner/strut.git" ; fetch URL
"#,
        )
        .unwrap();
        let common = common.canonicalize().unwrap();
        assert_eq!(git_common_dir(&cwd).as_ref(), Some(&common));
        assert_eq!(git_common_dir(&checkout).as_ref(), Some(&common));
        fs::write(
            tmp.0.join("heavy.toml"),
            format!(
                r#"
[[command]]
match = ["uv", "run"]
[[repo."github.com/owner/strut".command]]
match = ["uv", "run", "*bench.py"]
[[repo.{common:?}.command]]
match = ["uv", "run", "*bench.py"]
unless = ["remote-only"]
"#
            ),
        )
        .unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        let env = HashMap::new();
        for (cwd, command, expected_repo) in [
            (checkout.as_path(), "uv run bench.py", common.to_str()),
            (cwd.as_path(), "uv run bench.py", common.to_str()),
            (
                cwd.as_path(),
                "uv run bench.py remote-only",
                Some("github.com/owner/strut"),
            ),
            (cwd.as_path(), "uv run other.py", None),
            (tmp.0.as_path(), "uv run bench.py", None),
        ] {
            let argv = command.split_whitespace().collect::<Vec<_>>();
            assert!(
                matches!(
                    classify(&argv, &rules, &env, Some(cwd)),
                    ShimMatch::Rule { repo, index: 0, .. } if repo == expected_repo
                ),
                "{command} in {}",
                cwd.display()
            );
        }
    }

    #[test]
    fn shims_follow_heavy_list() {
        let tmp = Temp::new();
        let shim = tmp.0.join("missing-shim");
        let bin = tmp.0.join("bin");
        fs::create_dir(&bin).unwrap();
        symlink(&shim, bin.join("stale")).unwrap();
        fs::write(bin.join("mojo"), "someone else's").unwrap();
        fs::write(
            tmp.0.join("heavy.toml"),
            r#"
[[command]]
match = ["uv", "run"]
[[command]]
match = ["mojo", "build"]
[[command]]
match = ["*.sh"]
[[repo."github.com/owner/strut".command]]
match = ["benchmark"]
"#,
        )
        .unwrap();
        let rules = heavy_rules(&tmp.0).unwrap();
        sync_shims(&rules, &bin, &shim).unwrap();
        sync_shims(&rules, &bin, &shim).unwrap();
        let entries = fs::read_dir(&bin)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            entries,
            ["benchmark".into(), "mojo".into(), "uv".into()]
                .into_iter()
                .collect()
        );
        assert_eq!(fs::read_link(bin.join("uv")).unwrap(), shim);
        assert_eq!(
            fs::read_to_string(bin.join("mojo")).unwrap(),
            "someone else's"
        );
    }

    #[test]
    fn fnmatch_edge_cases() {
        for (word, pattern, expected) in [
            ("", "**", true),
            ("", "?", false),
            ("dir/.x", "*", true),
            ("\n", "?", true),
            ("é", "?", true),
            ("A", "[a-z]", false),
            ("]", "[]]", true),
            ("a", "[!]]", true),
            ("]", "[!]]", false),
            ("^", "[^x]", true),
            ("x", "[^x]", true),
            ("[x", "[x", true),
            ("[]", "[]", true),
            ("-", "[a-]", true),
            ("-", "[a-b-c]", true),
            ("-", "[z-a-c]", true),
            ("b", "[z-a]", false),
            ("é", "[!z-a]", true),
            ("&", "[a&&b]", true),
            ("\\", "[\\]", true),
            ("b", "[a--c]", false),
        ] {
            assert_eq!(fnmatchcase(word, pattern), expected, "{word:?} {pattern:?}");
        }
    }
}

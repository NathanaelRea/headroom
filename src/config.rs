//! Configuration, transparent command rules, and shim management.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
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
    pub outside_cpu_tolerance: f64,
    pub outside_cpu_window_seconds: f64,
    pub user_reserve_cpu_fraction: f64,
    pub user_reserve_memory_fraction: f64,
    pub user_handoff_memory_gib: f64,
    pub default_job_gib: f64,
    pub memory_some_avg10_limit: f64,
    pub quiet_seconds: f64,
    pub quiet_idle_cpus: f64,
    pub quiet_core_busy_percent: f64,
    pub quiet_external_cpus: f64,
    pub max_parallel: Option<f64>,
    pub memory_high_factor: Option<f64>,
    pub forward_env: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            desktop_reserve_floor_gib: 1.0,
            outside_cpu_tolerance: 1.5,
            outside_cpu_window_seconds: 20.0,
            user_reserve_cpu_fraction: 0.5,
            user_reserve_memory_fraction: 0.5,
            user_handoff_memory_gib: 1.0,
            default_job_gib: 4.0,
            memory_some_avg10_limit: 5.0,
            quiet_seconds: 10.0,
            quiet_idle_cpus: 1.5,
            quiet_core_busy_percent: 50.0,
            quiet_external_cpus: 1.5,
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
    if let Some(value) = raw.remove("outside_cpu_tolerance") {
        cfg.outside_cpu_tolerance = nonnegative(&value)?;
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
    pub when_env: HashMap<String, String>,
    pub pin_cpu: Option<PinCpu>,
    pub memory: Option<Value>,
    pub quiet: bool,
}

impl HeavyRule {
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

pub fn heavy_rules(directory: &Path) -> io::Result<Vec<HeavyRule>> {
    let text = match fs::read_to_string(directory.join("heavy.toml")) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let raw = table(&text)?;
    let Some(commands) = raw.get("command") else {
        return Ok(Vec::new());
    };
    let bad_match = || invalid("each [[command]] in heavy.toml needs match = [\"program\", ...]");
    commands.as_array().ok_or_else(bad_match)?.iter().map(|entry| {
        let rule = entry.as_table().ok_or_else(bad_match)?;
        let patterns = rule.get("match").and_then(strings)
            .filter(|patterns| !patterns.is_empty()).ok_or_else(bad_match)?;
        let mut when_env = HashMap::new();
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
            _ => return Err(invalid("pin_cpu in heavy.toml must be \"auto\" or a nonnegative logical CPU number")),
        };
        Ok(HeavyRule {
            patterns, when_env, pin_cpu, memory: rule.get("memory").cloned(),
            quiet: rule.get("quiet").is_some_and(truthy),
        })
    }).collect()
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

pub fn classify<'a>(
    argv: &[String],
    rules: &'a [HeavyRule],
    env: &HashMap<String, String>,
) -> Option<&'a HeavyRule> {
    let (program, args) = argv.split_first()?;
    let basename = program.rsplit('/').next()?;
    rules.iter().find(|rule| {
        let Some((first, rest)) = rule.patterns.split_first() else {
            return false;
        };
        fnmatchcase(basename, first)
            && rule
                .when_env
                .iter()
                .all(|(key, value)| env.get(key) == Some(value))
            && {
                let mut words = args.iter();
                rest.iter()
                    .all(|pattern| words.any(|word| fnmatchcase(word, pattern)))
            }
    })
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

pub fn sync_shims(rules: &[HeavyRule], shim_dir: &Path, shim_path: &Path) -> io::Result<i32> {
    let wanted: BTreeSet<_> = rules
        .iter()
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
    fn heavy_rules_validate() {
        let tmp = Temp::new();
        assert!(heavy_rules(&tmp.0).unwrap().is_empty());
        let file = tmp.0.join("heavy.toml");
        for (rule, expected) in [
            ("match = 'uv'", "each [[command]]"),
            ("match = []", "each [[command]]"),
            ("match = ['uv']\nwhen_env = { FOO = 1 }", "when_env"),
            ("match = ['uv']\npin_cpu = true", "pin_cpu"),
            ("match = ['uv']\npin_cpu = -1", "pin_cpu"),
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
        assert_eq!(rules[0].pin_cpu, Some(PinCpu::Auto));
        assert_eq!(rules[0].memory_gib().unwrap(), Some(6.0));
        assert!(rules[0].quiet);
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
            ("/usr/bin/uv run --frozen mojo build x", rules.first()),
            ("uv run scripts/run_tests.py -k x", rules.get(1)),
            ("uv run build mojo", None),
            ("uv sync", None),
            ("xuv run mojo build", None),
            ("bench", None),
        ] {
            let argv = command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(classify(&argv, &rules, &env), expected);
        }
        let env = HashMap::from([("MODE".into(), "measure".into())]);
        assert_eq!(classify(&["bench".into()], &rules, &env), rules.get(2));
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
        assert_eq!(entries, ["mojo".into(), "uv".into()].into_iter().collect());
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

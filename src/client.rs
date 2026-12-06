const HELP: &str = r#"headroom run [--quiet] [--memory GiB] [--exclusive NAME] [--env NAME] -- COMMAND [ARGS...]
                                   Queue, stream output, and exit with the job's code.
headroom [--quiet] [--memory GiB] [--exclusive NAME] [--env NAME] -- COMMAND [ARGS...]
                                   Queue and print the job ID.
headroom status [--live] [--all | ID] | log ID | wait [--timeout SECONDS] ID | cancel ID
headroom history [--quiet] [--details | --json]  Show recorded commands and wait reasons.
headroom profile [--json] ID | [--json] --rule RULE_OR_JOB_ID
headroom foreground -- COMMAND [ARGS...] | hold | resume
headroom timeline [--json]         Review shared scheduler samples and extra-slot opportunities.
headroom shims                     Link shims for the programs named in heavy.toml.
headroom match -- COMMAND [ARGS...]  Show the shim's matching rule or why the command runs directly.
headroom suggest [--json]          Suggest rules for heavy agent commands seen outside the queue.
hr user [DURATION | off]           Reserve CPU and RAM until outside load rises or time runs out (default 30m).
hr user --pid PID | -- COMMAND     Share the machine until the selected process exits.
hr is short for headroom. Submissions print a job ID. Nested submissions run inline.
wait exits with the job's code, or 124 if --timeout elapses first (the job keeps running)."#;

use crate::{
    config, control, daemon,
    db::{self, Fallible},
    exec, history_model,
    paths::{Executable, Paths},
    proto::{self, Payload, Request, Response, Submission},
    status::{self, HistoryFormat},
    suggest, timeline, user_work,
};
use rusqlite::OptionalExtension;
use std::{
    env, fs, io,
    os::{
        fd::AsFd,
        unix::{
            ffi::OsStringExt,
            fs::DirBuilderExt,
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub fn main(args: Vec<String>) -> i32 {
    match dispatch(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("headroom: {error}");
            1
        }
    }
}

fn dispatch(original: &[String]) -> Fallible<i32> {
    let args: Vec<_> = original.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), [] | ["--help" | "-h"]) {
        println!("{HELP}");
        return Ok(0);
    }
    let paths = Paths::load()?;
    if let ["match", options @ ..] = args.as_slice() {
        return explain_match(&paths, options);
    }
    if let ["suggest", options @ ..] = args.as_slice() {
        const USAGE: &str = "usage: headroom suggest [--json]";
        match options {
            [] | ["--json"] => suggest::show(&paths, !options.is_empty())?,
            ["-h" | "--help"] => println!("{USAGE}"),
            _ => {
                return Ok(argument_error(
                    "headroom suggest",
                    USAGE,
                    "unexpected arguments",
                ));
            }
        }
        return Ok(0);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.control)?;
    match args.as_slice() {
        ["_daemon"] => daemon::run(paths)?,
        ["_exec", id] => exec::exec_job(id.parse()?, &paths.runtime, &paths.instance)?,
        ["_record", id] => exec::record(id.parse()?, &paths.runtime, &paths.state)?,
        ["_exec", id, runtime, instance] => {
            exec::exec_job(id.parse()?, Path::new(runtime), instance)?
        }
        ["_record", id, runtime, state] => {
            exec::record(id.parse()?, Path::new(runtime), Path::new(state))?
        }
        ["status", options @ ..] => {
            let mut options = options.to_vec();
            let live = take_option(&mut options, "--live");
            let (id, all) = match options.as_slice() {
                [] => (None, false),
                ["--all"] => (None, true),
                [id] if decimal(id) => (Some(parse_id(id)?), false),
                _ => return Err("usage: headroom status [--live] [--all | ID]".into()),
            };
            if live {
                status::show_live(&paths, id, all)?;
            } else {
                status::show(&paths, id, all)?;
            }
        }
        ["history", options @ ..] => return history(&paths, options),
        ["profile", options @ ..] => {
            const USAGE: &str = "usage: headroom profile [--json] (JOB_ID | --rule RULE_OR_JOB_ID)";
            let mut options = options.to_vec();
            let json = take_option(&mut options, "--json");
            match options.as_slice() {
                ["-h" | "--help"] => println!("{USAGE}"),
                [id] if decimal(id) => status::show_profile(&paths, parse_id(id)?, json)?,
                ["--rule", rule] if !rule.starts_with('-') => {
                    status::show_rule_profiles(&paths, rule, json)?
                }
                _ => {
                    return Ok(argument_error(
                        "headroom profile",
                        USAGE,
                        "expected a job ID or --rule with a rule or job ID",
                    ));
                }
            }
        }
        ["timeline"] | ["timeline", "--json"] => timeline::show(&paths, args.len() == 2)?,
        [action @ ("cancel" | "wait" | "log"), options @ ..] => {
            return manage(&paths, action, options);
        }
        ["user", ..] => {
            let poke = || {
                let _ = call(&paths, &Request::Poke, Some(Duration::from_millis(250)));
            };
            let status = user_work::submit(&paths.control, &original[1..], || {
                control::activity(&paths.control, control::ActivityKind::Reservation)?;
                poke();
                Ok(())
            })?;
            if args.as_slice() == ["user", "off"] {
                poke();
            }
            return Ok(status);
        }
        ["shims"] => {
            let rules = config::heavy_rules(&paths.config)?;
            let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is not set")?);
            return Ok(config::sync_shims(
                &rules,
                &home.join(".local/bin"),
                &shim_path(),
            )?);
        }
        ["_watch"] => user_work::watch(&paths.control, &paths.config)?,
        ["_watch-cleanup"] => {
            if user_work::requests(&paths.control)?.is_empty() {
                match fs::remove_file(paths.control.join("observed")) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    result => result?,
                }
            }
        }
        ["hold" | "resume"] => {
            control::set_hold(&paths.control, args[0] == "hold")?;
            let _ = call(&paths, &Request::Poke, Some(Duration::from_millis(250)));
        }
        ["foreground", "--", program, rest @ ..] => {
            let mut command = Command::new(program);
            command.args(rest);
            let status = control::foreground(&paths.control, command, || {
                let _ = exec::poke(&paths.socket());
            })?;
            return Ok(status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)));
        }
        ["run", rest @ ..] => return submit(&paths, rest, true),
        ["_shim", name, rest @ ..] => return shim(&paths, name, rest),
        _ => return submit(&paths, &args, false),
    }
    Ok(0)
}

fn shim_path() -> PathBuf {
    env::var_os("HEADROOM_SHIM_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/headroom-shim"))
}

fn take_option(options: &mut Vec<&str>, name: &str) -> bool {
    if let Some(index) = options.iter().position(|option| *option == name) {
        options.remove(index);
        true
    } else {
        false
    }
}

fn decimal(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn parse_id(id: &str) -> Fallible<i64> {
    let parsed: i64 = id.parse().map_err(|_| format!("unknown job {id}"))?;
    if parsed.to_string() != id {
        return Err(format!("unknown job {id}").into());
    }
    Ok(parsed)
}

fn positive(value: &str) -> Fallible<f64> {
    let number: f64 = value
        .parse()
        .map_err(|_| format!("could not convert string to float: {value:?}"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err("expected a positive finite number".into());
    }
    Ok(number)
}

fn manage(paths: &Paths, action: &str, options: &[&str]) -> Fallible<i32> {
    let mut options = options.to_vec();
    let mut timeout = None;
    if action == "wait"
        && let Some(index) = options.iter().position(|option| *option == "--timeout")
    {
        let value = options
            .get(index + 1)
            .ok_or("usage: headroom wait [--timeout SECONDS] ID")?;
        timeout =
            Some(Duration::try_from_secs_f64(positive(value)?)?.max(Duration::from_micros(1)));
        options.drain(index..index + 2);
    }
    let [id] = options.as_slice() else {
        return Err(format!("usage: headroom {action} ID").into());
    };
    if !decimal(id) {
        return Err(format!("usage: headroom {action} ID").into());
    }
    let numeric_id = parse_id(id)?;
    match action {
        "wait" => wait(paths, id, timeout),
        "cancel" => {
            call(paths, &Request::Cancel { id: numeric_id }, None)?;
            Ok(0)
        }
        _ => {
            let db = db::read_only(paths)?;
            let (blocking, log_path): (bool, String) = db
                .query_row(
                    "SELECT blocking,log_path FROM jobs WHERE id=?",
                    [numeric_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| format!("unknown job {id}"))?;
            if blocking {
                println!("Output went to the caller.");
            } else {
                io::copy(&mut fs::File::open(log_path)?, &mut io::stdout().lock())?;
            }
            Ok(0)
        }
    }
}

fn history(paths: &Paths, options: &[&str]) -> Fallible<i32> {
    const USAGE: &str = "usage: headroom history [-h] [--json] [--quiet] [--details]";
    const FLAGS: &[&str] = &["--help", "--json", "--quiet", "--details"];
    let mut unknown = Vec::new();
    let mut quiet = false;
    let mut details = false;
    let mut json = false;
    for option in options {
        match long_option(option, FLAGS) {
            Some("-h" | "--help") => {
                println!(
                    "{USAGE}\n\noptions:\n  -h, --help  show this help message and exit\n  --json\n  --quiet\n  --details"
                );
                return Ok(0);
            }
            Some("--quiet") => quiet = true,
            Some("--details") => details = true,
            Some("--json") => json = true,
            _ => unknown.push(*option),
        }
    }
    if !unknown.is_empty() {
        return Ok(argument_error(
            "headroom history",
            USAGE,
            &format!("unrecognized arguments: {}", unknown.join(" ")),
        ));
    }
    let format = if json {
        HistoryFormat::Json
    } else if details {
        HistoryFormat::Details
    } else {
        HistoryFormat::Table
    };
    status::show_history(paths, format, quiet)?;
    Ok(0)
}

fn long_option<'a>(option: &'a str, names: &[&'a str]) -> Option<&'a str> {
    if option == "-h" || names.contains(&option) {
        return Some(option);
    }
    let mut matches = names
        .iter()
        .copied()
        .filter(|name| option.starts_with("--") && name.starts_with(option));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn argument_error(program: &str, usage: &str, message: &str) -> i32 {
    eprintln!("{usage}\n{program}: error: {message}");
    2
}

fn call(paths: &Paths, request: &Request, timeout: Option<Duration>) -> Fallible<Response> {
    let socket = UnixStream::connect(paths.socket())?;
    proto::check_peer(&socket)?;
    socket.set_read_timeout(timeout)?;
    proto::send(&socket, request, &[])?;
    match proto::receive(&socket)?.0 {
        Response::Error { message } => Err(message.into()),
        response => Ok(response),
    }
}

fn wait(paths: &Paths, id: &str, timeout: Option<Duration>) -> Fallible<i32> {
    let numeric_id = parse_id(id)?;
    match call(paths, &Request::Wait { id: numeric_id }, timeout) {
        Ok(Response::Exit { code }) => Ok(code),
        Ok(_) => Err("unexpected wait response".into()),
        Err(error)
            if timeout.is_some()
                && error.downcast_ref::<io::Error>().is_some_and(|err| {
                    matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    )
                }) =>
        {
            let state: Option<String> = db::read_only(paths)?
                .query_row("SELECT state FROM jobs WHERE id=?", [numeric_id], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(state) = state {
                let state = match state.as_str() {
                    "waiting" | "launching" => "queued",
                    state => state,
                };
                eprintln!("headroom: job {id} still {state}");
            }
            Ok(124)
        }
        Err(error) => Err(error),
    }
}

fn submit(paths: &Paths, args: &[&str], blocking: bool) -> Fallible<i32> {
    let separator = args.iter().position(|arg| *arg == "--").ok_or(HELP)?;
    let argv = &args[separator + 1..];
    let command = argv.first().ok_or(HELP)?;
    let program = if blocking { "headroom run" } else { "headroom" };
    let usage =
        format!("usage: {program} [-h] [--quiet] [--memory MEMORY] [--exclusive NAME] [--env ENV]");
    const FLAGS: &[&str] = &[
        "--help",
        "--quiet",
        "--memory",
        "--exclusive",
        "--env",
        "--pin-cpu",
    ];
    let mut options = args[..separator].iter().copied().peekable();
    let mut quiet = false;
    let mut memory = None;
    let mut pin_cpu = None;
    let mut exclusive = Vec::new();
    let mut unknown = Vec::new();
    let mut names: Vec<String> = config::BASE_ENV.iter().map(|name| (*name).into()).collect();
    while let Some(option) = options.next() {
        let (name, attached) = option
            .split_once('=')
            .map_or((option, None), |(name, value)| (name, Some(value)));
        match long_option(name, FLAGS) {
            Some("-h" | "--help") if attached.is_none() => {
                println!(
                    "{usage}\n\noptions:\n  -h, --help       show this help message and exit\n  --quiet\n  --memory MEMORY\n  --exclusive NAME (repeatable)\n  --env ENV"
                );
                return Ok(0);
            }
            Some("--quiet") if attached.is_none() => quiet = true,
            Some("--quiet" | "--help" | "-h") => {
                let option = if name == "--quiet" {
                    "--quiet"
                } else {
                    "-h/--help"
                };
                return Ok(argument_error(
                    program,
                    &usage,
                    &format!(
                        "argument {option}: ignored explicit argument {:?}",
                        attached.unwrap_or_default()
                    ),
                ));
            }
            Some(flag) => {
                let value = attached.or_else(|| {
                    options.next_if(|next| {
                        !next.starts_with('-') || *next == "-" || next.parse::<f64>().is_ok()
                    })
                });
                let Some(value) = value else {
                    return Ok(argument_error(
                        program,
                        &usage,
                        &format!("argument {flag}: expected one argument"),
                    ));
                };
                match flag {
                    "--memory" => match positive(value) {
                        Ok(number) => memory = Some(number),
                        Err(_) => {
                            return Ok(argument_error(
                                program,
                                &usage,
                                &format!("argument --memory: invalid positive value: {value:?}"),
                            ));
                        }
                    },
                    "--env" => names.push(value.into()),
                    "--exclusive" => {
                        if let Err(error) = config::validate_exclusive_name(value) {
                            return Ok(argument_error(program, &usage, &error.to_string()));
                        }
                        exclusive.push(value.into());
                    }
                    "--pin-cpu" => {
                        pin_cpu = Some(if value == "auto" {
                            u32::MAX
                        } else {
                            value.parse()?
                        })
                    }
                    _ => unreachable!(),
                }
            }
            None => unknown.push(option),
        }
    }
    if !unknown.is_empty() {
        return Ok(argument_error(
            program,
            &usage,
            &format!("unrecognized arguments: {}", unknown.join(" ")),
        ));
    }
    if nested(paths) {
        return Err(Command::new(command).args(&argv[1..]).exec().into());
    }

    let config = load_config(&paths.config)?;
    names.extend(config.forward_env);
    let mut job = submission(
        argv,
        memory.unwrap_or(config.default_job_gib),
        quiet,
        pin_cpu,
        blocking,
        &exclusive,
    )?;
    job.payload.env = config::forwarded(&caller_env(), &names)
        .into_iter()
        .collect();
    submit_job(paths, job)
}

fn caller_env() -> std::collections::HashMap<String, String> {
    env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

fn nested(paths: &Paths) -> bool {
    env::var("HEADROOM_ACTIVE").as_deref() == Ok("1")
        && exec::cgroup().is_ok_and(|group| {
            group
                .components()
                .any(|part| part.as_os_str() == paths.slice.as_str())
        })
}

fn explain_match(paths: &Paths, options: &[&str]) -> Fallible<i32> {
    const USAGE: &str = "usage: headroom match -- COMMAND [ARGS...]";
    let argv = match options {
        ["-h" | "--help"] => {
            println!("{USAGE}");
            return Ok(0);
        }
        ["--", argv @ ..] if !argv.is_empty() => argv,
        _ => {
            return Ok(argument_error(
                "headroom match",
                USAGE,
                "expected -- COMMAND",
            ));
        }
    };
    let rules = config::heavy_rules(&paths.config)?;
    let cwd = env::current_dir().ok();
    match config::classify(argv, &rules, &caller_env(), cwd.as_deref()) {
        config::ShimMatch::Skip(arg) => println!("Skipped by skip list ({arg:?}). Runs directly."),
        config::ShimMatch::Direct => println!("No matching rule. Runs directly."),
        config::ShimMatch::Rule { repo, index, rule } => {
            let cfg = load_config(&paths.config)?;
            let memory = history_model::preview(
                paths,
                &rule.identity(repo),
                rule.memory_gib()?.unwrap_or(cfg.default_job_gib),
                rule.steady_time_fraction
                    .unwrap_or(cfg.steady_time_fraction),
            )?;
            let pin = match rule.pin_cpu {
                None => "none".into(),
                Some(config::PinCpu::Auto) => "auto".into(),
                Some(config::PinCpu::Fixed(cpu)) => u32::try_from(cpu)?.to_string(),
            };
            let source = repo.map_or_else(|| "global".into(), |key| format!("repo {key:?}"));
            println!("Matched {source} rule #{}", index + 1);
            println!("  match = {:?}", rule.patterns);
            if !rule.unless.is_empty() {
                println!("  unless = {:?}", rule.unless);
            }
            if !rule.when_env.is_empty() {
                println!("  when_env = {:?}", rule.when_env);
            }
            if let Some(fraction) = rule.steady_time_fraction {
                println!("  steady_time_fraction = {fraction}");
            }
            if memory.spike_gib > 0. {
                println!(
                    "  memory = {:.2} GiB steady + {:.2} GiB spike",
                    memory.gib, memory.spike_gib
                );
            } else {
                println!("  memory = {} GiB", memory.gib);
            }
            println!(
                "  memory source = {}",
                history_model::memory_source(memory.sample_runs)
            );
            println!("  quiet = {}", rule.quiet);
            println!("  pin_cpu = {pin}");
            if !rule.exclusive.is_empty() {
                let cwd = cwd.ok_or("could not determine working directory")?;
                println!(
                    "  exclusive = {:?}",
                    config::exclusive_resources(&rule.exclusive, &cwd)
                );
            }
        }
    }
    Ok(0)
}

fn rule_memory(paths: &Paths, rule: &config::HeavyRule) -> Fallible<f64> {
    Ok(rule
        .memory_gib()?
        .unwrap_or(load_config(&paths.config)?.default_job_gib))
}

fn shim(paths: &Paths, name: &str, args: &[&str]) -> Fallible<i32> {
    let path = env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
    let shim = shim_path();
    let executable;
    let shim = if shim.exists() {
        shim.as_path()
    } else {
        executable = Executable::current()?;
        executable.path()
    };
    let real = config::real_program(name, &path, shim)?;
    let mut argv: Vec<_> = std::iter::once(name).chain(args.iter().copied()).collect();
    let environment = caller_env();
    let rules = config::heavy_rules(&paths.config)?;
    let config::ShimMatch::Rule { rule, repo, .. } = config::classify(
        &argv,
        &rules,
        &environment,
        env::current_dir().ok().as_deref(),
    ) else {
        return Err(Command::new(real).args(args).exec().into());
    };
    if nested(paths) {
        return Err(Command::new(real).args(args).exec().into());
    }
    argv[0] = real.to_str().ok_or("invalid real program path")?;
    let memory = rule_memory(paths, rule)?;
    let pin_cpu = match rule.pin_cpu {
        None => None,
        Some(config::PinCpu::Auto) => Some(u32::MAX),
        Some(config::PinCpu::Fixed(cpu)) => Some(u32::try_from(cpu)?),
    };
    let mut job = submission(&argv, memory, rule.quiet, pin_cpu, true, &rule.exclusive)?;
    job.rule_id = Some(rule.identity(repo));
    job.steady_time_fraction = rule.steady_time_fraction;
    job.payload.env = environment.into_iter().collect();
    job.payload.raw_env = env::vars_os()
        .filter(|(key, value)| key.to_str().is_none() || value.to_str().is_none())
        .map(|(key, value)| (key.into_vec(), value.into_vec()))
        .collect();
    submit_job(paths, job)
}

fn submission(
    argv: &[&str],
    memory_gib: f64,
    quiet: bool,
    pin_cpu: Option<u32>,
    blocking: bool,
    exclusive: &[String],
) -> Fallible<Submission> {
    let owner = env::var("CODEX_THREAD_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            env::var("CLAUDE_CODE_SESSION_ID")
                .ok()
                .filter(|id| !id.is_empty())
        })
        .unwrap_or_else(|| "local".into());
    let cwd = env::current_dir()?;
    let exclusive = config::exclusive_resources(exclusive, &cwd);
    Ok(Submission {
        payload: Payload {
            argv: argv.iter().map(|arg| (*arg).into()).collect(),
            env: Default::default(),
            raw_env: Vec::new(),
        },
        cwd: cwd
            .into_os_string()
            .into_string()
            .map_err(|_| "invalid working directory")?,
        memory_gib,
        rule_id: None,
        steady_time_fraction: None,
        quiet,
        exclusive,
        pin_cpu,
        label: format!(
            "{owner} {}{}",
            if quiet { "quiet " } else { "" },
            argv.join(" ")
        ),
        blocking,
    })
}

fn submit_job(paths: &Paths, job: Submission) -> Fallible<i32> {
    if job.blocking {
        return blocking(paths, job);
    }
    match call(paths, &Request::Submit { job }, None)? {
        Response::Submitted { id } => {
            println!("{id}");
            Ok(0)
        }
        _ => Err("unexpected submit response".into()),
    }
}

extern "C" fn exit_on_signal(signal: libc::c_int) {
    // SAFETY: _exit is async-signal-safe and closes the caller's connection.
    unsafe { libc::_exit(128 + signal) }
}

fn blocking(paths: &Paths, job: Submission) -> Fallible<i32> {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler has the C signal-handler signature.
        if unsafe { libc::signal(signal, exit_on_signal as *const () as libc::sighandler_t) }
            == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    let stdout = io::stdout();
    let stderr = io::stderr();
    let fds = [stdout.as_fd(), stderr.as_fd()];
    let mut socket = UnixStream::connect(paths.socket())?;
    proto::check_peer(&socket)?;
    proto::send(&socket, &Request::Submit { job }, &fds)?;
    let mut id = None;
    loop {
        match proto::receive::<Response>(&socket) {
            Ok((Response::Submitted { id: job_id }, _)) => id = Some(job_id),
            Ok((Response::Exit { code }, _)) => return Ok(code),
            Ok((Response::Disturbed, _)) => {
                eprintln!("Headroom: foreground activity during timing; sample disturbed.");
            }
            Ok((Response::Message { message }, _)) => eprintln!("headroom: {message}"),
            Ok((Response::Error { message }, _)) => return Err(message.into()),
            Ok(_) => {}
            Err(error) => {
                let Some(id) = id.filter(|_| disconnected(&error)) else {
                    return Err(error.into());
                };
                loop {
                    match UnixStream::connect(paths.socket()).and_then(|next| {
                        proto::check_peer(&next)?;
                        proto::send(&next, &Request::Attach { id }, &fds)?;
                        Ok(next)
                    }) {
                        Ok(next) => {
                            socket = next;
                            break;
                        }
                        Err(error) if disconnected(&error) => {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
    }
}

fn disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NotFound
    )
}

pub(crate) fn load_config(directory: &Path) -> io::Result<config::Config> {
    match config::config(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(config::Config::default()),
        result => result,
    }
}

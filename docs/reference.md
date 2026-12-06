# Headroom reference

## Install

On x86-64 Linux with a Rust toolchain and Cargo, cgroup v2, and a systemd user manager, run `./install.sh`. It builds the release binary, links `hr` and `headroom` into `~/.local/bin`, and enables the user socket and reservation watch path. Keep the checkout in place. The scheduler reloads `~/.config/headroom/config.toml` about once a second. Each job keeps the memory estimate assigned at submission.

Reinstalling restarts the scheduler if it is active. If a rebuild replaces the binary while the scheduler is running, the scheduler keeps using its installed executable path for job helpers and restarts once its active jobs and client requests finish. Running jobs have their own systemd units. After a service restart the scheduler reconnects to those units and reads any results they wrote while it was down.

## Transparent queueing for agents

`~/.config/headroom/heavy.toml` lists the commands that count as heavy on this machine. It is machine-local and outside source control. `./install.sh` seeds it from `heavy.example.toml`, which documents the format. Each entry gives `match`, a list of shell-style globs that must appear in order in the command’s argv. It can also set `memory` (GiB) and `quiet = true`. Set `steady_time_fraction` to a finite number in (0, 1] to override the fraction used to learn steady memory for that rule.

```toml
[[command]]
match = ["uv", "run", "*run_tests.py"]
memory = 6
```

`unless` is an optional list of shell-style globs. If any glob matches any argument after the program name, Headroom tries the next rule.

Use `exclusive = "gpu"` for a machine-wide resource or `exclusive = ["gpu", "worktree"]` for multiple resources. The special name `worktree` serializes jobs in the same Git checkout, including commands launched from its subdirectories. It uses the Git top-level directory at submission, falling back to the current directory outside a checkout. Linked worktrees have separate resource keys. Resource names are case-sensitive. Headroom reserves the `worktree:` prefix for resolved keys.

Shims run commands directly if any argument is exactly `--help`, `-h`, `--version`, `--list`, or `--dry-run`. Set `skip = [...]` at the top of `heavy.toml` to replace the list. Use `skip = []` to disable it. Explicit submissions always use their submission options.

Put repo-specific rules under `[repo."<key>"]`. Use the normalized Git origin URL or the absolute Git common directory as the key. Both `git@github.com:owner/strut.git` and `https://github.com/owner/strut` use `github.com/owner/strut`. Linked worktrees share the same origin and common directory.

```toml
[repo."github.com/owner/strut"]
[[repo."github.com/owner/strut".command]]
match = ["uv", "run", "*ci_benchmark.py"]
unless = ["prepare"]
quiet = true
```

Headroom tries common-directory rules first, then origin rules, then global rules. The first match in each list wins. Outside a recognized repo, only global rules apply.

`hr shims` links `shims/headroom-shim` into `~/.local/bin` for each program named first in a rule, such as `uv`. Run it again after adding a new program name. The POSIX shell shim calls `hr` when `CLAUDECODE`, `CODEX_THREAD_ID`, or `T3CODE_THREAD_ID` is set and the command is outside an active Headroom job. The shim runs the real program directly in your own shells and inside jobs. Agent commands that match no rule also run directly.

Run `hr match -- uv run scripts/ci_benchmark.py` to see how an agent's shim would classify the command in your current directory and environment. It shows the rule source, position (starting at 1), and settings, or the reason the command would run directly.

Each rule starts with its `memory` setting or `default_job_gib`. After three successful runs with RSS samples, Headroom uses the larger of the average mean RSS plus 25% and the 90th percentile of sampled process-tree peaks, with a 128 MiB floor. After three complete, successful, undisturbed resource profiles, Headroom can split that reservation into steady memory and a spike buffer. It finds the highest sampled RSS level each run sustains for at least the fraction of its RSS-covered time set by `steady_time_fraction`, then takes the 90th percentile across runs. The global setting in `config.toml` defaults to `0.10` (10%). A rule can override it in `heavy.toml`. The steady estimate also retains the mean RSS margin and 128 MiB floor. Any excess of the historical peak estimate goes into the spike buffer. For a rule whose median run spends at least 25% of its runtime at or above 75% of its peak, Headroom keeps the full reservation as steady memory.

`hr profile --rule` shows the learned split and whether the rule is a plateau. `hr match` shows the estimate for the next submission. `hr status ID` shows the estimate and sample count recorded when the job was submitted. Learning follows the rule’s scope, `match`, `unless`, and `when_env`. Changes to memory and other scheduling settings reuse the same history. When the scheduler starts, it links finished jobs that have no rule to the rule that matches them now. A job stays unlinked if a `when_env` condition could change its match, because history does not keep the caller environment.

A matching command waits for admission, streams the job’s stdout and stderr, and exits with the job’s code. It gets the caller’s whole environment, so `OMP_NUM_THREADS=1 uv run …` works as it does when run directly. Headroom keeps the environment in a private runtime file until the job starts. If the caller is interrupted, the job is canceled. If the caller disappears, including through SIGKILL, the scheduler cancels the job and records exit 125. Commands that scripts run go through the shim too, so a heavy step inside an agent-written script queues on its own.

Shims catch only programs found through PATH. A venv binary run by absolute path and an unlisted interpreter invocation are not caught. Avoid listing shells or interpreters as the first program: every call to them would pass through the shim. A benchmark is timed in isolation only when its entry sets `quiet = true` or it is submitted with `--quiet`.

Add `when_env` to a rule in `~/.config/headroom/heavy.toml` to require exact values for any caller environment variables. All specified values must match. For example, put a benchmark rule with `when_env = { OMP_NUM_THREADS = "1" }` and `pin_cpu = "auto"` above its general quiet rule. Headroom uses the first matching rule, so the single-thread invocation gets a CPU at launch. Headroom spreads pinned jobs across physical cores first, then uses SMT siblings. When all allowed logical CPUs have pins, the next pinned job waits. An integer requests a specific logical CPU. Unpinned work can still use those CPUs. A script that changes its environment internally uses the rule that matched its outer invocation.

## Using the workstation

Headroom measures outside CPU and RAM use automatically, including commands run directly. Sustained CPU load outside the batch slice reduces both job concurrency and the batch CPU quota. The RAM reserve adapts to recent outside usage. Headroom reserves each running job's remaining steady memory plus a shared buffer for the largest predicted spike among the candidate and running jobs still at or below their steady level. A running job already above that level counts through its actual memory usage. Set `concurrent_spikes` to reserve for more overlapping spikes or set it to `0` to reserve the full estimate for every job. The `REQ` column in `hr status` shows steady memory and any spike as `steady+spike`.

Use `hr user` before starting a game or other demanding task. By default, it reserves half the logical CPUs available to the scheduler and half of physical RAM. New jobs can start within the remaining CPU slots and RAM headroom. Running jobs retain their RAM and share the reduced batch CPU quota. Headroom credits RAM already used outside the batch toward the reservation and keeps the usual desktop reserve on top. `hr status` shows the reserved CPUs and GiB, time remaining, and measured outside load.

A timed reservation ends when an unsmoothed outside CPU sample rises by at least half a CPU above both the tolerance and the starting level, or when outside memory grows by the configured threshold from the starting level. Headroom applies the measured CPU excess immediately, then resumes normal smoothing and adaptive RAM reservation. The duration sets the maximum wait for this hand-off.

| Command | Effect |
|---|---|
| `hr user` | Reserve CPU and RAM for up to 30 minutes. |
| `hr user 1h` | Set a custom maximum duration. Suffixes are `s`, `m`, and `h`. Bare numbers are minutes. |
| `hr user --pid 12345` | Track a running process until it exits. |
| `hr user -- blender scene.blend` | Launch and track this process until it exits. |
| `hr user off` | Release all user reservations early. |
| `hr foreground -- COMMAND` | Hold new queued jobs for the command's lifetime. |

Explicit tracking uses the same initial CPU and RAM budget. For `--pid`, the hand-off occurs when the process uses CPU time, grows its RSS, or already has RSS at or above the memory threshold. With `-- COMMAND`, it occurs when Headroom sees the launched command using resources. After the hand-off, the normal outside-load limits apply and status continues to show the tracked process until it exits. An exit before hand-off releases the initial reservation. Quiet benchmarks wait during the reservation phase. Each request tracks one process including its threads. Headroom checks PID and kernel start time together to handle PID reuse.

For Steam, use `"$HOME/.local/bin/hr" user -- %command%` as a title's launch option. If a launcher hands off and exits, track the PID of the process that stays alive.

## Submit explicitly

```sh
headroom run -- uv run run_tests.py              # blocks, streams output, returns the exit code
headroom -- make build   # prints a job ID and returns
headroom --memory 5 -- make test
headroom --exclusive gpu -- ./gpu-benchmark
headroom --quiet --env OMP_NUM_THREADS -- ./my-benchmark
headroom status
headroom status 7
headroom status --live         # refresh every second; Ctrl-C to exit
headroom log 7
headroom wait 7
headroom wait --timeout 100 7   # exits 124 if the job is still queued or running
headroom status --all          # status alone hides all but the last five finished jobs
headroom cancel 7
```

Set the benchmark's thread count through its own flags or environment. The examples assume the named commands are available in the submitting worktree. Headroom samples all logical CPUs before launch and checks outside CPU usage during execution. Sustained outside load, a foreground task, a manual hold, or a user reservation can disturb a timing. Headroom stops a disturbed attempt and runs the command again from the same queue position after a fresh quiet window. The blocking caller stays connected and receives the final exit code. A progress line marks each discarded attempt in stderr or the detached log, alongside any output the attempt already wrote. A command that fails on its own returns its exit code. If all attempts are disturbed, Headroom returns 75. Subsecond runs have limited CPU accounting resolution. Run repetitions inside a single submission.

Repeat `--exclusive NAME` to request multiple resources. Both `hr match` and `hr status ID` show the resolved keys.

`hr status` shows host RAM used and available, memory allocated in the batch slice against admitted requests, and each executing job’s process-tree RSS against its request. It lists executing jobs first, then jobs waiting for admission, queued jobs, and recent results. Waiting reasons and failure exit codes appear on the job row. Use `hr status ID` for the full command, waiting reason, owner label, worktree, and run time. Status, history, and timeline use color on interactive terminals and honor `NO_COLOR`.

A failed launch appears as `Failed to start` with the scheduler’s error. If the most recent launch failed, the admission header shows the error for up to five minutes or until a later launch succeeds. Use `hr status ID` to read the full error.

Poll status with the returned ID across command timeouts. `wait` returns the job’s exit code. Detached job logs combine stdout and stderr. Explicitly submitted commands receive argv, cwd, and a basic environment that includes `HOME`, `PATH`, `LANG`, `LC_*`, the virtualenv and conda prefixes, `PYTHONPATH`, and `LD_LIBRARY_PATH`. They also get the names listed in `forward_env` in `config.toml`, where a trailing `*` matches a prefix, and any `--env NAME` given on submission. Name the variables a benchmark depends on, or set them inside the command with `env NAME=value`. Nested `headroom -- …` runs inline with the outer budget and timing policy. Keep all workload children in the foreground. Canceling a queued job prevents launch. Canceling an active job stops its systemd service and its processes.

## Workstation policy

- `headroom foreground -- COMMAND …` starts any user-selected command immediately and holds queued work until that command exits. For example, `headroom foreground -- blender scene.blend` reserves the workstation while Blender is open. Wrap the process that stays alive for the task. Multiple foreground tasks may overlap. Queued work can resume once all of them exit.
- `headroom hold` and `headroom resume` toggle a separate manual hold. A foreground task or manual hold delays even previously queued jobs and requeues a running quiet job. Ordinary running jobs continue and retain their RAM until they exit or are canceled.
- The scheduler defaults to one concurrent job per logical CPU in its affinity mask. Set `max_parallel` in your local config to use an explicit cap. Sustained outside CPU use can lower the limit further, down to one job. Before each launch, the scheduler checks host MemAvailable, ancestor cgroup headroom, host memory pressure, and the estimated memory that admitted jobs have yet to allocate. The example config starts with a 4 GiB job estimate. The batch slice defaults to 95% of physical RAM. Set a machine-specific ceiling with `systemctl --user edit background-headroom.slice` by adding `MemoryMax=` under `[Slice]`. Unexpected allocations can still cause a kill.
- Jobs acquire all requested exclusive resources at admission and hold them while they run, including across scheduler restarts. A requeued quiet job releases its exclusive resources and CPU pin until readmission. Jobs requesting the same resource start in submission order. A job waiting on an exclusive resource lets later jobs with independent requests pass. Status identifies the resource and the job holding it or queued ahead for it.
- Once its exclusive resources are available, a quiet job waits for running jobs to finish. Later jobs wait behind it from that point until it finishes, so it gets the machine to itself.
- While a quiet job waits for running jobs, a later job may start ahead of it when history predicts it will finish first. Headroom predicts each run with the 90th percentile runtime of the rule's successful runs, once the rule has three of them. The quiet job's start is the latest predicted end among running jobs. A later job starts early only if 1.25 times its prediction plus 5 seconds fits before that. Jobs without history never start early, and every running job needs a prediction. If an early job runs past its prediction, no more jobs start early until the quiet job has started.
- Status displays each job’s reason. Cancel a waiting quiet job to let later work pass. The scheduler owns detached submissions after accepting them, so they survive the agent or terminal exiting. A manual hold persists until resumed or the user runtime directory is cleared.

### Automatic CPU and RAM limits

The scheduler samples host CPU activity and subtracts CPU time charged to the batch slice over the same interval. It smooths the result and subtracts sustained use above the tolerance from the CPUs available to the batch. The admission limit rounds down to whole jobs. Brief bursts leave capacity alone. The quota adjusts as smoothed load changes and returns to its configured value when outside load drops.

Outside RAM use is host used memory minus the batch slice's non-file memory. Admission keeps the larger of the reserve floor or the gap between the recent outside usage peak and current outside usage. The lookback defaults to 300 seconds. Set `outside_memory_window_seconds` to shorten or extend it, or set it to `0` to use the reserve floor alone. Host MemAvailable already reflects current outside use.

| `config.toml` key | Default | Effect |
|---|---|---|
| `outside_cpu_tolerance` | 1.5 | Logical CPUs of outside load to tolerate. |
| `outside_cpu_window_seconds` | 20 | Time constant for the outside CPU moving average. |
| `desktop_reserve_floor_gib` | 1 | Minimum GiB to keep available for outside work. An existing `desktop_reserve_gib` supplies the floor when the new key is absent. |
| `outside_memory_window_seconds` | 300 | Lookback for the outside memory peak in seconds. Accepts finite, nonnegative values. Set to `0` to disable the peak adjustment. |
| `user_reserve_cpu_fraction` | 0.5 | Fraction of the scheduler's logical CPUs reserved before hand-off, from 0 to 1. Admission rounds the remaining CPU slots down. |
| `user_reserve_memory_fraction` | 0.5 | Fraction of physical RAM reserved before hand-off, from 0 to 1. |
| `user_handoff_memory_gib` | 1 | Outside RAM growth in GiB that ends a timed reservation. Also the RSS threshold for an already resident tracked PID. |
| `quiet_max_attempts` | 5 | Maximum number of attempts per quiet job, including the initial run. |
| `suggest_min_cpus` | 0.75 | Logical CPUs a process must sustain for CPU-based detection. |
| `suggest_min_rss_gib` | 1 | Resident GiB a process must sustain for RSS-based detection. |
| `suggest_min_seconds` | 10 | Continuous time above either detection threshold. |

## Operations

### Finding heavy commands that ran directly

Run `hr suggest` for `heavy.toml` entries based on agent commands observed outside the queue. `hr suggest --json` includes the last example's argv and working directory, the process count, and the largest observed peak RSS, CPU time, and duration. The detector scans about every five seconds. It looks for the same agent environment markers as the shims and skips Headroom jobs and known agent executables. One PID and kernel start time count once per boot, including across scheduler restarts. Short processes can finish between scans.

Suggestions group by program basename and arguments, then by Git origin or common directory, falling back to the working directory outside Git. Repo suggestions include their scope. Suggested memory rounds the largest observed process RSS peak up to the next quarter GiB. The current `heavy.toml` classifier filters covered commands and skip arguments. For `when_env`, Headroom saves matches to conditions in the rules at observation time. Paste selected entries into the machine-local rules. A command invoked by absolute path can be detected, and its suggested rule applies to invocations that go through the PATH shim.

### Reviewing queue utilization

Run `hr history` to see completed commands, discarded quiet attempts, and pre-launch cancellations with their queue wait, runtime, exit code, and CPU use. `hr history --json` exports the same runs with full precision and additional fields. Attempts share a job ID and have their own attempt numbers. Only clean, successful attempts contribute to per-rule estimates. Records in `~/.local/state/headroom/scheduler.sqlite3` include command arguments and omit environment variables and command output.

- In `hr history --details`, **OPEN%** measures host-wide busy CPU during the first interval after launch. **HOST%** covers the full run. **UNDER50%** is the percentage of sampled runtime spent in intervals averaging below 50% host CPU. Intervals are about one second for ordinary commands and two seconds for quiet commands, with a final partial interval. Short runs have limited counter resolution.
- **BACKLOG/LOW%** answers “when host CPU was below 50%, how often was another Headroom job waiting?” A value of 80 means another job was waiting at the start of intervals covering 80% of observed low-CPU time. Zero means the sampled queue was empty during that time. A dash means there were no low-CPU intervals with known queue state, or the record predates queue sampling. Jobs can arrive or leave between samples.
- JSON breaks the overlap into seconds with a job queued behind the configured concurrency cap and seconds with a job waiting on another admission rule, such as sustained outside CPU load. These can overlap. Compare `low_with_backlog_seconds` with `low_queue_known_seconds` and `low_host_seconds` for magnitude and coverage. Memory reservations, manual holds, and quiet isolation can prevent safe concurrency even when there is a backlog.
- Use `hr history --quiet` to review exclusive runs. **JOB%** is the command's average share of all host logical CPUs, so a parallel benchmark expected to fill the machine should approach 100%. A serial or I/O-bound benchmark can legitimately be lower. Quiet mode protects the measurement from competition regardless of thread count. Waiting work during a quiet run is intentional.

- **AVG GiB** is the arithmetic mean of periodic resident-memory samples for the running command and its descendants. Use it to size the command’s admission estimate. JSON includes `mean_rss_bytes` and `rss_samples`. Older records and jobs that finish before the first sample show a dash.
- **PEAK GiB** shows the peak memory charged to the job’s cgroup, including charges such as file cache, alongside its requested **REQ GiB**. JSON exposes `peak_rss_bytes` and the separate `sampled_tree_peak_rss_bytes`, the largest sampled sum of RSS for the command and its live descendants. RSS samples can miss brief peaks and can count shared pages more than once.
- **JOB CPUs** is the job cgroup’s total CPU seconds divided by wall seconds. A value of 2 means two logical CPUs busy on average. Accounting includes descendants. Host percentages include other jobs, so overlapping rows can describe the same host activity.
- JSON includes total job CPU seconds, time between queuing the attempt and launch, the last blocking reason, and host utilization before launch if the job waited.
- `cpu_max_at_start` is the batch slice's Linux CPU quota and period in microseconds. For example, `200000 100000` allows two CPUs across the service, and `max 100000` means no quota at that level. A positive `service_throttled_periods` alongside high **UNDER50%** identifies runs worth examining. The counter covers every concurrent job in the slice. Low host utilization alone can also reflect serial work or time spent waiting for I/O.

### Resource profiles

Run `hr profile JOB_ID` to see the latest finished attempt’s runtime, sampled mean and peak process-tree RSS, mean CPU use in logical CPUs, and a table of RSS and CPU over elapsed time. `hr profile --rule JOB_ID` shows recent attempts for that job’s rule, including each peak’s position as a percentage of runtime. You can also pass a rule ID to `--rule`. Add `--json` for the underlying buckets or the rule summary.

The daemon samples about once per second. Attempts keep up to 1800 buckets (full one-second detail for about 30 minutes), merging adjacent intervals by preserving their highest RSS and averaging CPU over the time covered by readings. The peak timestamp comes from the original sample. The reported time at or above 90% and 75% of peak RSS is based on sampled intervals, with percentages relative to total runtime. Merged buckets count all their sampled time when their maximum reaches the threshold, so the reported duration is an upper bound for the sampled intervals. The final interval can have CPU data only.

Profiles are marked partial when the daemon misses readings, for example during a restart, or when a job finishes before its first RSS sample. The database retains the newest 20 finished attempts per rule and 200 without a rule. Older history entries and jobs canceled before launch may have no profile.

### Understanding scheduler decisions

Run `hr timeline` for wall-clock seconds with host CPU below 50%, all job slots occupied, and queued work. The summary shows how long an extra job was eligible, time blocked by each reason, and time with unknown eligibility. The scheduler samples about every two seconds while the queue or batch is active, including waits with zero commands executing. Overlapping jobs share one interval. A passing check estimates an opportunity to dispatch another job at the start of that interval. It cannot predict throughput or subsequent memory demand.

`hr timeline --json` exports the interval start, duration, average host CPU, slot limit and occupancy, executing job tokens, queue depth, and the next queued job’s ID, token, memory request, and quiet flag. Each attempt has its own token for joining to `hr history --json`. The sampler takes the next waiting job in submission order and checks holds, exclusive resources, quiet ordering, reservations, memory limits, and the automatic CPU limit. Resource waits use `exclusive` in `reason_category` and history’s `wait_seconds_by_reason`. The samples live in `~/.local/state/headroom/scheduler.sqlite3`. Idle time and scheduler downtime produce no samples.

`hr history --details` shows seconds spent on each admission barrier and the largest observed GiB shortfall for each memory limit. Jobs canceled before launch retain their wait history, including jobs whose blocking client disappears. Canceled records use the cancellation time for display and have a null start time in JSON.

`hr history --quiet --details` also shows the inherited CPU affinity count and affinity counts observed on the direct child, alongside job CPU use. Descendants may set their own narrower affinity. Quiet diagnostics record mean outside CPU use, the peak for qualifying intervals, seconds over the configured threshold, and which foreground, hold or reservation activity occurred. Short runs may finish before the first child-affinity or qualifying outside-CPU sample.

Use `systemctl --user status headroom.service headroom.socket` for scheduler health. State and detached job logs are under `~/.local/state/headroom`. To disable automatic startup after jobs finish, run `systemctl --user disable --now headroom.socket headroom-watch.path`.

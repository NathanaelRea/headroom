# Headroom reference

## Install

On x86-64 Linux with Python 3.11+, cgroup v2, and a systemd user manager, run `./install`. It verifies and installs the pinned Pueue binaries under `~/.local/lib/headroom/bin`, links `~/.local/bin/headroom`, and enables the user service. Keep the checkout in place. User configuration is in `~/.config/headroom/config.toml`; workers read it when they get a slot and refresh the desktop reserve on each admission retry (about once a second). Each job keeps the memory estimate assigned at submission. Change the service ceiling with a systemd user drop-in. Restarting the service interrupts active work. The interrupted job keeps a terminal record, and queued jobs resume automatically.

## Transparent queueing for agents

`~/.config/headroom/heavy.toml` lists the commands that count as heavy on this machine. It is machine-local and not in source control. `./install` seeds it from `heavy.example.toml`, which documents the format. Each entry gives `match`, a list of shell-style globs that must appear in order in the command's argv. It can also set `memory` (GiB) and `quiet = true`.

```toml
[[command]]
match = ["uv", "run", "*run_tests.py"]
memory = 6
```

`headroom shims` links `shims/headroom-shim` into `~/.local/bin` for each program named first in the list, such as `uv`. Run it again after adding a new program name. The shim is POSIX `sh`. It goes to Python only when `CLAUDECODE`, `CODEX_THREAD_ID` or `T3CODE_THREAD_ID` is set and it is not already inside a job. Your own shells always run the real program directly, and agents' unlisted commands do too.

A matching command becomes `headroom run`. It waits for admission, streams the job's combined stdout and stderr, and exits with the job's code. To the agent it looks like the command itself. It gets the caller's whole environment, so `OMP_NUM_THREADS=1 uv run …` means what it means when run directly. Headroom keeps that copy in its private runtime directory until the job starts; Pueue's stored copy stays limited to the names below. If the caller is interrupted, the job is cancelled. If the caller disappears, including through SIGKILL, the worker skips or stops the job within a second and records exit 125. Commands that scripts run go through the shim too, so a heavy step inside an agent-written script queues on its own.

Shims catch only programs found through PATH. A venv binary run by absolute path and an unlisted interpreter invocation are not caught. Avoid listing shells or interpreters as the first program: every call to them would pass through the shim. A benchmark is timed in isolation only when its entry sets `quiet = true` or it is submitted with `--quiet`.

Add `when_env` to a rule in `~/.config/headroom/heavy.toml` to require exact values for any caller environment variables. All specified values must match. For example, put a benchmark rule with `when_env = { OMP_NUM_THREADS = "1" }` and `pin_cpu = "auto"` above its general quiet rule. Headroom uses the first matching rule, so the single-thread invocation gets a CPU at launch. Headroom spreads pinned jobs across physical cores first, then uses SMT siblings. When all allowed logical CPUs have pins, the next pinned job waits. An integer requests a specific logical CPU. Unpinned work can still use those CPUs. A script that changes its environment internally uses the rule that matched its outer invocation.

## Using the workstation

Type `hr user` before launching an application or while it is busy. Headroom initially leaves half the machine's logical CPU capacity and a quarter of the currently available RAM for foreground work. Ordinary builds can still run if they fit. It samples processes owned by your user every two seconds for up to ten minutes, excluding Headroom and the T3 Code agent host’s cgroups. A process qualifies by consuming at least 75% of one logical CPU over a sample or growing its resident memory by 256 MiB. If several qualify, CPU use wins, followed by memory growth.

Once it finds a match, discovery ends for that request. `hr status` shows the selected name, PID, CPU use and resident memory. The worker adjusts the batch CPU quota from observed CPU time. A Linux pidfd wakes the watcher on process exit, and Headroom releases the reservation. A search that finds no match expires.

Available RAM already accounts for the application's current resident pages, so admission reserves only memory it may take back: the gap between its current resident memory and the higher of its five-minute peak and the request's initial budget, or its growth since the last sample if that is larger. This sits on top of the usual desktop margin.

| Command | Effect |
|---|---|
| `hr user` | Discover busy processes for ten minutes. |
| `hr user 30s` | Set the discovery window for this request. |
| `hr user --pid 12345` | Track an already running process directly, including an idle one. |
| `hr user -- blender scene.blend` | Launch and track this process until it exits. |
| `hr user off` | Release all user reservations early. |
| `hr foreground -- COMMAND` | Hold new queued jobs completely for the command's lifetime. |

CPU use is measured in logical CPU-equivalents. Quotas apply to the entire Headroom service, including already running jobs. Quiet benchmarks wait for active reservations. Each request tracks one process including its threads. Multiple requests for the same process share its usage measurement. A large idle process may show little activity during discovery. Use `--pid` or launch through `hr user --` when you know the target.

For Steam, use `"$HOME/.local/bin/hr" user -- %command%` as a title's launch option. Track a process that stays alive for the activity. If a launcher immediately hands off and exits, use discovery or the actual process PID. Process tracking checks PID and kernel start time together to handle PID reuse.

## Submit explicitly

```sh
headroom run -- uv run run_tests.py              # blocks, streams output, returns the exit code
headroom -- make build   # prints a job ID and returns
headroom --memory 5 -- make test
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

Set the benchmark's thread count through its own flags or environment. The examples assume the named commands are available in the submitting worktree. For timed commands Headroom samples all logical CPUs before launch and checks outside CPU usage during execution. Both thresholds and the quiet window are configurable. Starting a foreground task or setting a manual hold also invalidates an in-flight timing. A disturbed, otherwise successful sample exits 75; check the log before comparing results. Subsecond runs have limited CPU accounting resolution. Run repetitions inside a single submission.

`hr status` shows host RAM used and available, memory allocated in the Headroom service against admitted requests, and each executing worker's process-tree RSS against its request. It lists executing jobs first, then workers waiting for admission, queued jobs, and recent results. Waiting reasons and failure exit codes appear on the job row. Use `hr status ID` for the full command, waiting reason, owner label, worktree and slot time. Status, history and timeline use color on interactive terminals and honor `NO_COLOR`.

Poll status with the returned ID across command timeouts. `wait` returns the job's exit code. Logs combine stdout and stderr. Explicitly submitted commands receive argv, cwd and a basic environment: HOME, PATH, LANG, `LC_*`, the virtualenv and conda prefixes, PYTHONPATH and LD_LIBRARY_PATH. They also get the names listed in `forward_env` in `config.toml`, where a trailing `*` matches a prefix, and any `--env NAME` given on submission. A variable outside that set is dropped without notice, so name the ones a benchmark depends on, or set them inside the command with `env NAME=value`. Pueue stores task arguments and environment on disk in private user state. Nested `headroom -- …` runs inline with the outer budget and timing policy. Keep all workload children in the foreground. A canceled queued task is removed. Canceling an active task uses Pueue's process-group kill.

## Workstation policy

- `headroom foreground -- COMMAND …` starts any user-selected command immediately and holds queued work until that command exits. For example, `headroom foreground -- blender scene.blend` reserves the workstation while Blender is open. Wrap the process that stays alive for the task. Multiple foreground tasks may overlap. Queued work can resume once all of them exit.
- `headroom hold` and `headroom resume` toggle a separate manual hold. A foreground task or manual hold delays even previously queued jobs. An already admitted job continues and retains its RAM. To release that RAM, cancel the active job.
- The service defaults to one Pueue slot per logical CPU in its affinity mask. Set `max_parallel` in your local config to use a fixed slot count. Each one checks host MemAvailable, ancestor cgroup headroom, and host memory pressure before launch. Admission is serialized and recorded in a ledger under the runtime directory. Each check also counts the part of admitted jobs' estimates they have not allocated yet. The example config starts with a 4 GiB job estimate and a 2 GiB desktop reserve. The service defaults to 95% of physical RAM. Set a machine-specific ceiling with `systemctl --user edit headroom.service` by adding `MemoryMax=` with your chosen limit under `[Service]`. The service ceiling covers Pueue and all its jobs together. Unexpected allocations can still cause a kill.
- A quiet job waits for running jobs to finish. While it waits or runs, later jobs wait behind it, so it gets the machine to itself. Status displays each job's reason. Cancel a waiting quiet job to let later work pass. Job ownership transfers to Pueue at submission, so agent or terminal death does not discard work. A manual hold persists until resumed or the user runtime directory is cleared.

## Operations

### Reviewing queue utilization

Run `hr history` to see completed commands and pre-launch cancellations with their queue wait, runtime, exit code and CPU use. `hr history --json` exports the same runs with full precision and additional fields. Each worker saves one private JSON file under `~/.local/state/headroom/history/` when it finishes. Records include command arguments and omit environment variables and command output. They survive Pueue cleanup and accumulate until you remove them. Abrupt worker termination can leave gaps, including direct Pueue removals outside Headroom.

- In `hr history --details`, **OPEN%** measures host-wide busy CPU during the first interval after launch. **HOST%** covers the full run. **UNDER50%** is the percentage of sampled runtime spent in intervals averaging below 50% host CPU. Intervals are about one second for ordinary commands and two seconds for quiet commands, with a final partial interval. Short runs have limited counter resolution.
- **BACKLOG/LOW%** answers “when host CPU was below 50%, how often was another Headroom job waiting?” A value of 80 means another job was waiting at the start of intervals covering 80% of observed low-CPU time. Zero means the sampled queue was empty during that time. A dash means there were no low-CPU intervals with known queue state, or the record predates queue sampling. Jobs can arrive or leave between samples.
- JSON breaks the overlap into seconds with another job queued in Pueue and seconds with another worker waiting for admission. These can overlap. Compare `low_with_backlog_seconds` with `low_queue_known_seconds` and `low_host_seconds` for magnitude and coverage. The counts exclude paused, stashed and finished tasks. A backlog indicates demand. Memory reservations, manual holds and quiet isolation can still prevent safe concurrency.
- Use `hr history --quiet` to review exclusive runs. **JOB%** is the command's average share of all host logical CPUs, so a parallel benchmark expected to fill the machine should approach 100%. A serial or I/O-bound benchmark can legitimately be lower. Quiet mode protects the measurement from competition regardless of thread count. Waiting work during a quiet run is intentional.

- **AVG GiB** is the arithmetic mean of periodic resident-memory samples for the running command and its descendants. Use it to size the command’s admission estimate. JSON includes `mean_rss_bytes` and `rss_samples`. Older records and jobs that finish before the first sample show a dash.
- **PEAK GiB** estimates the command's peak resident memory, alongside its requested **REQ GiB**. It takes the larger of the Linux high-water mark for any individual waited-for process and the largest sampled sum of RSS for the command and its live descendants in the service cgroup. The individual high-water mark catches short-lived processes. Concurrent peaks between samples can be missed, shared pages can be counted more than once, and cgroup charges such as unmapped file cache are outside RSS. JSON exposes `peak_rss_bytes`, `max_process_rss_bytes` and `sampled_tree_peak_rss_bytes`. Older records show a dash.
- **JOB CPUs** is the command's user plus system CPU seconds divided by wall seconds. A value of 2 means two logical CPUs busy on average. Accounting includes descendants whose usage propagates through child waits. Host percentages include other jobs. Overlapping rows can describe the same host activity.
- JSON includes total job CPU seconds, the worker's admission wait, its last blocking reason and host utilization during the last admission retry interval if it waited. Total queue wait includes time before a worker got a Pueue slot. Older submissions lack a submission timestamp.
- `cpu_max_at_start` is the service's Linux CPU quota and period in microseconds. For example, `200000 100000` allows two CPUs across the service, and `max 100000` means no quota at that level. A positive `service_throttled_periods` alongside high **UNDER50%** identifies runs worth examining. The counter covers every concurrent job in the service. Low host utilization alone can also reflect serial work or time spent waiting for I/O.

### Understanding scheduler decisions

Run `hr timeline` for wall-clock seconds with host CPU below 50%, full worker slots, and queued work. The summary shows how long an extra job was eligible, time blocked by each reason, and time with unknown eligibility. A single sampler records the default group every two seconds while work is active, including waits with zero commands executing. Overlapping jobs share one interval. A passing check estimates an opportunity to dispatch another job at the start of that interval. It cannot predict throughput or subsequent memory demand.

`hr timeline --json` exports the interval start, duration, average host CPU, slot limit and occupancy, executing worker tokens, queue depth, and the next queued job's ID, token, memory request and quiet flag. Tokens join to `hr history --json`. The sampler considers priority then task ID and checks the current holds, quiet ordering, reservations and memory limits. A newly dispatched quiet job needs its own quiet window. Worker transitions, unrecognized requests and unverified dependencies have unknown eligibility. The private SQLite database is under `~/.local/state/headroom/scheduler.sqlite3`. Idle time and service downtime produce no samples. Inspect `systemctl --user status headroom-timeline.service` for sampler health.

`hr history --details` shows seconds spent on each admission barrier, time before worker registration, and the largest observed GiB shortfall for each memory limit. Jobs removed through `hr cancel` before launch and workers that abandon admission when their blocking client disappears retain their wait history. Canceled records use the cancellation time for display and have a null start time in JSON.

`hr history --quiet --details` also shows the inherited CPU affinity count and affinity counts observed on the direct child, alongside job CPU use. Descendants may set their own narrower affinity. Quiet diagnostics record mean outside CPU use, the peak for qualifying intervals, seconds over the configured threshold, and which foreground, hold or reservation activity occurred. Short runs may finish before the first child-affinity or qualifying outside-CPU sample. A successful command with a disturbed timing still exits 75.

Use `systemctl --user status headroom.service` for service health. State and job logs are under `~/.local/state/headroom`. The private client is `~/.local/lib/headroom/bin/pueue -c ~/.config/headroom/pueue.yml`. Its `clean` command prunes completed history and logs. Keep the single default group. The service sets its slot count at startup. Change it live with `pueue parallel N`. To disable after jobs finish, run `systemctl --user disable --now headroom-watch.path headroom.service`.

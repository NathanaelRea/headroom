# Headroom

A workstation queue for builds, tests, solver runs, and timed benchmarks. Agents don't need to know about it. Listed heavy commands in their shells queue transparently and behave like slower direct runs. A private Pueue service runs up to four jobs at once in systemd's background slice. Memory admission still applies to each job, and timed benchmarks run alone.

## Install

On x86-64 Linux with Python 3.11+, cgroup v2, and a systemd user manager, run `./install`. It verifies and installs the pinned Pueue binaries under `~/.local/lib/headroom/bin`, links `~/.local/bin/headroom`, and enables the user service. Keep the checkout in place. User configuration is in `~/.config/headroom/config.toml`; jobs read it when they reach the front. Change the service ceiling with a systemd user drop-in. Restarting the service interrupts active work. The interrupted job keeps a terminal record, and queued jobs resume automatically.

## Transparent queueing for agents

`~/.config/headroom/heavy.toml` lists the commands that count as heavy on this machine. It is machine-local and not in source control. `./install` seeds it from `heavy.example.toml`, which documents the format. Each entry gives `match`, a list of shell-style globs that must appear in order in the command's argv. It can also set `memory` (GiB) and `quiet = true`.

```toml
[[command]]
match = ["uv", "run", "*run_tests.py"]
memory = 6
```

`headroom shims` links `shims/headroom-shim` into `~/.local/bin` for each program named first in the list, such as `uv` and `mojo`. Run it again after adding a new program name. The shim is POSIX `sh`. It goes to Python only when `CLAUDECODE`, `CODEX_THREAD_ID` or `T3CODE_THREAD_ID` is set and it is not already inside a job. Your own shells always run the real program directly, and agents' unlisted commands do too.

A matching command becomes `headroom run`. It waits for admission, streams the job's combined stdout and stderr, and exits with the job's code. To the agent it looks like the command itself. It gets the caller's whole environment, so `STRUT_THREADS=1 uv run …` means what it means when run directly. Headroom keeps that copy in its private runtime directory until the job starts; Pueue's stored copy stays limited to the names below. If the caller is interrupted, the job is cancelled. If the caller disappears, including through SIGKILL, the worker skips or stops the job within a second and records exit 125. Commands that scripts run go through the shim too, so a heavy step inside an agent-written script queues on its own.

Shims catch only programs found through PATH. A venv binary run by absolute path and an unlisted interpreter invocation are not caught. Avoid listing shells or interpreters as the first program: every call to them would pass through the shim. A benchmark is timed in isolation only when its entry sets `quiet = true` or it is submitted with `--quiet`.

## Using the workstation

Type `hr user` before launching an application or while it is busy. Headroom initially leaves half the machine's logical CPU capacity and a quarter of the currently available RAM for foreground work. Ordinary builds can still run if they fit. It samples processes owned by your user every two seconds for up to ten minutes, excluding T3 and Headroom cgroups. A process qualifies by consuming at least 75% of one logical CPU over a sample or growing its resident memory by 256 MiB. If several qualify, CPU use wins, followed by memory growth.

Once it finds a match, discovery ends for that request. `hr status` shows the selected name, PID, CPU use and resident memory. The worker adjusts the batch CPU quota from observed CPU time. Available RAM already accounts for the application's resident pages, so admission reserves only its recent memory growth plus the usual desktop margin. A Linux pidfd wakes the watcher on process exit, and Headroom releases the reservation. A search that finds no match expires.

| Command | Effect |
|---|---|
| `hr user` | Discover busy processes for ten minutes. |
| `hr user 30s` | Set the discovery window for this request. |
| `hr user --pid 12345` | Track an already running process directly, including an idle one. |
| `hr user -- blender scene.blend` | Launch and track this process until it exits. |
| `hr user off` | Release all user reservations early. |
| `hr foreground -- COMMAND` | Hold new queued jobs completely for the command's lifetime. |

CPU use is measured in logical CPU-equivalents. Quotas apply to the entire Headroom service, including already running jobs. Quiet benchmarks wait for active reservations. Each request tracks one process including its threads. Multiple requests for the same process share its usage measurement. A large idle process may show little activity during discovery. Use `--pid` or launch through `hr user --` when you know the target.

For Steam, use `/home/nathan/.local/bin/hr user -- %command%` as a title's launch option. Track a process that stays alive for the activity. If a launcher immediately hands off and exits, use discovery or the actual process PID. Process tracking checks PID and kernel start time together to handle PID reuse.

## Submit explicitly

```sh
headroom run -- uv run run_tests.py              # blocks, streams output, returns the exit code
headroom -- python3 scripts/build_mojo_solver.py   # prints a job ID and returns
headroom --memory 5 -- python3 scripts/run_strut_case.py CASE
headroom --quiet --env OMP_NUM_THREADS -- ./my-benchmark
headroom status
headroom status 7
headroom log 7
headroom wait 7
headroom wait --timeout 100 7   # exits 124 if the job is still queued or running
headroom status --all          # status alone hides all but the last five finished jobs
headroom cancel 7
```

Set the benchmark's thread count through its own flags or environment. The examples assume the named commands are available in the submitting worktree. For timed commands Headroom samples all logical CPUs before launch and checks outside CPU usage during execution. Both thresholds and the quiet window are configurable. Starting a foreground task or setting a manual hold also invalidates an in-flight timing. A disturbed, otherwise successful sample exits 75; check the log before comparing results. Subsecond runs have limited CPU accounting resolution. Run repetitions inside a single submission.

Poll status with the returned ID across command timeouts. `wait` returns the job's exit code. Logs combine stdout and stderr. Explicitly submitted commands receive argv, cwd and a basic environment: HOME, PATH, LANG, `LC_*`, the virtualenv and conda prefixes, PYTHONPATH and LD_LIBRARY_PATH. They also get the names listed in `forward_env` in `config.toml`, where a trailing `*` matches a prefix, and any `--env NAME` given on submission. A variable outside that set is dropped without notice, so name the ones a benchmark depends on, or set them inside the command with `env NAME=value`. Pueue stores task arguments and environment on disk in private user state. Nested `headroom -- …` runs inline with the outer budget and timing policy. Keep all workload children in the foreground. A canceled queued task is removed. Canceling an active task uses Pueue's process-group kill.

## Workstation policy

- `headroom foreground -- COMMAND …` starts any user-selected command immediately and holds queued work until that command exits. For example, `headroom foreground -- blender scene.blend` reserves the workstation while Blender is open. Wrap the process that stays alive for the task. Multiple foreground tasks may overlap. Queued work can resume once all of them exit.
- `headroom hold` and `headroom resume` toggle a separate manual hold. A foreground task or manual hold delays even previously queued jobs. An already admitted job continues and retains its RAM. To release that RAM, cancel the active job.
- Up to `max_parallel` jobs (4) hold Pueue slots. Each one checks host MemAvailable, ancestor cgroup headroom, and host memory pressure before launch. Admission is serialized and recorded in a ledger under the runtime directory. Each check also counts the part of admitted jobs' estimates they have not allocated yet. The 4 GiB default estimate, 6 GiB desktop reserve, and 16 GiB service ceiling are initial values. The service ceiling covers Pueue and all its jobs together. Unexpected allocations can still cause a kill. Leave existing T3 limits in place.
- A quiet job waits for running jobs to finish. While it waits or runs, later jobs wait behind it, so it gets the machine to itself. Status displays each job's reason. Cancel a waiting quiet job to let later work pass. Job ownership transfers to Pueue at submission, so agent or terminal death does not discard work. A manual hold persists until resumed or the user runtime directory is cleared.

## Operations

Use `systemctl --user status headroom.service` for service health. State and job logs are under `~/.local/state/headroom`. The private client is `~/.local/lib/headroom/bin/pueue -c ~/.config/headroom/pueue.yml`. Its `clean` command prunes completed history and logs. Keep the single default group. The service sets its parallelism from `max_parallel` at startup. Change it live with `pueue parallel N`. To disable after jobs finish, run `systemctl --user disable --now headroom-watch.path headroom.service`.

# Scheduler redesign: replace Pueue with a Headroom daemon on systemd

Status: in progress. `docs/reference.md` still describes the shipped Pueue backend. The Python
`headroom` script, `user_work.py` and `test_headroom.py` are the behavior reference until cutover.

## Why

Headroom admits jobs *after* Pueue dispatches them. Each dispatched job starts a Python worker that holds a Pueue slot while it waits for memory. Each blocking `hr run` also keeps a Python client and a `pueue wait` subprocess alive. Measured on this workstation (30 GiB RAM), one blocking job costs about 45 MiB of proportional memory: about 14 MiB for the client, 13 MiB for `pueue wait` and 19 MiB for the worker. Nine blocking jobs cost about 400 MiB, which is about 7% of the RAM that was available at the time.

Pueue's queue model does not fit, because admission has to happen before dispatch. The systemd user manager already provides process supervision, logs, exit status and surviving a daemon restart, through cgroups. Headroom becomes a queue and an admission engine, and systemd runs the jobs.

## Target architecture

```
hr (client) ──unix socket──▶ headroomd (one per user, headroom.service)
                               │  SQLite: queue, jobs, history, timeline
                               │  admission loop, host sampler
                               └─D-Bus─▶ systemd --user
                                           background-headroom.slice  (MemoryMax=95%, CPUWeight=30, IOWeight=30)
                                             ├─ hr-job-901.service
                                             └─ hr-job-902.service
```

- **One binary, `hr`.** Rust. Client commands, `hr _daemon`, `hr _exec` (the job's entrypoint) and `hr _record` (the completion hook). The shim calls it directly instead of `python3`.
- **`headroomd`** (`hr _daemon`) is the only process that makes decisions. It owns the queue and runs admission as a single loop (no admission lock, no ledger files). It starts admitted jobs as transient units and runs the host sampler that feeds history and the timeline. It runs in `background.slice` as `headroom.service`, **not** inside the batch slice.
- **One transient service per admitted job**, `hr-job-<id>.service`, in `background-headroom.slice`.
- **Waiting jobs are rows in SQLite.** No processes, no slots.
- **The socket is activated by systemd** (`headroom.socket`, `$XDG_RUNTIME_DIR/headroom/sock`, mode 0600, `SO_PEERCRED` uid checks). When not socket-activated (tests, dev), the daemon binds the socket itself.

Crates: `zbus` (tokio feature; hand-written proxies for the few `org.freedesktop.systemd1.Manager` calls are fine), `rusqlite` (bundled, WAL), `tokio`, `serde`/`serde_json`, `rustix`/`libc` for `SCM_RIGHTS`, pidfd and cgroup reads, `toml`. Hand-written argument parsing is fine (matching the Python CLI exactly matters more than clap).

## Key mechanisms

### Submission

The client sends one length-prefixed JSON request (u32 big-endian length, then JSON) containing argv, cwd, environment (full for shim jobs, forwarded subset otherwise), memory, quiet, pin_cpu, owner label and `blocking`. A blocking request also passes the client's stdout and stderr file descriptors with `SCM_RIGHTS`. The daemon replies with the job ID right away.

- A detached client prints the ID and exits.
- A blocking client keeps the connection open and receives status messages (`queued`, `waiting <reason>`, `running`, `disturbed`, `exit <code>`). If the client process dies, the connection closes, so the daemon learns of it without polling.

### Launch

1. In one SQLite transaction, set the job to `launching` and record the admission commitment.
2. `StartTransientUnit("hr-job-<id>.service", "fail", props)` with `Type=exec`, `Slice=background-headroom.slice`, `WorkingDirectory=<cwd>`, `ExecStart=hr _exec <id>`, `ExecStopPost=hr _record <id>`, `KillMode=control-group`, `TimeoutStopUSec=10s`, `SendSIGKILL=yes`, `OOMPolicy=kill`, `CollectMode=inactive-or-failed`, `CPUAffinity=<cpu>` when pinned (replaces `taskset`), optional `MemoryHigh=` (see decisions).
   - Detached: `StandardInput=null`, `StandardOutputFileToAppend=<log>`, `StandardErrorFileToAppend=<log>`.
   - Blocking: `StandardInputFileDescriptor` on `/dev/null`, `StandardOutputFileDescriptor`/`StandardErrorFileDescriptor` = the client's fds.
3. Set the job to `running` after the D-Bus job completes (`JobRemoved`).

### Environment privacy

The daemon writes argv and environment to `$XDG_RUNTIME_DIR/headroom/env/<id>` (mode 0600, JSON). `hr _exec <id>` reads it, deletes it, sets `HEADROOM_ACTIVE=1` and `HEADROOM_JOB=<id>`, and `execve`s (resolving argv[0] with the job's PATH). Never put environment values in unit properties; never use `EnvironmentFile=`.

### Completion

`ExecStopPost=hr _record <id>` reads `$SERVICE_RESULT`, `$EXIT_CODE`, `$EXIT_STATUS`, `memory.peak` and `cpu.stat` from its own cgroup and atomically writes `~/.local/state/headroom/results/<id>.json`, then pokes the daemon socket (best effort, short timeout). The daemon also scans the results directory every tick and on startup. OOM kills get their own result (`$SERVICE_RESULT=oom-kill`).

Exit code mapping: `EXIT_CODE=exited` → `EXIT_STATUS`; `killed`/`dumped` → 128 + signal number.

### Recovery on daemon start

- `launching` and a unit exists: mark `running`.
- `launching`, no unit and no result file: mark `interrupted`. Never relaunch.
- `running` with no unit: ingest its result file, or mark `interrupted`.
- A blocking client reconnects after EOF-without-exit and sends `attach <id>` with its fds again (needed when the job was still waiting; ignored once launched). The daemon records each blocking client's pid and start time (from `SO_PEERCRED` + `/proc/<pid>/stat`). On startup it stops any unit, or cancels any waiting row, whose client has died or did not reattach within a grace period (10 s).
- A unit named `hr-job-*` with no matching row is logged and left running.

Restarting `headroom.service` no longer interrupts running jobs (documented behavior change).

### Admission

Port `admission_reason`, `memory_reason`, `order_reason`, `hold_reason`, `quiet_reason` and `available_pin` as a pure function of `(config, host snapshot, queue, running jobs, reservations) -> per-job decision`. Every tick (1 s) and on every event, walk waiting jobs in submission order and launch each that passes, counting jobs launched earlier in the same walk as running. Stop at the first blocking quiet job. Keep `max_parallel` (default: logical CPUs in the affinity mask) as a concurrency cap; a job blocked only by the cap is shown as `Queued` and its wait category is `max_parallel` (replaces `pueue_slot`).

The cgroup that admission checks changes from `headroom.service` to `background-headroom.slice` (ancestor headroom walk, and the CPU quota written by the user watcher). If the slice cgroup does not exist yet, walk from its nearest existing ancestor.

### Measurement

The daemon's sampler reads host CPU and memory once per tick and assigns readings to every running job (replaces one `HostUsage` per worker). Keep every `hr history --json` field `save_usage` writes today:

- `peak_rss_bytes` = `memory.peak`; also keep `sampled_tree_peak_rss_bytes` (sum of RSS of processes in the job cgroup, sampled each tick) and `mean_rss_bytes`/`rss_samples`.
- `job_cpu_seconds` from the job cgroup's `cpu.stat` `usage_usec` (includes all descendants).
- `max_process_rss_bytes` = null (documented).
- Backlog: "slot queue" = other waiting jobs blocked only by `max_parallel`; "admission wait" = other waiting jobs blocked by anything else.
- `cpu_max_at_start` and `service_throttled_periods` come from the batch slice.
- Quiet jobs: outside CPU (host busy minus slice `usage_usec`), foreground/hold/reservation activity marks and generation changes during the run, as `timed_run` does now. If disturbed, the stored and returned exit code is `code or 75`, and blocking clients get the "Headroom: foreground activity during timing; sample disturbed." message on stderr.

History records live in SQLite (one JSON record per job). New records set `token` to the job ID as a string, so timeline tokens still join.

### Nested submissions

`hr` checks `HEADROOM_ACTIVE=1` **and** that its own cgroup is under the instance's batch slice, then runs the command inline (exec).

## Behavior to keep

Every command in the Python `HELP` and in `docs/reference.md` keeps its flags, output format and exit codes: `run`, detached submission, `status [--live|--all|ID]`, `log`, `wait [--timeout]` (124 on timeout), `cancel`, `history [--quiet] [--details|--json]`, `timeline [--json]`, `foreground`, `hold`, `resume`, `user …`, `shims`. Exit codes 125 (blocking caller went away) and 75 (quiet run disturbed). Environment forwarding (`BASE_ENV`, `forward_env`, `--env`, whole caller env through the shim). `heavy.toml` rules unchanged, including `when_env` and `pin_cpu`. `hr status` shows host RAM, the slice's allocation against commitments, and each job's cgroup memory against its request.

Job IDs stay integers. Start the SQLite sequence above the highest Pueue task ID (from the Pueue `state.json`, if present) so IDs never collide.

## Isolated instances

`HEADROOM_INSTANCE=<name>` (e.g. `dev`) selects an isolated instance. Default (unset) is production. For instance `X`:

| | production | instance `X` |
|---|---|---|
| runtime dir | `$XDG_RUNTIME_DIR/headroom` | `$XDG_RUNTIME_DIR/headroom-X` |
| socket | `<runtime>/sock` | same rule |
| control dir (holds, foreground lock, user requests) | `$XDG_RUNTIME_DIR/headroom-control` | `$XDG_RUNTIME_DIR/headroom-X-control` |
| state dir | `~/.local/state/headroom` | `~/.local/state/headroom-X` |
| unit prefix | `hr-job-` | `hrX-job-` |
| batch slice | `background-headroom.slice` | `background-headroomX.slice` |
| config dir | `~/.config/headroom` | same, unless `HEADROOM_CONFIG_DIR` is set |

`HEADROOM_CONFIG_DIR`, `HEADROOM_STATE_DIR` and `HEADROOM_RUNTIME_DIR` override the computed paths (for tests). Integration tests use a unique instance name per test so they can run against the real user systemd alongside the production Pueue backend. Never touch the production instance, `headroom.service` or Pueue during development.

## Phases

Each phase ends with `cargo test` passing (and `python3 -m unittest test_headroom` still passing until removal).

0. **Prototypes** — done, see findings below.
1. **Skeleton.** Socket protocol, SQLite schema with migrations, `_exec`, `_record`, the isolated instance. Detached submit, status and cancel work end to end without admission.
2. **Admission port.** Port the admission tests from `test_headroom.py` to Rust first, then the logic. Test the pure function with recorded snapshots.
3. **Launch, completion and recovery.** Including killing the daemon between the `launching` write and the D-Bus call, and between the unit's exit and ingesting its result.
4. **Blocking path.** fd passing, reattach after daemon restart, cancel when the caller dies (including SIGKILL), exit codes 125 and 75.
5. **Measurement parity.** History fields, timeline schema in `scheduler.sqlite3` (sampler in the daemon), output matching `hr history` / `hr timeline`.
6. **Remaining CLI parity.** `user` and `user_work.py` (watcher, quota, pidfd tracking), `foreground`, `hold`, `resume`, `shims`, `status --live`. Point the shim at the binary.
7. **Cutover** (needs the owner's go-ahead): `hr hold`, drain Pueue, import history JSON and timeline DB, update `install` (binary, `headroom.socket`, `headroom.service` as the daemon, `background-headroom.slice`, drop `headroom-timeline.service`, keep `headroom-watch.*`), update docs.
8. **Removal** (after a soak period the owner chooses): delete `install-pueue`, `pueue.yml` handling, and the Python script.

## Phase 0 findings (systemd 259.10, this host)

- `systemd-run --user --pipe` (which uses `Standard{Input,Output,Error}FileDescriptor`) delivers output to a pipe and to a TTY; the job sees `isatty(1)` true and runs in its own session, so terminal Ctrl-C reaches only the client.
- `ExecStopPost` sees `SERVICE_RESULT`, `EXIT_CODE`, `EXIT_STATUS`; `memory.peak` and `cpu.stat` in its cgroup reflect the main process (50 MiB allocation → `memory.peak` 56 MB).
  - `exit 7` → `exit-code exited 7`. SIGTERM → `success killed TERM` (SIGTERM is a clean exit for `Type=exec`; map by `EXIT_CODE`, not `SERVICE_RESULT`). OOM with `OOMPolicy=kill` → `oom-kill killed KILL`.
- With `CollectMode=inactive-or-failed` the unit stays loaded (`deactivating/stop-post`) until `ExecStopPost` finishes, then is collected.
- Socket activation queued a real `hr` submission while its daemon restarted. The test used an isolated transient socket/service pair from `systemd-run --user`, stopped only the service, and kept the socket active. The client stayed blocked during a one-second `ExecStartPre` delay, then received its job ID and successfully waited for the job.

## Decisions taken

- **Logs for blocking jobs:** fds go straight to the caller; `hr log ID` has nothing for blocking jobs, and `hr status ID` / `hr log ID` say so.
- **Per-job `MemoryHigh`:** off by default; `memory_high_factor` in `config.toml` (e.g. `1.5`) sets `MemoryHigh = factor × estimate`.
- **Peak memory:** keep both `memory.peak` (`peak_rss_bytes`) and sampled tree RSS (`sampled_tree_peak_rss_bytes`).

## Acceptance checks

- Detached submissions add zero processes; N waiting blocking jobs add N `hr` clients and nothing else (target ≈2 MiB PSS per blocking client).
- Waiting jobs hold no slots. `hr timeline` occupancy counts running jobs only.
- A blocking caller that stops reading stalls only its own job.
- Exit codes come through unchanged (signals as 128+N, 75, 125). OOM kill is its own result.
- Killing the caller (SIGINT/TERM/HUP/KILL) before or after admission cancels the job; descendants die through the cgroup.
- Quiet ordering, holds, foreground reservations, `hr user` reservations and CPU pinning pass the ported tests.
- Restarting the daemon at any point in the launch sequence never runs a job twice. Running jobs survive; blocking clients reattach.
- Environment values never appear in `systemctl --user show hr-job-*`, in logs or in history.

## Module map (`src/`)

| module | contents |
|---|---|
| `main.rs` | module list, entry |
| `client.rs` | argv dispatch, `run`/submit/`wait`/`cancel`/`log`, blocking client, reattach |
| `paths.rs` | instance selection and every path/unit/slice name |
| `proto.rs` | framing, request/response types, `SCM_RIGHTS`, `SO_PEERCRED` |
| `db.rs` | schema, migrations, job rows, history records, Pueue ID seeding |
| `daemon.rs` | event loop, admission walk, launch, completion ingest, recovery |
| `systemd.rs` | D-Bus Manager proxy: start/stop/list units, JobRemoved |
| `exec.rs` | `_exec`, `_record` |
| `admission.rs` | pure admission function and its tests |
| `host.rs` | /proc and cgroup readers producing the snapshot types `admission.rs` consumes; CPU samples, tree RSS |
| `control.rs` | hold, foreground lock, activity marks/generation (same files as Python) |
| `config.rs` | `config.toml`, `heavy.toml`, `classify`, fnmatch, `forwarded` env |
| `user_work.rs` | port of `user_work.py` |
| `status.rs` | `status` rendering, `history` rendering |
| `timeline.rs` | timeline samples DB and `timeline` rendering |

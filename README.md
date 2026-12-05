# Headroom

Headroom is a job queue for coding agents that share a machine. It schedules their builds, tests, and benchmarks so they don't fight over CPU and RAM.

Agents keep running their normal commands. A shell shim intercepts the ones you list and queues them. When the machine is busy, the command just takes longer to return, with the same output and exit code. Agents don't need to poll, take locks, or coordinate with each other.

A quiet benchmark waits for the machine to settle and holds queued jobs until it finishes, so its timings stay consistent. It can also be pinned to one logical CPU. Headroom limits queued and running jobs when programs outside the queue keep the CPU busy. It keeps RAM available for those programs based on how much they used recently.

## Install

Requires x86-64 Linux, a Rust toolchain with Cargo, cgroup v2, and a systemd user manager.

```sh
./install.sh
```

Keep the checkout in place. Re-running the installer restarts an active scheduler. If you rebuild the installed binary directly, the scheduler switches to it when idle. Running jobs keep their own systemd units. Put `~/.local/bin` first in your agent’s PATH so Headroom can catch the commands you list in `~/.config/headroom/heavy.toml`. Run `hr shims` after adding a new program. [Example rules](heavy.example.toml)

## Use

```sh
hr --quiet -- ./benchmark  # Queue a benchmark for a quiet machine
hr status --live           # Watch jobs run and see why others are waiting
hr user 30m                # Reserve half the CPU and RAM before starting a game
hr user -- blender         # Reserve room for startup and track Blender until it exits
```

While a user reservation is active, new jobs can start within the remaining budget. Running jobs yield CPU and keep their RAM. Headroom switches to automatic outside-load limits when the game or app starts using resources. Use `hr user off` to end a reservation early.

![Example hr status output](docs/status.svg)

<details>
<summary>As text</summary>

```text
3 executing   2 waiting for admission   1 queued
RAM [################....]  25.1 used / 6.9 available GiB
Jobs [###############.....]  9.8 allocated / 13 committed GiB
Admission: open
ID     STATE      RSS/REQ GiB            WAIT  MODE   COMMAND / DETAILS
#412   Executing        4.5/6[####..]      0s         cargo test --workspace
#416   Executing        2.1/3[####..]      2s         cargo clippy --all-targets
#417   Executing        3.2/4[#####.]      0s         pytest -n 4 tests/
#413   Waiting              4             12s  quiet  waiting for quiet CPU window | ./bench.sh --repeat 5
#414   Waiting              8              9s         waiting for 8 GiB under host | cargo build --release
#418   Queued               2              3s         npm run lint
#410   Done                 3              0s         cargo check
#411   Failed (1)           2              0s         pytest tests/unit
```

</details>

[Commands and configuration](docs/reference.md) · [Queue diagnostics](docs/reference.md#operations)

## Ask your agent to set it up

> Install github.com/nathanaelrea/headroom and follow its [agent setup guide](docs/agent-setup.md). Ask before reading my Bash history. Find my slow builds, tests, and benchmarks, use subagents to time them, and set each RAM estimate to the average memory used throughout a representative run.

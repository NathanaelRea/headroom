# Headroom

Headroom lets subagents build and test between benchmark runs. Subagents use their usual commands. A shell shim queues the ones you select and handles the wait for them. If the queue is busy, the command just takes longer to return. Agents get the usual output and exit code without polling, managing locks, or sending messages to coordinate.

A quiet benchmark waits for the machine to settle before it runs, reducing variation in timings. Queued builds and tests resume afterward. You can also pin a benchmark to one logical CPU.

Headroom also leaves RAM for desktop apps and other processes, so agent jobs are less likely to push the machine out of memory.

## Install

Requires x86-64 Linux, Python 3.11+, cgroup v2, and a systemd user manager.

```sh
./install
```

Keep the checkout in place. Put `~/.local/bin` first in your agent’s PATH so Headroom can catch the commands you list in `~/.config/headroom/heavy.toml`. Run `hr shims` after adding a new program. [Example rules](heavy.example.toml)

## Use

```sh
hr --quiet -- ./benchmark  # Queue a benchmark for a quiet machine
hr status --live           # Watch jobs run and see why others are waiting
hr user -- blender         # Leave room for Blender until it exits
```

[Commands and configuration](docs/reference.md) · [Queue diagnostics](docs/reference.md#operations)

## Ask your agent to set it up

> Install github.com/nathanaelrea/headroom and follow its [agent setup guide](docs/agent-setup.md). Ask before reading my Bash history. Find my slow builds, tests, and benchmarks, use subagents to time them, and set each RAM estimate to the average memory used throughout a representative run.

"""Account for foreground work while a Headroom user request is active (Linux)."""
import json
import os
from pathlib import Path
import re
import select
import tempfile
import time
import uuid
from dataclasses import dataclass

GIB = 1024**3
HZ = os.sysconf("SC_CLK_TCK")
SAMPLE_SECONDS = 2


def atomic(path, data):
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as f:
        json.dump(data, f)
    os.replace(f.name, path)


def read(path, default=None):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return default


@dataclass(frozen=True)
class Process:
    pid: int
    start: int
    ticks: int
    rss: int
    name: str


def process(pid):
    path = Path("/proc") / str(pid)
    try:
        if path.stat().st_uid != os.getuid():
            return None
        name, _, rest = (path / "stat").read_bytes().rpartition(b") ")
        fields = rest.split()
        if fields[0] in (b"Z", b"X"):
            return None
        return Process(pid, int(fields[19]), int(fields[11]) + int(fields[12]),
                       int(fields[21]) * os.sysconf("SC_PAGE_SIZE"),
                       name.partition(b"(")[2].decode(errors="replace"))
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        return None


def discover(previous, elapsed):
    samples, candidates = {}, []
    since = time.clock_gettime(time.CLOCK_BOOTTIME) - elapsed
    for path in Path("/proc").iterdir():
        if not path.name.isdecimal():
            continue
        p = process(int(path.name))
        if p is None:
            continue
        key = (p.pid, p.start)
        samples[key] = p
        old = previous.get(key)
        cpu = (p.ticks - old.ticks) / (HZ * elapsed) if old is not None and elapsed > 0 else 0
        growth = p.rss - old.rss if old else 0
        if old is None and p.start / HZ >= since:
            growth = p.rss
        # Take a baseline before matching. An idle browser can have a large RSS.
        if not previous or (cpu < 0.75 and growth < GIB / 4):
            continue
        try:
            group = (path / "cgroup").read_text()
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
        if "t3code" not in group and "/headroom.service" not in group and "/headroom-watch.service" not in group:
            candidates.append((cpu, growth, p.pid, p))
    best = max(candidates)[-1] if candidates else None
    return samples, best


def requests(control):
    return sorted((control / "requests").glob("*.json"))


def submit(control, args, notify):
    directory = control / "requests"
    directory.mkdir(mode=0o700, exist_ok=True)
    if args == ["off"]:
        for path in requests(control):
            path.unlink(missing_ok=True)
        print("Cleared user reservations.")
        return 0
    command = args[1:] if args[:1] == ["--"] else None
    if command == []:
        raise ValueError("usage: hr user -- COMMAND")
    if command is not None or args[:1] == ["--pid"]:
        if command is None and (len(args) != 2 or not args[1].isdecimal()):
            raise ValueError("usage: hr user --pid PID")
        pid = os.getpid() if command is not None else int(args[1])
        p = process(pid)
        if p is None:
            raise ValueError(f"PID {pid} is unavailable or belongs to another user")
        request = {"pid": pid, "start": p.start}
        message = f"Tracking PID {pid} until it exits. See hr status for usage."
    else:
        match = re.fullmatch(r"([1-9][0-9]{0,6})([smh]?)", " ".join(args) or "10m")
        if not match:
            raise ValueError("usage: hr user [10m | --pid PID | -- COMMAND | off]")
        seconds = int(match[1]) * {"s": 1, "m": 60, "": 60, "h": 3600}[match[2]]
        request = {"until": time.time() + seconds}
        message = (f"Leaving half the CPUs and a quarter of available RAM free while looking for a busy "
                   f"process (up to {seconds}s).")
    path = directory / (uuid.uuid4().hex + ".json")
    available = next(int(line.split()[1]) * 1024 for line in Path("/proc/meminfo").read_text().splitlines()
                     if line.startswith("MemAvailable:"))
    # Until a process is measured, hold back a quarter of free RAM (CPU provisionally gets half).
    request["initial_ram"] = available // 4
    atomic(path, request)
    notify()
    print(message, flush=True)
    if command is not None:
        try:
            os.execvp(command[0], command)
        finally:
            path.unlink(missing_ok=True)
    return 0


def cpu_file():
    # The two systemd user services are siblings in background.slice.
    rel = next(x[3:] for x in Path("/proc/self/cgroup").read_text().splitlines() if x.startswith("0::"))
    unit = Path("/sys/fs/cgroup") / rel.lstrip("/")
    if unit.name != "headroom-watch.service":
        raise ValueError("watcher must run inside headroom-watch.service")
    return unit.parent / "headroom.service" / "cpu.max"


def quota(control, target, cpu_reserved):
    saved = control / "batch-quota"
    prior = read(saved)
    if not target.exists():
        if cpu_reserved is None:
            saved.unlink(missing_ok=True)
        return
    current = target.read_text().strip()
    if cpu_reserved is None:
        if prior and current == prior["applied"]:
            target.write_text(prior["original"])
        saved.unlink(missing_ok=True)
        return
    original = prior["original"] if prior and current == prior["applied"] else current
    limit, period = original.split()
    remaining = max(0.1, len(os.sched_getaffinity(0)) - cpu_reserved)
    budget = round(remaining * int(period))
    if limit != "max":
        budget = min(budget, int(limit))
    applied = f"{budget} {period}"
    if applied != current:
        atomic(saved, {"original": original, "applied": applied})
        target.write_text(applied)


def refresh(control, now, previous, elapsed):
    former = read(control / "observed", {}).get("tracked", {})
    tracked, members = {}, {}
    files = [(p, read(p)) for p in requests(control)]
    scanning = any(r and p.stem not in former and now < r.get("until", 0) for p, r in files)
    samples, candidate = discover(previous, elapsed) if scanning else ({}, None)
    pending_ram = 0
    for path, request in files:
        if not request:
            continue
        identity = former.get(path.stem) or (request if "pid" in request else None)
        if identity:
            p = process(identity["pid"])
            if p is None or p.start != identity["start"]:
                path.unlink(missing_ok=True)
                continue
        elif now >= request["until"]:
            path.unlink(missing_ok=True)
            continue
        elif candidate is None:
            pending_ram = max(pending_ram, request["initial_ram"])
            continue
        else:
            p = candidate
        tracked[path.stem] = {"pid": p.pid, "start": p.start}
        key = (p.pid, p.start)
        members[key] = samples[key] = p
        if key not in previous:
            pending_ram = max(pending_ram, request["initial_ram"])

    cpu, growth = 0.0, 0
    for key, p in members.items():
        if key in previous and elapsed > 0:
            cpu += max(0, p.ticks - previous[key].ticks) / (HZ * elapsed)
            growth += max(0, p.rss - previous[key].rss)
    # MemAvailable already reflects resident pages. Budget only recent growth.
    state = {"tracked": tracked, "sampled": [p.stem for p, r in files if r],
             "names": [f"{p.name} ({p.pid})" for p in members.values()],
             "rss": sum(p.rss for p in members.values()), "cpu": cpu,
             "extra_ram": max(pending_ram, growth), "provisional": bool(pending_ram)}
    atomic(control / "observed", state)
    return samples


def reserved(control):
    active = [(p, read(p)) for p in requests(control)]
    active = [(p, r) for p, r in active if r]
    if not active:
        return None
    state = read(control / "observed", {})
    for path, request in active:
        if path.stem not in state.get("sampled", []):
            state["provisional"] = True
            state["extra_ram"] = max(state.get("extra_ram", 0), request["initial_ram"])
    return state


def wait_for_sample(state):
    # A pidfd wakes poll on exit, even if the PID is subsequently reused.
    poller = select.poll()
    fds = []
    try:
        for pid in {entry["pid"] for entry in state.get("tracked", {}).values()}:
            try:
                fd = os.pidfd_open(pid)
            except ProcessLookupError:
                return
            fds.append(fd)
            poller.register(fd, select.POLLIN)
        poller.poll(SAMPLE_SECONDS * 1000)
    finally:
        for fd in fds:
            os.close(fd)


def watch(control):
    target = cpu_file()
    previous = {}
    last = time.monotonic()
    while requests(control):
        now = time.monotonic()
        previous = refresh(control, time.time(), previous, now - last)
        last = now
        state = reserved(control)
        if state is None:
            break
        cpu = state.get("cpu", 0)
        if state.get("provisional"):
            cpu = max(cpu, len(os.sched_getaffinity(0)) / 2)
        quota(control, target, cpu)
        wait_for_sample(state)

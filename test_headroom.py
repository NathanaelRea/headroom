"""Regression tests for admission and benchmark validity."""
import importlib.machinery
import importlib.util
from pathlib import Path
import io
import json
import os
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch

loader = importlib.machinery.SourceFileLoader("headroom", str(Path(__file__).with_name("headroom")))
spec = importlib.util.spec_from_loader(loader.name, loader)
hr = importlib.util.module_from_spec(spec)
loader.exec_module(hr)


class HistoryTestCase(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(patch.object(hr, "HISTORY", Path(directory)))
        self.enterContext(patch.object(hr, "CONFIG", Path(directory)))


class AdmissionTests(HistoryTestCase):
    def test_completed_command_persists_exit_and_usage(self):
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "config", return_value={}), patch.object(hr, "memory_reason", return_value=""),
              patch.dict(hr.os.environ)):
            code = hr.main(["--worker", "example", "--memory", "1", "--submitted", str(time.time()),
                            "--", "/usr/bin/python3", "-c", "import time; x=bytearray(8<<20); time.sleep(.1); exit(7)"])
        record = json.loads((hr.HISTORY / "example.json").read_text())
        self.assertEqual((code, record["exit_code"]), (7, 7))
        self.assertGreaterEqual(record["run_seconds"], 0.1)
        self.assertGreater(record["peak_rss_bytes"], 8 << 20)
        self.assertEqual(record["peak_rss_bytes"], record["max_process_rss_bytes"])
        self.assertGreater(record["job_cpu_seconds"], 0)
        self.assertLessEqual(0, record["host_pct"])
        self.assertLessEqual(record["host_pct"], 100)

    def test_tree_memory_excludes_other_commands_and_counts_children(self):
        def stat(path):
            pid = int(path.parent.name)
            parent, pages = {10: (1, 20), 11: (10, 30), 12: (11, 5), 13: (1, 100)}[pid]
            return f"{pid} (unusual ) name) S {parent} ".encode() + b"0 " * 19 + str(pages).encode()

        with tempfile.TemporaryDirectory() as directory, patch.object(Path, "read_bytes", stat):
            group = Path(directory)
            (group / "cgroup.procs").write_text("10 11 12 13")
            self.assertEqual(hr.tree_rss_bytes(group, 10), 55 * os.sysconf("SC_PAGE_SIZE"))

    def test_timeline_includes_zero_execution_and_extra_slot_decision(self):
        running = dict(task(1, "Running"), group="default", envs={"HEADROOM_TOKEN": "first"})
        queued = dict(task(2, "Queued"), group="default", priority=0, envs={"HEADROOM_TOKEN": "next"},
                      command="headroom --worker next --memory 2 -- cmd")
        tasks = {"1": running, "2": queued}
        group = {"parallel_tasks": 1, "status": "Running"}
        jobs = {"first": entry(1)}
        with (patch.object(hr, "CONTROL", hr.CONFIG), patch.object(hr, "ledger", return_value=jobs),
              patch.object(hr, "admission_reason", return_value="")):
            row = hr.scheduler_sample(tasks, group, "/cg", {})
            self.assertEqual((row["occupied_slots"], row["executing"], row["queue_depth"]), (1, 0, 1))
            self.assertTrue(row["would_admit"])
            self.assertEqual(row["next_memory_gib"], 2)
            jobs["first"].update(admitted=True, quiet=True)
            self.assertFalse(hr.scheduler_sample(tasks, group, "/cg", {})["would_admit"])
            jobs.clear()
            self.assertIsNone(hr.scheduler_sample(tasks, group, "/cg", {})["would_admit"])
            del tasks["1"]
            self.assertTrue(hr.scheduler_sample(tasks, group, "/cg", {})["would_admit"])
            queued["command"] = "headroom --worker next --memory 2 --quiet -- cmd"
            self.assertEqual(hr.scheduler_sample(tasks, group, "/cg", {})["reason"], "waiting for quiet CPU window")

    def test_admission_cancellation_records_each_wait_and_shortfall(self):
        args = type("Args", (), {"worker": "w", "quiet": False, "memory": 4, "client": "gone"})()
        reasons = ["", hr.WaitReason("17 GiB available", "host_memory", 1.75)]
        with (patch.object(hr, "CONTROL", hr.CONFIG), patch.object(hr, "config", return_value={}),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "hold_reason", side_effect=["manually held", "", ""]),
              patch.object(hr, "admission_reason", side_effect=[reasons[1], reasons[1]]),
              patch.object(hr, "client_alive", side_effect=[True, True, False]),
              patch.object(hr.time, "sleep")):
            self.assertEqual(hr.worker(args, ["cmd"]), hr.ABANDONED)
        row = json.loads((hr.HISTORY / "w.json").read_text())
        self.assertIsNone(row["started"])
        self.assertEqual(set(row["wait_seconds_by_reason"]), {"manually held", "host_memory"})
        self.assertEqual(row["max_memory_shortfall_gib"], {"host_memory": 1.75})

    def test_waiting_worker_refreshes_desktop_reserve(self):
        path = hr.CONFIG / "config.toml"
        path.write_text("desktop_reserve_gib = 6")
        edits = iter(["desktop_reserve_gib =", "desktop_reserve_gib = 4"])
        seen = []

        def check(cfg, *args):
            seen.append(cfg["desktop_reserve_gib"])
            return "waiting for memory" if seen[-1] > 4 else ""

        args = type("Args", (), {"worker": "w", "quiet": False, "memory": 4, "client": None})()
        with (patch.object(hr, "CONTROL", hr.CONFIG), patch.dict(hr.os.environ),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "admission_reason", side_effect=check),
              patch.object(hr, "supervised", return_value=0),
              patch.object(hr.time, "sleep", side_effect=lambda _: path.write_text(next(edits)))):
            self.assertEqual(hr.worker(args, ["/usr/bin/true"]), 0)
        self.assertEqual(seen, [6, 6, 4])

    def test_removing_queued_job_retains_history(self):
        queued = dict(task(7, "Queued"), envs={"HEADROOM_TOKEN": "token", "SECRET": "private"},
                      command="headroom --worker token --memory 2 --quiet -- echo 'one argument'")
        with (patch.object(hr, "snapshot", return_value={"7": queued}),
              patch.object(hr, "CONTROL", hr.CONFIG), patch.object(hr.subprocess, "run") as run):
            run.return_value.returncode = 0
            self.assertEqual(hr.manage("cancel", ["7"]), 0)
        row = json.loads((hr.HISTORY / "token.json").read_text())
        self.assertEqual(row["command"], ["echo", "one argument"])
        self.assertEqual(row["outcome"], "canceled_before_launch")
        self.assertTrue(row["quiet"])
        self.assertNotIn("private", str(row))

    def test_quiet_diagnostics_preserve_multiple_causes(self):
        with patch.object(hr, "CONTROL", hr.CONFIG):
            epoch = hr.generation()
            diag = {"initial_marks": hr.activity_marks()}
            hr.activity("hold")
            hr.activity("foreground")
            with patch.object(hr, "usage_sample", side_effect=[(0, 0), (2, 4), (2.1, 4.2)]):
                code = hr.timed_run(["/bin/true"], epoch, None, {"quiet_external_cpus": 1}, diagnostics=diag)
        self.assertEqual(code, 75)
        self.assertEqual(set(diag["disturbance_reasons"]), {"hold", "foreground", "outside_cpu"})
        self.assertEqual(diag["average_outside_cpus"], 2)
        self.assertGreater(diag["allowed_cpus_at_launch"], 0)

    def test_host_usage_weights_intervals_by_duration(self):
        with (patch.object(hr, "host_ticks", side_effect=[(0, 0), (100, 60), (400, 60)]),
              patch.object(hr.time, "perf_counter", side_effect=[0, 1, 4])):
            usage = hr.HostUsage()
            usage.sample()
            usage.sample()
        self.assertEqual(usage.opening, 40)
        self.assertEqual(100 * usage.busy / usage.total, 85)
        self.assertEqual(100 * usage.low_seconds / usage.seconds, 25)

    def test_backlog_counts_only_other_headroom_waiters(self):
        with patch.object(hr, "CONTROL", hr.CONFIG):
            (hr.CONFIG / "pueue.yml").write_text(json.dumps({"shared": {"pueue_directory": str(hr.CONFIG)}}))
            backlog = hr.Backlog("self")
            self.assertIsNone(backlog.counts())
            tasks = {token: {"envs": {"HEADROOM_TOKEN": token}, "status": {status: {}}}
                     for token, status in [("self", "Running"), ("a", "Queued"), ("b", "Running"),
                                           ("c", "Done"), ("d", "Paused"), ("", "Queued")]}
            (hr.CONFIG / "state.json").write_text(json.dumps({"tasks": tasks}))
            jobs = hr.CONTROL / "jobs"
            jobs.mkdir()
            hr.user_work.atomic(jobs / "b.json", {"admitted": False})
            self.assertEqual(backlog.counts(), (1, 1))
            hr.user_work.atomic(jobs / "b.json", {"admitted": True})
            self.assertEqual(backlog.counts(), (1, 0))

    def test_backlog_is_attributed_to_the_same_low_cpu_interval(self):
        from unittest.mock import Mock
        backlog = Mock()
        backlog.counts.side_effect = [(2, 1), (3, 0), (0, 0), None]
        with (patch.object(hr, "host_ticks", side_effect=[(0, 0), (100, 80), (200, 80),
                                                        (400, 250), (500, 330)]),
              patch.object(hr.time, "perf_counter", side_effect=[0, 1, 2, 4, 5])):
            usage = hr.HostUsage(backlog)
            for _ in range(3):
                usage.sample()
            usage.sample(final=True)
        self.assertEqual((usage.low_seconds, usage.low_known, usage.low_backlog), (4, 3, 1))
        self.assertEqual((usage.low_queued, usage.low_waiting), (1, 1))

    def test_user_watch_expires_or_tracks_busy_pid_until_exit(self):
        w = hr.user_work
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)):
            with patch.object(w.time, "time", return_value=100):
                hr.main(["user"])
            request, = w.requests(hr.CONTROL)
            self.assertEqual(w.read(request)["until"], 700)
            with patch.object(w, "discover", return_value=({}, None)):
                w.refresh(hr.CONTROL, 110, {}, 2)
            self.assertIsNotNone(w.reserved(hr.CONTROL))
            p = w.Process(987654, 123, 40, w.GIB, "example")
            with patch.object(w, "discover", return_value=({}, p)):
                w.refresh(hr.CONTROL, 120, {}, 2)
            with patch.object(w, "process", return_value=p):
                w.refresh(hr.CONTROL, 130, {}, 2)
            self.assertIn("example (987654)", w.reserved(hr.CONTROL)["names"])
            reused = w.Process(p.pid, 456, 1, 1024, "other")
            with patch.object(w, "process", return_value=reused):
                w.refresh(hr.CONTROL, 135, {}, 2)
            self.assertIsNone(w.reserved(hr.CONTROL))

    def test_user_reservation_allows_build_and_headroom_checks_extra_host_ram(self):
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "config", return_value={}),
              patch.object(hr, "memory_reason", return_value="") as memory,
              patch.dict(hr.os.environ), patch.object(hr, "supervised", return_value=0) as launch):
            hr.main(["user", "--pid", str(hr.os.getpid())])
            self.assertEqual(hr.hold_reason(), "")
            args = type("Args", (), {"worker": "test", "quiet": False, "memory": 4, "client": None})()
            hr.worker(args, ["build"])
            extra = hr.user_work.reserved(hr.CONTROL)["extra_ram"] / hr.GIB
            self.assertGreater(extra, 0)
            memory.assert_called_once_with({}, 4, Path("/headroom.service"), extra_host_gib=extra,
                                           committed_gib=0)
            self.assertEqual(launch.call_args.args[:2], (["build"], None))
            hr.main(["user", "off"])
            self.assertIsNone(hr.user_work.reserved(hr.CONTROL))

    def test_measurement_replaces_provisional_budget(self):
        w = hr.user_work
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)):
            p = w.Process(123, 55, 100, w.GIB, "renderer")
            with patch.object(w, "process", return_value=p):
                hr.main(["user", "--pid", "123"])
                prior = w.refresh(hr.CONTROL, 10, {}, 2)
            self.assertTrue(w.reserved(hr.CONTROL)["provisional"])
            active = w.Process(123, 55, 100 + 3 * w.HZ, w.GIB + 4096, "renderer")
            with patch.object(w, "process", return_value=active):
                w.refresh(hr.CONTROL, 12, prior, 2)
            state = w.reserved(hr.CONTROL)
            self.assertFalse(state["provisional"])
            self.assertEqual(state["cpu"], 1.5)
            self.assertEqual(state["extra_ram"], 4096)

    def test_cpu_load_reports_total_and_busiest_core(self):
        before = {"cpu0": (100, 100), "cpu1": (100, 100)}
        after = {"cpu0": (200, 100), "cpu1": (200, 200)}
        self.assertEqual(hr.cpu_load(before, after), (1.0, 100.0))

    def test_quiet_window_tolerates_desktop_spikes_but_not_sustained_load(self):
        cfg = {"quiet_seconds": 10, "quiet_idle_cpus": 1.5, "quiet_core_busy_percent": 50}
        cores = lambda busy: {f"cpu{i}": (1000, 1000 - b) for i, b in enumerate(busy)}
        idle = {f"cpu{i}": (0, 0) for i in range(4)}
        # Over ten seconds one core averaged 25% and the total 0.4 CPUs: a desktop, so quiet.
        self.assertEqual(hr.quiet_reason([(0, idle), (10, cores([250, 50, 50, 50]))], cfg), "")
        self.assertIn("busiest core 90%", hr.quiet_reason([(0, idle), (10, cores([900, 0, 0, 0]))], cfg))
        self.assertIn("outside load 2.0 CPUs", hr.quiet_reason([(0, idle), (10, cores([500] * 4))], cfg))
        self.assertEqual(hr.quiet_reason([(0, idle), (9, cores([0] * 4))], cfg), "waiting for quiet CPU window")

    def test_foreground_task_detected_even_if_it_ends_during_benchmark(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)):
            cfg = {"quiet_external_cpus": 0.5}
            epoch = hr.generation()
            # Simulate a foreground task that starts and finishes between sampling intervals.
            hr.publish("activity", "foreground-started")
            self.assertFalse(hr.foreground_active())
            self.assertEqual(hr.timed_run(["/usr/bin/true"], epoch, hr.own_cgroup(), cfg), 75)
            self.assertEqual(hr.timed_run(["/usr/bin/false"], epoch, hr.own_cgroup(), cfg), 1)

    def test_queued_benchmark_waits_for_a_full_quiet_window(self):
        args = type("Args", (), {"worker": "test", "quiet": True, "memory": 1, "client": None})()
        cfg = {"quiet_seconds": 2, "quiet_idle_cpus": 1.5, "quiet_core_busy_percent": 40}
        # One core: busy for the first second, then idle. Ticks are cumulative (total, idle).
        samples = [{"cpu0": (0, 0)}, {"cpu0": (100, 0)}, {"cpu0": (200, 100)}, {"cpu0": (300, 200)},
                   {"cpu0": (400, 300)}]
        with (tempfile.TemporaryDirectory() as directory,
              patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "config", return_value=cfg),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "memory_reason", return_value=""),
              patch.object(hr, "cpu_sample", side_effect=samples) as sampling,
              patch.object(hr.time, "monotonic", side_effect=range(5)),
              patch.object(hr.time, "sleep"),
              patch.dict(hr.os.environ),
              patch.object(hr, "timed_run", return_value=0)):
            self.assertEqual(hr.worker(args, ["true"]), 0)
            # t=2 spans the busy second (50% average); t=3 spans two idle seconds and admits.
            self.assertEqual(sampling.call_count, 4)


def task(key, state, result=None):
    status = {"Done": {"result": result, "start": "2026-01-01T00:00:00+00:00",
                       "end": "2026-01-01T00:00:01+00:00"}} if state == "Done" else state
    return {"id": key, "status": status, "created_at": "2026-01-01T00:00:00+00:00",
            "envs": {}, "label": None, "path": "/w"}


def entry(order, quiet=False, admitted=False, memory=4):
    return {"order": order, "quiet": quiet, "admitted": admitted, "memory": memory}


class ConcurrencyTests(HistoryTestCase):
    def test_quiet_benchmarks_run_alone_and_drain_the_queue(self):
        reason = hr.order_reason
        build = {"b": entry(1, admitted=True)}
        self.assertEqual(reason(5, False, build), "")
        self.assertIn("running jobs", reason(5, True, build))
        pending_quiet = {"q": entry(3, quiet=True)}
        self.assertIn("earlier quiet", reason(5, False, pending_quiet))
        self.assertEqual(reason(2, False, pending_quiet), "")
        self.assertIn("earlier quiet", reason(5, True, pending_quiet))
        self.assertEqual(reason(5, False, {"q": entry(9, quiet=True, admitted=True)}), "quiet benchmark running")

    def test_unallocated_commitments_count_against_memory(self):
        cfg = {"desktop_reserve_gib": 6, "memory_some_avg10_limit": 100}
        cg = Path("/sys/fs/cgroup/fake/headroom.service")
        meminfo = f"MemAvailable: {16 * 1024 * 1024} kB\n"
        with (patch.object(hr, "cgroup_used", return_value=hr.GIB),
              patch.object(hr.Path, "read_text", lambda self: meminfo if self.name == "meminfo"
                           else "some avg10=0.00 avg60=0 avg300=0 total=0\n" if self.name == "memory"
                           else "max")):
            self.assertEqual(hr.memory_reason(cfg, 4, cg, committed_gib=4), "")
            # Two admitted 4 GiB jobs using 1 GiB so far leave 7 GiB unspent: 4 + 6 + 7 > 16.
            self.assertIn("17.0 GiB needed", hr.memory_reason(cfg, 4, cg, committed_gib=8))

    def test_ledger_prunes_exited_workers(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)):
            me = hr.user_work.process(hr.os.getpid())
            jobs = Path(directory) / "jobs"
            jobs.mkdir()
            hr.user_work.atomic(jobs / "live.json", {"pid": me.pid, "start": me.start})
            hr.user_work.atomic(jobs / "gone.json", {"pid": me.pid, "start": me.start + 1})
            self.assertEqual(list(hr.ledger()), ["live"])
            self.assertFalse((jobs / "gone.json").exists())

    def test_concurrent_workers_see_each_others_commitments(self):
        args = lambda token: type("Args", (), {"worker": token, "quiet": False, "memory": 4, "client": None})()
        seen = []
        def memory(cfg, need, cg, extra_host_gib=0, committed_gib=0):
            seen.append(committed_gib)
            return ""
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "config", return_value={}),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "memory_reason", side_effect=memory),
              patch.dict(hr.os.environ), patch.object(hr, "supervised", return_value=0)):
            hr.worker(args("first"), ["build"])
            hr.worker(args("second"), ["build"])
            self.assertEqual(seen, [0, 4])
            self.assertTrue(all(e["admitted"] for e in hr.ledger().values()))


class ClientTests(HistoryTestCase):
    def test_submission_forwards_only_selected_environment(self):
        environ = {"PATH": "/bin", "LC_ALL": "C", "MOJO_HOME": "/m", "SECRET_TOKEN": "x",
                   "PROJECT_BINARY": "/s", "EXTRA": "1", "CLAUDE_CODE_SESSION_ID": "abc"}
        cfg = {"default_job_gib": 4, "forward_env": ["MOJO_*", "PROJECT_BINARY"]}
        with (patch.dict(hr.os.environ, environ, clear=True),
              patch.object(hr, "config", return_value=cfg),
              patch.object(hr.subprocess, "run") as run):
            run.return_value.returncode = 0
            hr.main(["--quiet", "--env", "EXTRA", "--", "make", "-j8"])
        call, = run.call_args_list
        argv, env = call.args[0], call.kwargs["env"]
        self.assertEqual(argv[argv.index("--label") + 1], "abc quiet make -j8")
        self.assertEqual(argv[-3:], ["--", "make", "-j8"])
        self.assertIn("--quiet", argv[:-3])
        self.assertEqual(argv[argv.index("--memory") + 1], "4")
        self.assertEqual(env.pop("HEADROOM_TOKEN"), argv[argv.index("--worker") + 1])
        self.assertEqual(env, {"PATH": "/bin", "LC_ALL": "C", "MOJO_HOME": "/m",
                               "PROJECT_BINARY": "/s", "EXTRA": "1"})

    def test_shim_submission_stashes_the_callers_whole_environment(self):
        caller = {"PATH": "/bin", "PROJECT_THREADS": "1", "SECRET_TOKEN": "x", "CLAUDECODE": "1"}
        args = type("Args", (), {"quiet": False, "memory": None, "env": []})()
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.dict(hr.os.environ, caller, clear=True),
              patch.object(hr, "config", return_value={"default_job_gib": 4, "forward_env": []}),
              patch.object(hr.subprocess, "run") as run):
            run.return_value.stdout = "7\n"
            self.assertEqual(hr.submit(args, ["uv", "run", "x"], environ=dict(hr.os.environ)), "7")
            env = run.call_args.kwargs["env"]
            token = env.pop("HEADROOM_TOKEN")
            # Pueue writes this copy to its state file, so it stays limited to the forwarded names.
            self.assertEqual(env, {"PATH": "/bin"})
            stash = Path(directory) / "env" / f"{token}.json"
            self.assertEqual(stash.stat().st_mode & 0o777, 0o600)
            self.assertEqual(hr.take_environment(token), caller)
            self.assertFalse(stash.exists())
            self.assertIsNone(hr.take_environment(token))

    def test_worker_gives_a_shim_job_its_callers_environment(self):
        args = type("Args", (), {"worker": "w", "quiet": False, "memory": 4, "client": None})()
        seen = {}
        pueue = {"PATH": "/pueue", "HEADROOM_TOKEN": "w", "LEFTOVER": "1"}
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "config", return_value={}),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "memory_reason", return_value=""),
              patch.dict(hr.os.environ, pueue, clear=True),
              patch.object(hr, "supervised", side_effect=lambda *_: seen.update(hr.os.environ) or 0)):
            hr.stash_environment("w", {"PATH": "/caller", "PROJECT_THREADS": "1"})
            hr.worker(args, ["build"])
            self.assertEqual(seen, {"PATH": "/caller", "PROJECT_THREADS": "1", "HEADROOM_TOKEN": "w",
                                    "HEADROOM_ACTIVE": "1"})
            # An explicit submission has no stash and keeps the environment Pueue gave it.
            seen.clear()
            hr.os.environ.clear()
            hr.os.environ.update(pueue)
            hr.worker(args, ["build"])
            self.assertEqual(seen, {**pueue, "HEADROOM_ACTIVE": "1"})

    def test_stash_is_removed_when_its_job_never_starts(self):
        args = type("Args", (), {"quiet": False, "memory": None, "env": []})()
        failed = subprocess.CalledProcessError(1, "pueue")
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "config", return_value={"default_job_gib": 4, "forward_env": []}),
              patch.object(hr.subprocess, "run", side_effect=failed)):
            stashes = lambda: sorted(p.name for p in (Path(directory) / "env").glob("*.json"))
            with self.assertRaises(subprocess.CalledProcessError):
                hr.submit(args, ["x"], environ={"A": "1"})
            self.assertEqual(stashes(), [])
            # A job cancelled while queued leaves its stash behind; the next submission prunes old ones.
            hr.stash_environment("cancelled", {"A": "1"})
            old = time.time() - hr.STASH_SECONDS - 60
            os.utime(Path(directory) / "env/cancelled.json", (old, old))
            hr.stash_environment("fresh", {"A": "1"})
            self.assertEqual(stashes(), ["fresh.json"])
        gone = "1:0"
        waiting = type("Args", (), {"worker": "w", "quiet": False, "memory": 4, "client": gone})()
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "config", return_value={}),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "memory_reason", return_value="waiting for memory"),
              patch.object(hr.time, "sleep")):
            hr.stash_environment("w", {"A": "1"})
            self.assertEqual(hr.worker(waiting, ["build"]), hr.ABANDONED)
            self.assertEqual(list((Path(directory) / "env").glob("*.json")), [])

    def test_nested_submission_runs_inline(self):
        with (patch.dict(hr.os.environ, {"HEADROOM_ACTIVE": "1"}),
              patch.object(hr, "own_cgroup", return_value=Path("/x/headroom.service")),
              patch.object(hr.os, "execvp", side_effect=SystemExit) as launch,
              patch.object(hr.subprocess, "run") as run, self.assertRaises(SystemExit)):
            hr.main(["--", "make"])
        launch.assert_called_once_with("make", ["make"])
        run.assert_not_called()

    def test_config_rejects_bad_forward_env(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONFIG", Path(directory)):
            (Path(directory) / "config.toml").write_text('default_job_gib = 4\nforward_env = "MOJO_*"\n')
            with self.assertRaises(ValueError):
                hr.config()

    def test_result_codes(self):
        self.assertEqual(hr.result_code(task("1", "Done", "Success")), 0)
        self.assertEqual(hr.result_code(task("1", "Done", {"Failed": 75})), 75)
        self.assertEqual(hr.result_code(task("1", "Done", "Killed")), 1)

    def test_wait_timeout_returns_124_and_leaves_job(self):
        with (patch.object(hr, "snapshot", return_value={"7": task("7", "Queued")}),
              patch.object(hr.subprocess, "run", side_effect=subprocess.TimeoutExpired("pueue", 2)) as run):
            self.assertEqual(hr.manage("wait", ["--timeout", "2", "7"]), 124)
        self.assertEqual(run.call_args.kwargs["timeout"], 2)

    def test_status_hides_old_finished_jobs(self):
        tasks = [task(str(i), "Done", "Success") for i in range(10)] + [task("10", "Queued")]
        shown, hidden = hr.recent(tasks)
        self.assertEqual([t["id"] for t in shown], ["5", "6", "7", "8", "9", "10"])
        self.assertEqual(hidden, 5)

    def test_status_fits_failed_and_waiting_jobs_on_one_row_each(self):
        running = task("1", "Running")
        waiting = task("2", "Running")
        failed = task("3", "Done", {"Failed": 1})
        running["envs"]["HEADROOM_TOKEN"] = "running"
        waiting["envs"]["HEADROOM_TOKEN"] = "waiting"
        failed["command"] = "first\nsecond"
        reason = "4.5 GiB available; 6.7 GiB needed including desktop reserve"
        jobs = {"running": dict(entry(1, admitted=True), pid=123, changed=time.time(), reason="running"),
                "waiting": dict(entry(2), reason=reason)}
        frame = hr.TerminalFrame()
        with (hr.redirect_stdout(frame), patch.dict(hr.os.environ, {"NO_COLOR": "1", "COLUMNS": "80"}),
              patch.object(hr, "ledger", return_value=jobs),
              patch.object(hr, "hold_reason", return_value=""),
              patch.object(hr.user_work, "reserved", return_value=None),
              patch.object(hr, "host_memory", return_value={"MemTotal": 16 * hr.GIB, "MemAvailable": 4 * hr.GIB}),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "cgroup_processes", return_value=({}, {})),
              patch.object(hr, "cgroup_used", return_value=2 * hr.GIB),
              patch.object(hr, "process_tree_rss", return_value=2 * hr.GIB),
              patch.object(hr, "task_request", side_effect=[
                  hr.SimpleNamespace(memory=4, command=["build"], quiet=False), None, None])):
            hr.status([running, waiting, failed])
        lines = frame.getvalue().splitlines()
        self.assertEqual(len(lines), 8)
        self.assertIn("12.0 used / 4.0 available GiB", lines[1])
        self.assertIn("2.0 allocated / 4 committed GiB", lines[2])
        self.assertIn("2.0/4[###...]", lines[5])
        self.assertIn("4.5/6.7 GiB avail/need", lines[6])
        self.assertIn("Failed (1)", lines[7])
        self.assertIn(r"first\nsecond", lines[7])
        self.assertTrue(all(len(line) <= 80 for line in lines))


RULES = [{"match": ["uv", "run", "mojo", "build"]},
         {"match": ["uv", "run", "*run_tests.py"], "memory": 6},
         {"match": ["bench"], "quiet": True}]


class TransparentTests(unittest.TestCase):
    def test_classify_matches_ordered_words_with_globs(self):
        self.assertIs(hr.classify(["/usr/bin/uv", "run", "--frozen", "mojo", "build", "x"], RULES), RULES[0])
        self.assertIs(hr.classify(["uv", "run", "scripts/run_tests.py", "-k", "x"], RULES), RULES[1])
        self.assertIsNone(hr.classify(["uv", "run", "build", "mojo"], RULES))
        self.assertIsNone(hr.classify(["uv", "sync"], RULES))
        self.assertIsNone(hr.classify(["xuv", "run", "mojo", "build"], RULES))

    def test_heavy_rules_validate(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONFIG", Path(directory)):
            self.assertEqual(hr.heavy_rules(), [])
            (Path(directory) / "heavy.toml").write_text('[[command]]\nmatch = "uv"\n')
            with self.assertRaises(ValueError):
                hr.heavy_rules()

    def test_shim_runs_unlisted_commands_directly_and_queues_listed_ones(self):
        with (patch.object(hr, "heavy_rules", return_value=RULES),
              patch.object(hr, "real_program", return_value="/usr/bin/uv"),
              patch.object(hr.os, "execv", side_effect=SystemExit) as direct,
              patch.object(hr, "run_blocking", return_value=3) as queued):
            with self.assertRaises(SystemExit):
                hr.shim("uv", ["sync"])
            direct.assert_called_once_with("/usr/bin/uv", ["/usr/bin/uv", "sync"])
            self.assertEqual(hr.shim("uv", ["run", "run_tests.py"]), 3)
            options, cmd = queued.call_args.args
            self.assertEqual((options.memory, options.quiet, cmd), (6, False, ["/usr/bin/uv", "run", "run_tests.py"]))
            # A queued command must see the environment a direct run would.
            self.assertEqual(queued.call_args.kwargs["environ"], dict(hr.os.environ))

    def test_auto_pin_spreads_jobs_and_reuses_released_cpu(self):
        allowed = {0, 1, 4, 5}
        jobs = {"fixed": {"admitted": True, "pin_cpu": 0}}
        with patch.object(Path, "read_text", autospec=True,
                          side_effect=lambda p: "11" if p.parts[-3] in ("cpu0", "cpu4") else "22"):
            for expected in (1, 4, 5):
                cpu = hr.available_pin("auto", jobs, allowed)
                self.assertEqual(cpu, expected)
                jobs[cpu] = {"admitted": True, "pin_cpu": cpu}
            self.assertIsNone(hr.available_pin("auto", jobs, allowed))
            del jobs[1]
            self.assertEqual(hr.available_pin("auto", jobs, allowed), 1)

    def test_shim_pins_explicit_single_thread_benchmark_and_keeps_quiet_fallback(self):
        rules = [
            {"match": ["uv", "run", "*run_benchmarks.py"], "when_env": {"OMP_NUM_THREADS": "1"}, "pin_cpu": 3},
            {"match": ["uv", "run", "*run_benchmarks.py"], "quiet": True},
        ]
        args = ["run", "scripts/run_benchmarks.py"]
        with (patch.object(hr, "heavy_rules", return_value=rules),
              patch.object(hr, "real_program", return_value="/usr/bin/uv"),
              patch.object(hr, "run_blocking", return_value=0) as queued):
            for threads in ("1", "8", None):
                with self.subTest(threads=threads), patch.dict(hr.os.environ, clear=True):
                    if threads is not None:
                        hr.os.environ["OMP_NUM_THREADS"] = threads
                    self.assertEqual(hr.shim("uv", args), 0)
                    options, command = queued.call_args.args
                    self.assertEqual(options.pin_cpu, 3 if threads == "1" else None)
                    self.assertEqual(command, ["/usr/bin/uv", *args])
                    self.assertEqual(options.quiet, threads != "1")
                    self.assertEqual(queued.call_args.kwargs["environ"].get("OMP_NUM_THREADS"), threads)

    def test_shell_shim_passes_through_outside_agents_and_inside_jobs(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "real").mkdir()
            (root / "shims").mkdir()
            real = root / "real/fakeprog"
            real.write_text("#!/bin/sh\necho real \"$@\"\n")
            real.chmod(0o755)
            (root / "shims/fakeprog").symlink_to(hr.SHIM)
            base = {"PATH": f"{root}/shims:{root}/real:/usr/bin:/bin", "HOME": directory}
            def run(**extra):
                return subprocess.run(["fakeprog", "a b"], env={**base, **extra}, capture_output=True,
                                      text=True, check=True).stdout
            self.assertEqual(run(), "real a b\n")
            self.assertEqual(run(CLAUDECODE="1", HEADROOM_ACTIVE="1"), "real a b\n")
            # An agent shell goes through Python, which finds no heavy.toml and runs the real program.
            self.assertEqual(run(CLAUDECODE="1"), "real a b\n")

    def test_blocking_run_streams_log_and_returns_job_code(self):
        class Waiter:
            polls = iter([None, None, 0])
            def poll(self):
                return next(self.polls)
            def wait(self, timeout):
                log.write_text("hello\nworld\n")
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "7.log"
            log.write_text("hello\n")
            out = io.TextIOWrapper(io.BytesIO())
            with (patch.object(hr, "submit", return_value="7") as submit,
                  patch.object(hr, "log_path", return_value=log),
                  patch.object(hr.subprocess, "Popen", return_value=Waiter()),
                  patch.object(hr, "snapshot", return_value={"7": task("7", "Done", {"Failed": 3})}),
                  patch.object(hr.signal, "signal"), patch.object(hr.sys, "stdout", out)):
                self.assertEqual(hr.run_blocking(type("A", (), {"quiet": False})(), ["make"]), 3)
            self.assertEqual(out.buffer.getvalue(), b"hello\nworld\n")
            me = hr.user_work.process(os.getpid())
            self.assertEqual(submit.call_args.kwargs["client"], f"{me.pid}:{me.start}")

    def test_job_is_skipped_or_stopped_when_its_client_vanishes(self):
        gone = "1:0"  # PID 1 belongs to root, so it never matches a live client.
        self.assertFalse(hr.client_alive(gone))
        args = type("Args", (), {"worker": "w", "quiet": False, "memory": 4, "client": gone})()
        with (tempfile.TemporaryDirectory() as directory, patch.object(hr, "CONTROL", Path(directory)),
              patch.object(hr, "config", return_value={}),
              patch.object(hr, "own_cgroup", return_value=Path("/headroom.service")),
              patch.object(hr, "memory_reason", return_value="waiting for memory"),
              patch.object(hr.time, "sleep"), patch.object(hr.os, "execvp") as launch):
            self.assertEqual(hr.worker(args, ["build"]), hr.ABANDONED)
        launch.assert_not_called()
        stop = lambda child: (child.kill(), child.wait(), hr.ABANDONED)[-1]
        with patch.object(hr, "stop_job", side_effect=stop):
            began = time.monotonic()
            self.assertEqual(hr.supervised(["sleep", "30"], gone), hr.ABANDONED)
            self.assertLess(time.monotonic() - began, 5)

    def test_shims_follow_heavy_list(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(hr, "SHIM_DIR", Path(directory)):
            shims = Path(directory)
            (shims / "stale").symlink_to(hr.SHIM)
            (shims / "mojo").write_text("someone else's")
            rules = [{"match": ["uv", "run"]}, {"match": ["mojo", "build"]}, {"match": ["*.sh"]}]
            with patch.object(hr, "heavy_rules", return_value=rules), patch("sys.stderr", io.StringIO()):
                hr.sync_shims()
                hr.sync_shims()
            self.assertEqual(sorted(p.name for p in shims.iterdir()), ["mojo", "uv"])
            self.assertEqual((shims / "uv").resolve(), hr.SHIM.resolve())
            self.assertEqual((shims / "mojo").read_text(), "someone else's")


if __name__ == "__main__":
    unittest.main()

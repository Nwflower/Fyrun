"""Tests for process-tree containment, proof of death, and net-background CPU sampling."""
import os
import subprocess
import sys
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import job_monitor
from fixture import TempRepoTestCase
from job_monitor import is_alive
from workspace import NO_WINDOW

WINDOWS = os.name == "nt"
if WINDOWS:
    import ctypes

    import win_job

SLEEP = [sys.executable, "-c", "import time; time.sleep(120)"]
SPAWN_TREE = (
    "import os, subprocess, sys, time\n"
    "kid = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)'])\n"
    "print(os.getpid(), kid.pid, flush=True)\n"
)


def in_flight(cpu_pct):
    return {
        "host_cpu_pct": cpu_pct,
        "child_tree_cpu_pct": 0.0,
        "net_background_cpu_pct": cpu_pct,
        "top_processes": [],
    }


class ProcessTreeTests(TempRepoTestCase):
    def assert_tree_dead(self, text):
        pids = [int(field) for field in text.split()]
        self.assertEqual(len(pids), 2, text)
        self.assertEqual([pid for pid in pids if is_alive(pid)], [])

    def test_exec_timeout_returns_124_and_kills_grandchild(self):
        code = SPAWN_TREE + "time.sleep(120)"
        result = job_monitor.run_tree([sys.executable, "-c", code], HERE, timeout=2.0)
        self.assertEqual((result.returncode, result.timed_out), (124, True))
        self.assert_tree_dead(result.stdout)

    def test_grandchild_left_by_a_finished_child_is_killed(self):
        result = job_monitor.run_tree([sys.executable, "-c", SPAWN_TREE], HERE, timeout=10.0)
        self.assertEqual(result.returncode, 0)
        self.assert_tree_dead(result.stdout)

    def test_exception_while_waiting_kills_the_tree(self):
        pids = []

        def interrupted(_tree, _timeout):
            out = job_monitor._PipeReader.call_args_list[0].args[0]
            err = job_monitor._PipeReader.call_args_list[1].args[0]
            self.addCleanup(err.close)
            with out as stream:
                pids.extend(stream.readline().split())
            raise KeyboardInterrupt

        self.patch(job_monitor, "_PipeReader", mock.Mock())
        self.patch(job_monitor.ProcessTree, "wait", interrupted)
        with self.assertRaises(KeyboardInterrupt):
            job_monitor.run_tree([sys.executable, "-c", SPAWN_TREE + "time.sleep(120)"], HERE, timeout=10.0)
        self.assert_tree_dead(" ".join(pids))

    def test_expired_deadline_still_kills(self):
        with job_monitor.ProcessTree([sys.executable, "-c", SPAWN_TREE + "time.sleep(120)"], HERE) as tree:
            self.addCleanup(tree.stderr.close)
            with tree.stdout as stream:
                pids = [int(field) for field in stream.readline().split()]
            errors = []
            try:
                tree.terminate(time.monotonic() - 1)
            except RuntimeError as exc:
                errors.append(str(exc))
            tree.kill = mock.Mock()
            deadline = time.monotonic() + 20
            while any(map(is_alive, pids)) and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual([pid for pid in pids if is_alive(pid)], [])
        self.assertTrue(all("cannot prove" in error for error in errors), errors)

    def test_deadline_already_passed_at_launch_times_out_without_waiting(self):
        waits = []
        wait = job_monitor.ProcessTree.root_exit_code
        observed = lambda tree, timeout_s: waits.append(timeout_s) or wait(tree, timeout_s)
        self.patch(job_monitor.ProcessTree, "root_exit_code", observed)
        result = job_monitor.run_tree(SLEEP, HERE, exec_deadline=time.monotonic())
        self.assertEqual((result.returncode, result.timed_out, waits), (124, True, [0.0]))

    def test_kill_is_idempotent(self):
        with job_monitor.ProcessTree(SLEEP, HERE) as tree:
            self.addCleanup(tree.stdout.close)
            self.addCleanup(tree.stderr.close)
            tree.kill()
            self.assertFalse(is_alive(tree.pid))
            with mock.patch.object(tree, "terminate") as terminate:
                tree.kill()
            terminate.assert_not_called()

    def test_timeout_kills_before_slow_monitor_join(self):
        marker = "POST_DEADLINE_MARKER"
        code = f"import time; time.sleep(0.35); print({marker!r}, flush=True); time.sleep(120)"
        real_sample = job_monitor.CpuSampler.sample

        def slow_sample(sampler):
            time.sleep(0.5)
            return real_sample(sampler)

        self.patch(job_monitor.CpuSampler, "sample", slow_sample)
        result = job_monitor.run_tree(
            [sys.executable, "-B", "-c", code], HERE, timeout=30, monitor_interval_s=0.5,
            exec_deadline=time.monotonic() + 0.06,
        )
        self.assertEqual((result.returncode, result.timed_out), (124, True))
        self.assertNotIn(marker, result.stdout)


@unittest.skipUnless(WINDOWS, "Windows Job Object guarantees")
class JobObjectTests(unittest.TestCase):
    def tree(self):
        tree = job_monitor.ProcessTree(SLEEP, HERE)
        for stream in (tree.stdout, tree.stderr):
            self.addCleanup(stream.close)
        self.addCleanup(tree.close)
        return tree

    def assert_dies(self, *pids):
        deadline = time.monotonic() + 5
        while any(is_alive(pid) for pid in pids) and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual([pid for pid in pids if is_alive(pid)], [])

    def run_wrapper(self, body):
        script = f"import os, sys; sys.path.insert(0, {str(HERE)!r}); import win_job, job_monitor\n{body}"
        return subprocess.Popen(
            [sys.executable, "-B", "-c", script], stdout=subprocess.PIPE, text=True, creationflags=NO_WINDOW
        )

    def test_wrapper_death_right_after_process_creation_leaves_no_orphan(self):
        body = (
            "create = win_job._CreateProcessW\n"
            "def create_then_die(*args):\n"
            "    ok = create(*args)\n"
            "    print(args[-1]._obj.pid, flush=True)\n"
            "    os._exit(9 if ok else 1)\n"
            "win_job._CreateProcessW = create_then_die\n"
            f"job_monitor.run_tree({SLEEP!r}, '.')\n"
        )
        for _ in range(5):
            with self.run_wrapper(body) as wrapper:
                pid = int(wrapper.stdout.readline())
            self.assertEqual(wrapper.returncode, 9)
            self.assert_dies(pid)

    def test_killing_the_wrapper_kills_the_tree(self):
        inner = SPAWN_TREE + "time.sleep(120)"
        body = (
            f"tree = job_monitor.ProcessTree([sys.executable, '-c', {inner!r}], '.')\n"
            "print(tree.stdout.readline(), end='', flush=True)\n"
            "tree.wait(float('inf'))\n"
        )
        with self.run_wrapper(body) as wrapper:
            try:
                pids = [int(field) for field in wrapper.stdout.readline().split()]
            finally:
                wrapper.kill()
        self.assertEqual(len(pids), 2)
        self.assert_dies(*pids)

    def deny_open(self, *_args):
        ctypes.set_last_error(5)
        return None

    def test_access_denied_never_counts_as_dead(self):
        with mock.patch.object(win_job, "_OpenProcess", self.deny_open):
            with self.assertRaises(PermissionError):
                is_alive(os.getpid())
            tree = self.tree()
            with self.assertRaisesRegex(RuntimeError, rf"pid {tree.pid}: .*WinError 5"):
                tree.kill()
        self.assert_dies(tree.pid)

    def test_absent_pid_is_dead(self):
        self.assertFalse(is_alive(0x7FFFFFFC))
        self.assertTrue(is_alive(os.getpid()))

    def test_survivor_is_reported(self):
        tree = self.tree()
        with mock.patch.object(win_job, "_TerminateJobObject", return_value=True):
            with self.assertRaisesRegex(RuntimeError, "still running"):
                tree.terminate(time.monotonic() + 0.1)
        tree.close()
        self.assert_dies(tree.pid)

    def test_failed_kill_still_closes_the_job(self):
        tree = self.tree()
        with mock.patch.object(tree, "terminate", side_effect=OSError("injected")):
            with self.assertRaisesRegex(OSError, "injected"), tree:
                self.assertTrue(is_alive(tree.pid))
        self.assert_dies(tree.pid)

    def test_close_failure_is_reported(self):
        with self.assertRaises(OSError):
            win_job.close_handle(None)

    def test_no_handles_leak_on_success_or_failure(self):
        def handle_count():
            count = ctypes.c_uint32()
            current = ctypes.c_void_p(-1)
            win_job._require(win_job.kernel.GetProcessHandleCount(current, ctypes.byref(count)))
            return count.value

        def exercise():
            job_monitor.run_tree([sys.executable, "-c", "pass"], HERE)
            with self.assertRaises(FileNotFoundError):
                job_monitor.run_tree(["no-such-program-fyrun"], HERE)

        exercise()
        before = handle_count()
        for _ in range(10):
            exercise()
        self.assertLess(handle_count() - before, 10)


class CpuSamplerTests(unittest.TestCase):
    def sample(self, host_times, tree=None, tables=({}, {})):
        with (
            mock.patch.object(job_monitor, "host_times", side_effect=host_times),
            mock.patch.object(job_monitor, "process_times", side_effect=tables),
        ):
            sampler = job_monitor.CpuSampler()
            sampler.tree = tree
            return sampler.sample()

    def test_child_cpu_is_subtracted_and_child_pids_are_excluded(self):
        tree = mock.Mock()
        tree.cpu_ticks.return_value = 400
        tree.pids.return_value = frozenset({7})
        before = {(8, 1): ("noise", 50), (9, 1): ("idle", 5)}
        after = {(7, 1): ("child", 400), (8, 1): ("noise", 200), (9, 1): ("idle", 5), (10, 2): ("new", 50)}
        sample = self.sample([(1000, 2000), (1400, 3000)], tree, [before, after])
        split = [sample[f"{part}_cpu_pct"] for part in ("host", "child_tree", "net_background")]
        self.assertEqual(split, [60.0, 40.0, 20.0])
        top = [(row["name"], row["pid"], row["cpu_pct"]) for row in sample["top_processes"]]
        self.assertEqual(top, [("noise", 8, 15.0), ("new", 10, 5.0)])

    def test_percentages_are_not_rounded_before_the_threshold(self):
        for idle, contaminated in ((84_996, True), (85_000, False)):
            with self.subTest(idle=idle):
                sample = self.sample([(0, 0), (idle, 100_000)])
                self.assertEqual(sample["net_background_cpu_pct"] > 15.0, contaminated)

    def test_stalled_counters_are_an_error_not_an_idle_host(self):
        with self.assertRaisesRegex(RuntimeError, "did not advance"):
            self.sample([(5, 10), (5, 10)])

    def test_real_grandchild_cpu_is_attributed_to_the_tree(self):
        burn = "import time\nend = time.time() + 2\nwhile time.time() < end: pass"
        code = f"import subprocess, sys; subprocess.run([sys.executable, '-c', {burn!r}])"
        result = job_monitor.run_tree([sys.executable, "-c", code], HERE, monitor_interval_s=0.5)
        self.assertEqual(result.returncode, 0)
        self.assertGreaterEqual(result.background["samples"], 3)
        self.assertGreater(result.background["peak_child_tree_cpu_pct"], 50.0 / os.cpu_count())

    def test_process_table_matches_own_cpu_time(self):
        [own] = [ticks for (pid, _), (_, ticks) in job_monitor.process_times().items() if pid == os.getpid()]
        ticks_per_s = 1e7 if WINDOWS else os.sysconf("SC_CLK_TCK")
        self.assertAlmostEqual(own / ticks_per_s, time.process_time(), delta=0.25)


class BackgroundMonitorTests(unittest.TestCase):
    def test_real_run_shorter_than_the_minimum_window_has_a_sample(self):
        with job_monitor.BackgroundMonitor(5.0) as monitor:
            started = time.monotonic()
        self.assertGreaterEqual(time.monotonic() - started, job_monitor.MIN_SAMPLE_WINDOW_S * 0.9)
        self.assertEqual(monitor.summary()["samples"], 1)

    def test_contamination_in_the_tail_interval_counts(self):
        noisy = threading.Event()
        sample = mock.Mock(side_effect=lambda: in_flight(40.0 if noisy.is_set() else 1.0))
        with mock.patch.object(job_monitor.CpuSampler, "sample", sample):
            with job_monitor.BackgroundMonitor(0.5) as monitor:
                time.sleep(0.75)
                noisy.set()
        summary = monitor.summary()
        self.assertEqual((summary["samples"], summary["contaminated_samples"]), (2, 1))
        self.assertTrue(summary["contaminated"])

    def test_child_gone_before_monitoring_starts_is_still_bracketed(self):
        events = []
        launch, read = job_monitor._PlatformTree.__init__, job_monitor.host_times

        def launch_and_outlast_child(tree, *args):
            events.append("launch")
            launch(tree, *args)
            self.assertEqual(tree.root_exit_code(30), 0)
            events.append("exited")

        def observed_read():
            events.append("read")
            return read()

        burn = "import time\nwhile time.process_time() < 0.15: pass"
        with (
            mock.patch.object(job_monitor._PlatformTree, "__init__", launch_and_outlast_child),
            mock.patch.object(job_monitor, "host_times", observed_read),
        ):
            result = job_monitor.run_tree([sys.executable, "-c", burn], HERE, monitor_interval_s=5.0)
        self.assertEqual(events, ["read", "launch", "exited", "read"])
        self.assertEqual(result.background["samples"], 1)
        self.assertGreater(result.background["peak_child_tree_cpu_pct"], 0.0)

    def test_stuck_monitor_neither_blocks_nor_spares_the_tree(self):
        pids, release = [], threading.Event()
        self.addCleanup(release.set)
        launch = job_monitor._PlatformTree.__init__

        def recorded_launch(tree, *args):
            launch(tree, *args)
            pids.append(tree.pid)

        with (
            mock.patch.object(job_monitor._PlatformTree, "__init__", recorded_launch),
            mock.patch.object(job_monitor.CpuSampler, "sample", side_effect=lambda: release.wait(60)),
            self.assertRaisesRegex(RuntimeError, "did not stop in time"),
        ):
            limit = time.monotonic() + 8
            job_monitor.run_tree(SLEEP, HERE, None, 0.3, 0.1, cleanup_deadline=limit)
        self.assertLess(time.monotonic(), limit)
        self.assertFalse(is_alive(pids[0]))

    def test_no_samples_is_contaminated(self):
        summary = job_monitor.BackgroundMonitor(0.5).summary()
        self.assertEqual((summary["samples"], summary["contaminated"]), (0, True))


if __name__ == "__main__":
    unittest.main()

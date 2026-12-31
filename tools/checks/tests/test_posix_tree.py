"""Linux SessionTree pipe-ownership, reaping, and CPU snapshot tests."""
import os
import signal
import sys
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import job_monitor
from fixture import TempRepoTestCase
from job_monitor import is_alive

WINDOWS = os.name == "nt"
if not WINDOWS:
    import posix_tree


@unittest.skipIf(WINDOWS, "POSIX session trees and /proc CPU accounting")
class PosixTreeTests(TempRepoTestCase):
    def fake_tree(self, pid):
        tree = posix_tree.SessionTree.__new__(posix_tree.SessionTree)
        tree._proc = SimpleNamespace(returncode=None, _waitpid_lock=threading.Lock())
        tree.pid = tree.sid = pid
        tree._peak_ticks = tree._reaped_ticks = 0
        return tree

    def test_cpu_ticks_do_not_leak_between_independent_sessions(self):
        with job_monitor.ProcessTree(["sleep", "10"], HERE) as tree_a:
            before = tree_a.cpu_ticks()
            cmd = [sys.executable, "-B", "-c", "sum(range(5_000_000))"]
            with job_monitor.ProcessTree(cmd, HERE) as tree_b:
                self.assertEqual(tree_b.wait(time.monotonic() + 30), 0)
                self.assertGreater(tree_b.cpu_ticks(), 0)
                self.assertIsNone(tree_a.root_exit_code(0))
                self.assertLessEqual(tree_a.cpu_ticks(), before + 1)

    def test_new_process_group_child_stays_in_session_and_is_killed(self):
        kid_code = "sum(range(2000000)); import time; time.sleep(120)"
        root_code = (
            "import os, subprocess, sys, time\n"
            f"kid = subprocess.Popen([sys.executable, '-B', '-c', {kid_code!r}], process_group=0)\n"
            "print(kid.pid, os.getpgid(kid.pid), flush=True)\ntime.sleep(120)\n"
        )
        with job_monitor.ProcessTree([sys.executable, "-B", "-c", root_code], HERE) as tree:
            kid_pid, kid_pgid = map(int, tree.stdout.readline().split())
            self.assertNotEqual(kid_pgid, tree.sid)
            self.assertEqual(os.getsid(kid_pid), tree.sid)
            self.assertIn(kid_pid, tree.pids())

            def kid_ticks():
                rows = ((int(s[11]) + int(s[12])) for p, _, s in posix_tree._proc_rows() if p == kid_pid)
                return next(rows, 0)

            deadline = time.monotonic() + 5
            while kid_ticks() < 2 and time.monotonic() < deadline:
                time.sleep(0.02)
            ticks = kid_ticks()
            self.assertGreater(ticks, 0)
            self.assertGreaterEqual(tree.cpu_ticks(), ticks)
            tree.kill()
            self.assertEqual(tree.pids(), frozenset())
            self.assertEqual([pid for pid in (tree.pid, kid_pid) if is_alive(pid)], [])

    def test_cpu_ticks_counts_reaped_descendants_while_root_sleeps(self):
        root_code = (
            "import subprocess, sys, time\n"
            "subprocess.run([sys.executable, '-B', '-c', 'sum(range(3000000))'], check=True)\n"
            "print('REAPED', flush=True)\ntime.sleep(30)\n"
        )
        with job_monitor.ProcessTree([sys.executable, "-B", "-c", root_code], HERE) as tree:
            self.assertEqual(tree.stdout.readline().strip(), "REAPED")
            root_stat = next(stat for pid, _, stat in posix_tree._proc_rows() if pid == tree.pid)
            child_ticks = int(root_stat[13]) + int(root_stat[14])
            self.assertGreater(child_ticks, 0)
            self.assertGreaterEqual(tree.cpu_ticks(), child_ticks)

    def test_root_reap_during_scan_is_unblocked_and_discards_stale_ticks(self):
        tree = self.fake_tree(424242)
        stat = ["S"] + ["0"] * 19
        stat[3], stat[11] = str(tree.sid), "24"
        row_entered, finish_rows = threading.Event(), threading.Event()
        sampled = []

        def fake_wait4(pid, _flags):
            assert pid == tree.pid
            if row_entered.is_set():
                return tree.pid, 0, SimpleNamespace(ru_utime=0.2, ru_stime=0.05)
            return 0, 0, SimpleNamespace(ru_utime=0.0, ru_stime=0.0)

        def fake_rows():
            if tree._proc.returncode is None:
                row_entered.set()
                finish_rows.wait(5)
                yield tree.pid, "python", stat

        def fake_stat_fields(_pid):
            fields = list(stat)
            fields[0] = "Z" if tree._proc.returncode is not None else "S"
            return fields

        patches = (
            mock.patch.object(posix_tree.os, "wait4", fake_wait4),
            mock.patch.object(posix_tree, "_proc_rows", fake_rows),
            mock.patch.object(posix_tree, "_stat_fields", fake_stat_fields),
        )
        with patches[0], patches[1], patches[2]:
            sampler = threading.Thread(target=lambda: sampled.append(tree.cpu_ticks()))
            sampler.start()
            self.assertTrue(row_entered.wait(5))
            reaper = threading.Thread(target=lambda: tree._reap_root(os.WNOHANG))
            reaper.start()
            try:
                reaper.join(1)
                self.assertFalse(reaper.is_alive(), "reaper blocked behind slow /proc scan")
            finally:
                finish_rows.set()
            sampler.join(5)
        self.assertEqual(sampled, [25])
        self.assertEqual(tree.cpu_ticks(), 25)

    def test_detached_streams_do_not_block_cleanup_deadline_on_external_writer(self):
        pid_file = self.root / "external.pid"
        writer_code = "import time; time.sleep(0.55)"
        root_code = (
            "import subprocess, sys\n"
            f"kid = subprocess.Popen([sys.executable, '-B', '-c', {writer_code!r}], start_new_session=True)\n"
            f"open({str(pid_file)!r}, 'w', encoding='utf-8').write(str(kid.pid))\n"
        )
        started = time.monotonic()
        external_pid = None
        try:
            with self.assertRaisesRegex(RuntimeError, "pipe"):
                job_monitor.run_tree(
                    [sys.executable, "-B", "-c", root_code],
                    HERE,
                    timeout=10,
                    cleanup_deadline=started + 0.15,
                )
        finally:
            elapsed = time.monotonic() - started
            deadline = time.monotonic() + 2
            if pid_file.exists():
                external_pid = int(pid_file.read_text(encoding="utf-8"))
                while True:
                    try:
                        os.kill(external_pid, signal.SIGKILL)
                    except ProcessLookupError:
                        break
                    if not is_alive(external_pid) or time.monotonic() >= deadline:
                        break
                    time.sleep(0.01)
        self.assertLess(elapsed, 0.35)
        self.assertIsNotNone(external_pid)
        self.assertFalse(is_alive(external_pid), "external pipe writer survived cleanup")

    def test_slow_proc_scan_does_not_delay_exec_timeout_kill(self):
        child_code = "import time; time.sleep(0.4); print('SURVIVED_CUTOFF', flush=True)"
        real_rows = posix_tree._proc_rows
        real_terminate = job_monitor.ProcessTree.terminate
        kills = []

        def slow_monitor_rows():
            if threading.current_thread().name == "net-background-cpu":
                time.sleep(0.25)
            yield from real_rows()

        def recorded_terminate(tree, deadline):
            kills.append(time.monotonic())
            return real_terminate(tree, deadline)

        with (
            mock.patch.object(posix_tree, "_proc_rows", slow_monitor_rows),
            mock.patch.object(job_monitor.ProcessTree, "terminate", recorded_terminate),
        ):
            started = time.monotonic()
            result = job_monitor.run_tree(
                [sys.executable, "-B", "-c", child_code],
                HERE,
                timeout=10,
                monitor_interval_s=0.05,
                exec_deadline=started + 0.1,
            )
        self.assertEqual((result.returncode, result.timed_out), (124, True))
        self.assertTrue(kills)
        self.assertLess(kills[0] - started, 0.25)
        self.assertNotIn("SURVIVED_CUTOFF", result.stdout)

    def test_child_first_reap_transfer_discards_torn_snapshot(self):
        tree = self.fake_tree(777777)
        kid_pid, starttime = 777778, "12345"
        kid_stat = ["S"] + ["0"] * 19
        kid_stat[3], kid_stat[11], kid_stat[19] = str(tree.sid), "5", starttime
        root_stat = list(kid_stat)
        root_stat[11], root_stat[13] = "1", "5"
        state = {"calls": 0, "child_reaped": False}

        def fake_rows():
            state["calls"] += 1
            if state["child_reaped"]:
                yield tree.pid, "python", root_stat
                return
            yield kid_pid, "python", kid_stat
            state["child_reaped"] = True
            yield tree.pid, "python", root_stat

        def fake_stat_fields(pid):
            if pid == kid_pid and state["child_reaped"]:
                raise FileNotFoundError(pid)
            return kid_stat if pid == kid_pid else root_stat

        def fake_wait4(_pid, _flags):
            return 0, 0, SimpleNamespace(ru_utime=0.0, ru_stime=0.0)

        with (
            mock.patch.object(posix_tree, "_proc_rows", fake_rows),
            mock.patch.object(posix_tree, "_stat_fields", fake_stat_fields),
            mock.patch.object(posix_tree.os, "wait4", fake_wait4),
        ):
            sampled = tree.cpu_ticks()
            self.assertEqual(sampled, 6)
            self.assertGreaterEqual(state["calls"], 2)
            with mock.patch.object(
                posix_tree.os,
                "wait4",
                return_value=(tree.pid, 0, SimpleNamespace(ru_utime=0.06, ru_stime=0.0)),
            ):
                final = tree.cpu_ticks()
        self.assertEqual(final, 6)
        self.assertLessEqual(tree._peak_ticks, final)


if __name__ == "__main__":
    unittest.main()

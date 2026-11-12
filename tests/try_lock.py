#!/usr/bin/env python3
"""Exercise try-lock admission against an isolated daemon; no live queues."""
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

BIN = str(Path(__file__).resolve().parents[1] / 'target/debug/nodemutex')

class TryLock(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='nodemutex-test-')
        self.env = dict(os.environ, NODEMUTEX_SOCK=self.tmp.name + '/daemon.sock')
        self.jobs = []
        self.server = subprocess.Popen([BIN, 'server'], env=self.env,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.until(lambda: Path(self.env['NODEMUTEX_SOCK']).exists())

    def tearDown(self):
        for job in self.jobs:
            if job.poll() is None:
                os.killpg(job.pid, 15)
            job.wait(timeout=3)
        self.server.terminate()
        self.server.wait(timeout=3)
        self.tmp.cleanup()

    def until(self, predicate):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(.01)
        self.fail('condition did not become true')

    def run_client(self, *args):
        return subprocess.run([BIN, *args], env=self.env, capture_output=True,
                              text=True, timeout=3)

    def status(self):
        return self.run_client('status', '-r', 'test').stdout

    def holder(self, *slots):
        ready = Path(self.tmp.name) / str(len(self.jobs))
        args = [BIN, '-r', 'test']
        if slots:
            args += ['--slot', ','.join(slots)]
        job = subprocess.Popen(args + ['--', 'sh', '-c',
            'touch "$1"; exec sleep 60', 'sh', str(ready)], env=self.env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        self.jobs.append(job)
        self.until(ready.exists)
        return job

    def test_idle_runs_and_propagates_exit(self):
        result = self.run_client('--try-lock', '-r', 'test', '--', 'sh', '-c', 'exit 17')
        self.assertEqual(result.returncode, 17, result.stderr)
        self.until(lambda: "idle" in self.status())

    def test_busy_never_runs_or_queues(self):
        self.holder()
        marker = Path(self.tmp.name) / 'must-not-run'
        result = self.run_client('--try-lock', '-r', 'test', '--', 'touch', str(marker))
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertFalse(marker.exists())
        self.assertIn('queue: (empty)', self.status())

    def test_free_slot_and_export(self):
        self.holder('a')
        result = self.run_client('--try-lock', '-r', 'test', '--slot', 'a,b',
                                 '--', 'sh', '-c', 'printf "%s" "$NODEMUTEX_SLOT"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, 'b')

    def test_queued_waiter_prevents_barging_into_free_slot(self):
        held = self.holder('a')
        queued = subprocess.Popen([BIN, '-r', 'test', '--', 'true'], env=self.env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        self.jobs.append(queued)
        self.until(lambda: 'queue (1)' in self.status())
        result = self.run_client('--try-lock', '-r', 'test', '--slot', 'b', '--', 'true')
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn('queue (1)', self.status())
        os.killpg(held.pid, 15)
        held.wait(timeout=3)
        self.assertEqual(queued.wait(timeout=3), 0)

    def test_competing_requests_have_only_one_holder(self):
        gate = Path(self.tmp.name) / 'release'
        jobs = [subprocess.Popen([BIN, '--try-lock', '-r', 'test', '--',
                'sh', '-c', 'while [ ! -f "$1" ]; do sleep .01; done', 'sh', str(gate)],
                env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                start_new_session=True) for _ in range(2)]
        self.jobs.extend(jobs)
        self.until(lambda: sum(job.poll() is not None for job in jobs) == 1)
        self.assertIn(75, [job.poll() for job in jobs])
        gate.touch()
        self.assertEqual(sorted(job.wait(timeout=3) for job in jobs), [0, 75])

    def test_connection_failure_is_distinct_from_busy(self):
        self.server.terminate()
        self.server.wait(timeout=3)
        result = self.run_client('--try-lock', '-r', 'test', '--', 'true')
        self.assertNotEqual(result.returncode, 75)
        self.assertNotEqual(result.returncode, 0)

if __name__ == '__main__':
    unittest.main()

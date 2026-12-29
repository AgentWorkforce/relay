import fcntl
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

from incumbent_gate import transition


class Interlock(unittest.TestCase):
    def test_initialization_drift_and_rollback(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "binding.json"
            path.write_bytes(b"pinned")
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            with self.assertRaises(ValueError):
                transition(path, digest, 0, False)
            transition(path, digest, 0, True)
            with self.assertRaises(ValueError):
                transition(path, digest, 0, True)
            with self.assertRaises(ValueError):
                transition(path, digest, 3, False)
            transition(path, digest, 1, False)
            cmd = [sys.executable, str(Path(__file__).with_name("incumbent_gate.py")),
                   str(path), digest, "2", "pause"]
            gate = path.with_name("gate.json")
            with path.open("rb") as reader:
                fcntl.flock(reader, fcntl.LOCK_SH)
                proc = subprocess.Popen(cmd, stdout=subprocess.PIPE)
                deadline = time.monotonic() + 5
                while not json.loads(gate.read_text()).get("draining"):
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                self.assertIsNone(proc.poll())
                self.assertTrue(json.loads(gate.read_text())["paused"])
                # Losing the operator during drain keeps admission closed.
                proc.kill()
                proc.communicate(timeout=5)
                with self.assertRaises(ValueError):
                    transition(path, digest, 3, False)
                proc = subprocess.Popen(cmd, stdout=subprocess.PIPE)
            out, _ = proc.communicate(timeout=5)
            self.assertEqual(proc.returncode, 0)
            self.assertTrue(json.loads(out)["paused"])
            with self.assertRaises(ValueError):
                transition(path, digest, 1, False)
            path.write_bytes(b"drift")
            with self.assertRaises(ValueError):
                transition(path, digest, 3, False)
            self.assertTrue(json.loads(gate.read_text())["paused"])


if __name__ == "__main__":
    unittest.main()

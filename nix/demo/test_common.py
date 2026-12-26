import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from common import Failure, environment, temporary

PREFIX = "berth-test-common-"
# Makes a directory and dies without the chance to clean up.
KILLED = f"""
import os, signal
from common import temporary
with temporary({PREFIX!r}) as directory:
    (directory / "home").touch()
    print(directory, flush=True)
    os.kill(os.getpid(), signal.SIGKILL)
"""


class Temporary(unittest.TestCase):
    def setUp(self) -> None:
        state = tempfile.TemporaryDirectory()
        self.addCleanup(state.cleanup)
        patch = mock.patch.dict(os.environ, {"XDG_STATE_HOME": state.name})
        patch.start()
        self.addCleanup(patch.stop)
        for number in [signal.SIGINT, signal.SIGTERM, signal.SIGHUP]:
            self.addCleanup(signal.signal, number, signal.getsignal(number))
        self.cleaned: list[Path] = []

    def clean(self, directory: Path) -> None:
        self.cleaned.append(directory)

    def abandon(self) -> Path:
        run = subprocess.run([sys.executable, "-c", KILLED], capture_output=True, text=True)
        self.assertEqual(-signal.SIGKILL, run.returncode, run.stderr)
        return Path(run.stdout.strip())

    def test_the_next_run_removes_what_a_killed_one_left(self) -> None:
        old = self.abandon()
        self.assertTrue((old / "home").exists())
        with temporary(PREFIX, self.clean) as directory:
            self.assertEqual([old], self.cleaned)
            self.assertFalse(old.exists())
        self.assertEqual([old, directory], self.cleaned)
        self.assertFalse(directory.exists())

    def test_a_run_that_goes_on_keeps_its_directory(self) -> None:
        with temporary(PREFIX) as first, temporary(PREFIX, self.clean) as second:
            self.assertTrue(first.exists())
            self.assertNotEqual(first, second)
            self.assertEqual([], self.cleaned)

    def test_what_could_not_be_removed_is_tried_again(self) -> None:
        def fail(_: Path) -> None:
            raise Failure("no")

        with self.assertRaises(Failure), temporary(PREFIX, fail) as directory:
            pass
        self.assertTrue(directory.exists())
        with temporary(PREFIX, self.clean):
            self.assertEqual([directory], self.cleaned)

    def test_signals_do_not_stop_the_cleaning(self) -> None:
        def interrupted(directory: Path) -> None:
            for number in [signal.SIGINT, signal.SIGTERM, signal.SIGHUP]:
                os.kill(os.getpid(), number)
            self.clean(directory)

        with temporary(PREFIX, interrupted) as directory:
            pass
        self.assertEqual([directory], self.cleaned)


class Environment(unittest.TestCase):
    def test_the_choices_of_the_shell_do_not_get_in(self) -> None:
        with mock.patch.dict(os.environ, {"BERTH_CONTEXT": "work", "LANG": "C"}):
            given = environment(XDG_STATE_HOME="/state")
        self.assertNotIn("BERTH_CONTEXT", given)
        self.assertEqual(("C", "/state"), (given["LANG"], given["XDG_STATE_HOME"]))

"""Verify TPU bootstrap and notebook execution order without a provider."""

from contextlib import redirect_stdout
import io
import os
import sys
import unittest
from unittest.mock import patch

from export_kaggle import kernel


class ExportTest(unittest.TestCase):
    def test_notebook_installs_libtpu_before_device_discovery(self):
        calls = []

        def install(command, *, check):
            self.assertTrue(check)
            self.assertIn("jax[tpu]==0.12.2", command)
            calls.append("install")

        def devices(backend):
            self.assertEqual(backend, "tpu")
            self.assertEqual(os.environ["JAX_PLATFORMS"], "tpu")
            calls.append("tpu")
            return ["fixture TPU"]

        def launch(module, *, run_name):
            self.assertEqual((module, run_name), ("run", "__main__"))
            self.assertIn("--download", sys.argv)
            self.assertTrue(sys.path[0].endswith("nano.zip"))
            calls.append("model")

        with (
            patch.object(sys, "argv", ["ipykernel_launcher", "-f", "kernel.json"]),
            patch.dict(sys.modules, {"ipykernel": object()}),
            patch.object(sys, "path", list(sys.path)),
            patch.dict(os.environ),
            patch("subprocess.run", side_effect=install),
            patch("jax.devices", side_effect=devices),
            patch("runpy.run_module", side_effect=launch),
            redirect_stdout(io.StringIO()),
        ):
            exec(compile(kernel(), "nano_tpu.py", "exec"), {})
        self.assertEqual(calls, ["install", "tpu", "model"])


if __name__ == "__main__":
    unittest.main()

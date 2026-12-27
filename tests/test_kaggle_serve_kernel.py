"""Exercise Kaggle's generated serving setup without a GPU or network."""
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

KERNEL = Path(__file__).resolve().parents[1] / "crates/mr-core/src/lane/serve_kernel.py"


class StopAtServer(Exception):
    pass


class ServeSetupTest(unittest.TestCase):
    def run_setup(self, source):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            calls = []
            server_env = {}

            def run(args, **kwargs):
                calls.append(args)
                if args[0] == "curl":
                    Path(args[args.index("-o") + 1]).write_bytes(b"fixture")
                elif args[0] == "tar" and not source:
                    (root / "llama-server").touch()
                elif args[:2] == ["cmake", "--build"]:
                    binary = root / "llama-src/build/bin/llama-server"
                    binary.parent.mkdir(parents=True)
                    binary.touch()
                return subprocess.CompletedProcess(args, 0)

            def popen(args, **kwargs):
                server_env.update(kwargs["env"])
                raise StopAtServer

            settings = {"MR_MODEL_URL": "https://example.test/model.gguf", "MR_SERVE_DIR": tmp}
            if source:
                settings.update(MR_LLAMA_REPO="shan18/llama.cpp", MR_LLAMA_REF="fixture")
            with patch.dict(os.environ, settings, clear=True), patch("subprocess.run", side_effect=run), patch("subprocess.Popen", side_effect=popen):
                with self.assertRaises(StopAtServer):
                    runpy.run_path(str(KERNEL))
            return calls, server_env

    def test_release_uses_matching_cuda_assets_and_disables_pdl(self):
        calls, env = self.run_setup(False)
        downloads = [arg for call in calls if call[0] == "curl" for arg in call if "github.com/ggml-org/llama.cpp/releases" in arg]
        self.assertEqual(len(downloads), 2)
        self.assertTrue(all("cuda-12.8" in url for url in downloads))
        self.assertEqual(env["GGML_CUDA_PDL"], "0")

    def test_source_disables_vmm_and_keeps_its_toolkit_runtime(self):
        calls, env = self.run_setup(True)
        configure = next(call for call in calls if call[:2] == ["cmake", "-S"])
        self.assertIn("-DGGML_CUDA_NO_VMM=ON", configure)
        self.assertIn("-DCMAKE_CUDA_ARCHITECTURES=75", configure)
        self.assertFalse(any(call[0] == "tar" for call in calls))
        self.assertIn("/usr/local/cuda/lib64", env["LD_LIBRARY_PATH"])


if __name__ == "__main__":
    unittest.main()

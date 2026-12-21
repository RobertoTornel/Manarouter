"""Install a local release archive without invoking a real service manager."""
import hashlib
import io
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
PROGRAMS = ("mr", "manarouter-conductor", "manarouter-relay")


@unittest.skipUnless(platform.system() == "Linux", "prebuilt installer targets Linux")
class InstallerTests(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory(prefix="manarouter-installer-")
        self.addCleanup(fixture.cleanup)
        self.root = Path(fixture.name)
        self.archive = self.root / ("manarouter-linux-" + platform.machine() + ".tar.gz")
        self.log = self.root / "systemctl.log"
        fakebin = self.root / "fakebin"
        fakebin.mkdir()
        (self.root / "home").mkdir()
        self.env = {
            "PATH": f"{fakebin}:/usr/bin:/bin",
            "HOME": str(self.root / "home"),
            "MANAROUTER_INSTALL_DIR": str(self.root / "install"),
            "MANAROUTER_BIN_DIR": str(self.root / "bin"),
            "MANAROUTER_RELEASE_URL": "https://fixture.invalid/release",
            "FIXTURE_ASSETS": str(self.root),
            "FIXTURE_LOG": str(self.log),
        }
        commands = {
            "curl": """while [ "$#" -gt 0 ]; do
  case "$1" in
    https://fixture.invalid/release/*) name=${1##*/} ;;
    -o) shift; out=$1 ;;
  esac
  shift
done
exec cp "$FIXTURE_ASSETS/$name" "$out"
""",
            "systemctl": 'printf "%s\\n" "$*" >>"$FIXTURE_LOG"\n',
            "cargo": "exit 97\n",
            "git": "exit 97\n",
        }
        for name, script in commands.items():
            command = fakebin / name
            command.write_text("#!/bin/sh\nset -eu\n" + script)
            command.chmod(0o755)
        self.current = self.root / "install/current"

    def package(self, version):
        with tarfile.open(self.archive, "w:gz") as archive:
            files = {f"bin/{name}": b"#!/bin/sh\nexit 0\n" for name in PROGRAMS}
            files.update({"panel/index.html": b"<main>fixture</main>", "docs/index.md": version.encode()})
            for name, data in files.items():
                entry = tarfile.TarInfo(name)
                entry.mode = 0o755 if name.startswith("bin/") else 0o644
                entry.size = len(data)
                archive.addfile(entry, io.BytesIO(data))
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.archive.with_suffix(".gz.sha256").write_text(f"{digest}  {self.archive.name}\n")

    def install(self, *args):
        return subprocess.run(["bash", ROOT / "installer.sh", "--systemd-user", *args],
                              env=self.env, cwd=ROOT, timeout=20, text=True, capture_output=True)

    def test_release_switches_only_after_verification(self):
        self.package("first")
        installed = self.install("--no-start")
        self.assertEqual(installed.returncode, 0, installed.stderr)
        first = self.current.resolve()
        self.assertEqual((self.current / "docs/index.md").read_text(), "first")
        for program in PROGRAMS:
            self.assertTrue(os.access(self.root / "bin" / program, os.X_OK), program)
        self.assertNotRegex(self.log.read_text(), r"\b(enable|restart|start)\b")

        self.archive.write_bytes(self.archive.read_bytes() + b"bad download")
        refused = self.install()
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("failed checksum verification", refused.stderr)
        self.assertEqual(self.current.resolve(), first)

        self.package("second")
        upgraded = self.install()
        self.assertEqual(upgraded.returncode, 0, upgraded.stderr)
        self.assertNotEqual(self.current.resolve(), first)
        self.assert_service_pair()
        self.assertEqual((first / "docs/index.md").read_text(), "first")
        self.assertEqual((self.current / "docs/index.md").read_text(), "second")

    def test_source_checkout_build_option_is_not_supported(self):
        refused = self.install("--from-checkout")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("Unknown option: --from-checkout", refused.stderr)

    def test_service_units_respect_config_and_state_overrides(self):
        self.package("custom-paths")
        config = self.root / "fixture-config"
        state = self.root / "fixture-state"
        self.env["MANAROUTER_CONFIG_DIR"] = str(config)
        self.env["MANAROUTER_STATE_DIR"] = str(state)
        installed = self.install("--no-start")
        self.assertEqual(installed.returncode, 0, installed.stderr)
        units = self.root / "home/.config/systemd/user"
        for service in ("manarouter-conductor", "manarouter-relay"):
            unit = (units / (service + ".service")).read_text()
            self.assertIn(f"Environment=MANAROUTER_CONFIG_DIR={config}\n", unit)
            self.assertIn(f"Environment=MANAROUTER_STATE_DIR={state}\n", unit)

    def assert_service_pair(self):
        units = self.root / "home/.config/systemd/user"
        conductor = "manarouter-conductor.service"
        relay = "manarouter-relay.service"
        for unit, other in [(conductor, relay), (relay, conductor)]:
            config = (units / unit).read_text()
            self.assertNotIn(other, config)
            self.assertIn("Restart=always", config)
        subprocess.run(["python3", ROOT / "scripts/check-systemd-cycle.py", units], check=True)
        self.assertIn(f"--user restart {conductor} {relay}", self.log.read_text())


if __name__ == "__main__":
    unittest.main(verbosity=2)

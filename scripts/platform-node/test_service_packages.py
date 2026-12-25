"""Exercise distribution packaging and launcher routing without starting a service."""

import hashlib
import importlib.util
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch


HERE = Path(__file__).resolve().parent


def load(name, relative_path):
    spec = importlib.util.spec_from_file_location(name, HERE / relative_path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


package = load("package", "package-services.py")
cli = load("cli", "service-packages/cli.py")


class ServicePackages(unittest.TestCase):
    def test_checked_archives_use_independent_versions_and_include_notices(self):
        versions = {"compute-scheduler": "1.2.3", "compute-node": "2.3.4"}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            args = ["package-services.py", "--date", "20260101", "--output", str(root)]
            for name in versions:
                # The packager reads only the ELF header and never runs its inputs.
                data = b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00" + name.encode()
                (root / name).write_bytes(data)
                (root / (name + ".sha256")).write_text(
                    f"{hashlib.sha256(data).hexdigest()}  {name}\n", encoding="ascii"
                )
                role = name.removeprefix("compute-")
                args.extend([f"--{role}-binary", str(root / name)])
            with patch.object(package, "workspace_versions", return_value=versions), patch.object(sys, "argv", args):
                package.main()
                with self.assertRaises(FileExistsError):
                    package.main()
                (root / "compute-node").write_bytes(b"changed")
                with self.assertRaisesRegex(ValueError, "checksum mismatch"):
                    package.main()
            for name, version in versions.items():
                folder = f"{name}-{version}"
                archive = root / f"{folder}-linux-x86_64-20260101.tar.gz"
                with tarfile.open(archive, "r:gz") as bundle:
                    def member(path):
                        return bundle.extractfile(f"{folder}/{path}").read()

                    info = json.loads(member("BUILD-INFO.json"))
                    self.assertEqual((info["program"], info["package_version"]), (name, version))
                    self.assertEqual(member("LICENSE"), (package.ROOT / "LICENSE").read_bytes())
                    self.assertEqual(bundle.getmember(f"{folder}/install.sh").mode, 0o755)
                    if name == "compute-node":
                        self.assertIn(b"MIT License", member("licenses/dsh-loop-detector-LICENSE.txt"))
                    else:
                        self.assertIn(b"gateway", member("systemd/compute-experience-gateway.service"))
                        self.assertEqual(json.loads(member("scheduler.example.json"))["model_registration"], "manual")
                        self.assertTrue(member("publish-model-source.py"))

    def test_service_commands_select_their_own_units(self):
        with patch.object(cli.subprocess, "run") as run:
            run.return_value.returncode = 0
            cli.manage_service(["status", "--gateway"], "compute-scheduler")
            run.assert_called_with(
                ["systemctl", "--user", "status", "compute-experience-gateway.service", "--no-pager"],
                check=False,
            )
            cli.manage_service(["start", "--connection"], "compute-node")
            run.assert_called_with(["systemctl", "--user", "start", "compute-node-connect.service"], check=False)
            with self.assertRaises(ValueError):
                cli.manage_service(["start", "--gateway"], "compute-node")


if __name__ == "__main__":
    unittest.main()

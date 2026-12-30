"""Exercise the Linux filesystem and CLI adapter without GPUs, inference or services."""

import io
import json
import os
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

if __package__:
    from . import setup_lab as lab
else:
    import setup_lab as lab


A = "GPU-12345678-1234-1234-1234-123456789abc"
B = "GPU-12345678-1234-1234-1234-123456789def"
ELF = b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00"


class ArgsTest(unittest.TestCase):
    def test_environment_and_arguments(self):
        values = {"bin": "/bin/example", "gpu_uuid": A, "data_dir": "/lab/data",
                  "config_home": "/lab/config"}
        with patch.dict(os.environ, {"COMPUTE_NODE_DATA_DIR": "/other", "CREDENTIAL": "secret"}):
            env = lab.node_env(values)
        self.assertNotIn("CREDENTIAL", env)
        self.assertEqual(env["XDG_CONFIG_HOME"], "/lab/config")
        self.assertEqual(env["COMPUTE_NODE_DATA_DIR"], "/lab/data")
        self.assertEqual(env["THESIS_GPU_UUID"], A)
        self.assertEqual(env["CUDA_VISIBLE_DEVICES"], A)
        self.assertEqual(lab.node_command(values, "serve"), ["/bin/example", "serve", "--data-dir", "/lab/data"])
        self.assertEqual(lab.node_command(values, "plan", "list"),
                         ["/bin/example", "plan", "list", "--data-dir", "/lab/data", "--json"])

    def test_gpu_selection(self):
        with patch.object(lab.subprocess, "run") as run:
            run.return_value.stdout = f"7, {B.upper()}\n0, {A}\n"
            self.assertEqual(lab.gpu_map(), {0: A, 7: B})
            for answer in (f"0, {A}\n0, {B}", f"0, {A}\n1, {A.upper()}", "1, broken", "0, GPU-short"):
                run.return_value.stdout = answer
                with self.assertRaises(ValueError):
                    lab.gpu_map()


@unittest.skipUnless(sys.platform == "linux", "Linux node filesystem")
class SetupTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.home = self.base / "lab"
        self.binary = self.base / "compute-node"
        self.binary.write_bytes(ELF)
        self.binary.chmod(0o700)
        self.model = self.base / "test.gguf"
        self.model.write_bytes(b"GGUFsample")
        self.runtime = self.base / "rt"
        self.runtime.mkdir(mode=0o700)
        for filename in ("llama-server", "llama-fit-params", "libdemo.so.1"):
            (self.runtime / filename).write_bytes(ELF)
        (self.runtime / "libdemo.so").symlink_to("libdemo.so.1")
        self.plans = self.home / "data/model-plans"
        mock = patch.object(lab.subprocess, "run", side_effect=self.simulate)
        self.run = mock.start()
        self.addCleanup(mock.stop)

    def simulate(self, command, **kwargs):
        if command[0] == "nvidia-smi":
            return SimpleNamespace(stdout=f"1, {B}\n0, {A}\n")
        self.assertEqual(command, [str(self.binary), "init", "--data-dir", str(self.home / "data"), "--json"])
        self.assertEqual(kwargs["env"]["THESIS_GPU_UUID"], A)
        config = self.home / "config/compute-node/config.json"
        state = self.home / "data"
        paths = {"config": config, "state": state, "models": state / "Content/Models",
                 "environments": state / "Content/Environments", "logs": state / "logs",
                 "runtime": state / "run", "socket": state / "run/control.sock"}
        for directory in (config.parent, paths["models"], paths["environments"], paths["logs"], paths["runtime"]):
            directory.mkdir(mode=0o700, parents=True)
        config.write_text(json.dumps({"schema_version": 1, "data_dir": str(state)}))
        return SimpleNamespace(stdout=json.dumps({"paths": paths}, default=str).encode())

    def invoke(self, action, *args, code=0):
        output = io.StringIO()
        with redirect_stderr(output), redirect_stdout(output):
            result = lab.main([action, "--home", str(self.home), *map(str, args)])
        self.assertEqual(result, code, output.getvalue())
        self.assertNotIn(A, output.getvalue())

    def init(self, **kwargs):
        self.invoke("init", "--bin", self.binary, "--gpu", "0", **kwargs)

    def add(self, *args, name="qwen", **kwargs):
        self.invoke("add", "--name", name, "--model", self.model, "--runtime", self.runtime, *args, **kwargs)

    def test_init_and_serve_are_pinned_to_uuid(self):
        self.init()
        cfg = lab.load_lab(self.home)
        self.assertEqual(cfg["gpu_uuid"], A)
        self.assertEqual(stat.S_IMODE((self.home / "lab.json").stat().st_mode), 0o600)
        self.init(code=1)
        self.assertEqual(cfg, lab.load_lab(self.home))
        with patch.object(lab.os, "execve") as execute:
            with patch.object(lab, "gpu_map", return_value={1: A, 0: B}):
                self.invoke("serve")
            execute.assert_called_once_with(str(self.binary), lab.node_command(cfg, "serve"), lab.node_env(cfg))
            with patch.object(lab, "gpu_map", return_value={0: B}):
                self.invoke("serve", code=1)
            execute.assert_called_once()

    def test_auto_and_manual_preserve_sources(self):
        self.init()
        original = (self.runtime / "llama-server").stat()
        self.add()
        plan = json.loads((self.plans / "qwen.json").read_text())
        self.assertEqual(plan["gpu_uuid"], A)
        self.assertEqual((plan["max_gpus"], plan["parallel_slots"]), (1, 1))
        self.assertEqual(plan["resource_mode"], "auto")
        self.assertEqual(len(plan["runtime_files"]), 4)
        self.assertEqual(original.st_mode, (self.runtime / "llama-server").stat().st_mode)
        self.assertEqual(self.model.read_bytes(), b"GGUFsample")
        self.assertNotEqual(self.model.stat().st_ino, (self.home / "data/Content/Models/qwen.gguf").stat().st_ino)
        self.add("--vram-mib", "512", code=1)
        self.assertEqual(plan, json.loads((self.plans / "qwen.json").read_text()))
        (self.runtime / "llama-fit-params").unlink()
        self.add(name="two", code=1)
        self.add("--vram-mib", 512, name="two")
        other = json.loads((self.plans / "two.json").read_text())
        self.assertEqual((other["resource_mode"], other["memory_mib"], other["vram_mib"]), ("manual", 4096, 512))

    def test_reject_other_installation_and_config_redirection(self):
        self.home.mkdir(mode=0o700)
        sentinel = self.home / "existing"
        sentinel.write_text("private")
        self.init(code=1)
        self.assertEqual(sentinel.read_text(), "private")
        self.home = self.base / "clean"
        self.init()
        config = self.home / "lab.json"
        data = json.loads(config.read_text())
        data["paths"]["models"] = str(sentinel.parent)
        config.write_text(json.dumps(data))
        self.add(code=1)
        self.assertEqual(list(sentinel.parent.iterdir()), [sentinel])

    def test_reject_symlinks_and_loose_permissions(self):
        self.home.symlink_to(self.base)
        self.init(code=1)
        self.home.unlink()
        self.init()
        self.home.chmod(0o755)
        self.add(code=1)
        self.home.chmod(0o700)
        (self.runtime / "libother.so").symlink_to(self.binary)
        self.add(code=1)
        self.assertEqual(list(self.plans.iterdir()), [])

    def test_reject_invalid_artifacts_and_incorrect_pin(self):
        self.init()
        self.add(name="../bad", code=1)
        self.add("--vram-mib", 0, code=1)
        self.add("--model-sha256", "0" * 64, code=1)
        self.model.write_bytes(b"invalid")
        self.add(code=1)
        self.assertEqual(list(self.plans.iterdir()), [])
        (self.plans / "bad.json").write_text(json.dumps({"gpu_uuid": B, "max_gpus": 1}))
        (self.plans / "bad.json").chmod(0o600)
        with patch.object(lab.os, "execve") as execute:
            self.invoke("serve", code=1)
            execute.assert_not_called()

    def test_partial_install_rolls_back_without_overwriting(self):
        self.init()
        publish = lab.publish
        plan_path = self.plans / "qwen.json"
        def conflict(source, dest):
            if dest == plan_path:
                dest.write_text("untouched")
            publish(source, dest)
        with patch.object(lab, "publish", side_effect=conflict):
            self.add(code=1)
        self.assertEqual(plan_path.read_text(), "untouched")
        for sub in ("Models", "Environments"):
            self.assertEqual(list((self.home / "data/Content" / sub).iterdir()), [])


if __name__ == "__main__":
    unittest.main()

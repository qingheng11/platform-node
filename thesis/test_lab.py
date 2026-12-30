"""Offline checks for private credentials and calibrated single-GPU memory profiles."""
import json
from pathlib import Path
import stat
import sys
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import lab, worker
else:
    import lab, worker


@unittest.skipUnless(sys.platform == "linux", "Linux file permissions")
class LabTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_private_ephemeral_credentials(self):
        out = self.root / "lab-pass.json"
        with lab.credentials({"student1":"test"}, out):
            self.assertEqual(json.loads(out.read_text()), {"student1":"test"})
            self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o600)
            with self.assertRaises(FileExistsError), lab.credentials({}, out):
                self.fail("Should never overwrite")
        self.assertFalse(out.exists())

    def test_leave_replacement_untouched(self):
        out = self.root / "generated"
        other = self.root / "other"
        other.write_text("unrelated")
        with lab.credentials({}, out):
            other.replace(out)
        self.assertEqual(out.read_text(), "unrelated")

    def test_budget_survives_only_identical_plan(self):
        folder = self.root / "model-plans"
        folder.mkdir()
        path = folder / "small.json"
        spec = dict(gpu_uuid="pin", max_gpus=1, context_tokens=1024)
        path.write_text(json.dumps(spec))
        path.chmod(0o600)
        details = {"gpu_uuid":"pin", "paths":{"state":str(self.root)}}
        with patch.object(worker.setup_lab, "load_lab", return_value=details), \
             patch.object(worker.LocalNode, "snapshot", return_value=({}, {})), \
             patch.object(worker.LocalNode, "_call", return_value={"plan_assets":{"small":True}}):
            a = worker.LocalNode(self.root)
            self.assertEqual(a.required, {})
            a.required["small"] = 3000
            a.calibrate()
            self.assertEqual(worker.LocalNode(self.root).required, {"small":3000})
            spec["context_tokens"] = 2048
            path.write_text(json.dumps(spec))
            self.assertEqual(worker.LocalNode(self.root).required, {})
            spec["gpu_uuid"] = "wrong"
            path.write_text(json.dumps(spec))
            with self.assertRaises(ValueError):
                worker.LocalNode(self.root)

    def test_reject_other_gpu_and_unknown_inference_receipt(self):
        node = worker.LocalNode.__new__(worker.LocalNode)
        node.models, node.pin, node.required = ["m"], "pinned", {}
        with patch.object(node, "_call", return_value={"placement":{"gpus":[{"gpu_uuid":"other"}]}}):
            with self.assertRaises(ValueError):
                node.estimate("m")
            self.assertFalse(node.required)
        with patch.object(node, "_call", return_value={"task_id":"different"}):
            with self.assertRaisesRegex(ValueError, "unknown"):
                node.infer("m", "mine", "test")


if __name__ == "__main__":
    unittest.main()

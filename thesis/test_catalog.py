"""Catalog integration using a temporary private Linux lab and synthetic GGUF metadata."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
import struct
import sys
import unittest
from unittest.mock import patch

from thesis import catalog, test_setup_lab


def text(value):
    raw = value.encode("utf-8")
    return struct.pack("<Q", len(raw)) + raw


def gguf(kind=7, extra=()):
    pairs = [
        ("general.name", 8, text("Qwen3 0.6B Instruct")),
        ("general.basename", 8, text("Qwen3")),
        ("tokenizer.ggml.tokens", 9, struct.pack("<IQ", 8, 2) + text("词") + text("a")),
        ("tokenizer.ggml.scores", 9, struct.pack("<IQff", 6, 2, 0.0, 1.0)),
        ("general.size_label", 8, text("0.6B")),
        ("general.file_type", 4, struct.pack("<I", kind)),
        *extra,
    ]
    header = struct.pack("<4sIQQ", b"GGUF", 3, 1, len(pairs))
    metadata = b"".join(text(k) + struct.pack("<I", t) + v for k, t, v in pairs)
    return header + metadata + bytes(128)


@unittest.skipUnless(sys.platform == "linux", "Linux filesystem required")
class CatalogTest(unittest.TestCase):
    def setUp(self):
        setup = test_setup_lab.SetupTest()
        self.addCleanup(setup.doCleanups)
        setup.setUp()
        setup.init()
        setup.model.write_bytes(gguf())
        setup.add("--variant", "Q8_0")
        self.home = setup.home
        self.cat = catalog.Catalog(self.home)
        self.file = self.cat.imports / "model.gguf"
        self.file.write_bytes(gguf(15))
        self.runtime = "local-qwen"
        self.plan = self.cat.plans / "new.json"

    def add(self, **kwargs):
        params = dict(filename=self.file.name, name="new", display_name="  示例模型  ",
                      variant="Q4_K_M", runtime_id=self.runtime)
        return self.cat.import_model(**dict(params, **kwargs))

    def test_scan_metadata_and_validated_shared_runtime(self):
        original = self.cat.list_models()[0]
        self.assertEqual((original["display_name"], original["variant"]), ("Qwen3-0.6B", "Q8_0"))
        self.assertEqual(self.cat.scan(), [dict(filename=self.file.name, display_name="Qwen3-0.6B",
                                               variant="Q4_K_M", error=None, size_bytes=self.file.stat().st_size)])
        runtime = self.cat.runtimes()[0]
        self.assertEqual(runtime["files"], 4)
        self.assertTrue(runtime["automatic"])
        before = self.cat.plans / "qwen.json"
        previous = before.read_bytes()
        updated = []
        checksum = hashlib.sha256(self.file.read_bytes()).hexdigest()
        result = self.add(sha256=checksum, progress=lambda n, total: updated.append(n == total),
                          context_tokens=3072, output_tokens=123,
                          refresh=lambda: self.assertEqual(len(self.cat.list_models()), 2))
        self.assertEqual((result["display_name"], result["sha256"]), ("示例模型", checksum))
        self.assertTrue(updated[-1])
        self.assertEqual(before.read_bytes(), previous)
        env = self.cat.runtimes()
        self.assertEqual(env, [dict(runtime, models=["new", "qwen"])])
        self.assertEqual(list(self.cat.environments.iterdir()), [self.cat.environments / self.runtime])
        spec = json.loads(self.plan.read_bytes())
        self.assertNotIn("display_name", spec)
        self.assertEqual(spec["runtime_files"], json.loads(previous)["runtime_files"])
        self.assertEqual((spec["runtime_id"], spec["parallel_slots"], spec["max_gpus"],
                          spec["context_tokens"], spec["output_tokens"]), (self.runtime, 1, 1, 3072, 123))
        self.assertEqual((self.cat.models / "new.gguf").read_bytes(), self.file.read_bytes())
        with self.assertRaises(ValueError):
            self.add()

    def test_rename_hide_archive_restore_with_restart(self):
        with self.assertRaises(ValueError):
            self.cat.set_enabled("qwen", False)
        self.add()
        original = self.plan.read_bytes()
        self.cat.rename("new", "New name")
        self.assertEqual(original, self.plan.read_bytes())
        with self.assertRaises(ValueError):
            self.cat.set_archived("new", True)
        self.cat.set_enabled("new", False)
        self.assertFalse(self.plan.exists())
        row = self.cat.set_archived("new", True)
        self.assertTrue(row["archived"])
        self.assertFalse(row["enabled"])
        self.assertTrue((self.cat.models / "new.gguf").exists())
        other = catalog.Catalog(self.home)
        self.assertIn(row, other.list_models())
        with self.assertRaises(ValueError):
            other.set_enabled("new", True)
        self.assertFalse(other.set_archived("new", False)["enabled"])
        row = other.set_enabled("new", True)
        self.assertEqual((row["display_name"], row["enabled"]), ("New name", True))
        self.assertEqual(self.plan.read_bytes(), original)

    def test_refresh_failure_restores_published_state(self):
        def reject():
            raise ValueError("node rollback")

        with self.assertRaisesRegex(ValueError, "node rollback"):
            self.add(refresh=reject)
        self.assertFalse(any(path.exists() for path in self.cat._import_targets("new")))
        self.add()
        with self.assertRaisesRegex(ValueError, "node rollback"):
            self.cat.set_enabled("new", False, refresh=reject)
        self.assertTrue(self.plan.is_file())
        self.cat.set_enabled("new", False)
        with self.assertRaisesRegex(ValueError, "node rollback"):
            self.cat.set_enabled("new", True, refresh=reject)
        self.assertFalse(self.plan.exists())
        self.assertTrue((self.cat.disabled / "new.json").is_file())
        (self.cat.models / "new.gguf").write_bytes(gguf(18))
        with self.assertRaisesRegex(ValueError, "SHA256"):
            self.cat.set_enabled("new", True)
        self.assertFalse(self.plan.exists())

    def test_startup_recovers_interrupted_import(self):
        def fail():
            raise KeyboardInterrupt()

        with patch.object(self.cat, "_recover"), self.assertRaises(KeyboardInterrupt):
            self.add(refresh=fail)
        self.assertTrue(self.cat.journal.exists())
        recovered = catalog.Catalog(self.home)
        self.assertEqual([m["name"] for m in recovered.list_models()], ["qwen"])
        self.assertFalse(any(path.exists() for path in recovered._import_targets("new")))
        self.assertTrue(self.file.exists())

    def test_bad_input_cannot_publish(self):
        bad = [dict(variant="Q8_0"), dict(filename="../model.gguf"), dict(runtime_id="local-other"),
               dict(name=".gguf"), dict(name="../new"), dict(display_name="\t"), dict(name="qwen"),
               dict(display_name="x" * 97), dict(sha256="a" * 64), dict(sha256="invalid"),
               dict(output_tokens=1024, context_tokens=1024), dict(context_tokens=65536)]
        for params in bad:
            with self.subTest(params=params), self.assertRaises(ValueError):
                self.add(**params)
            self.assertFalse(self.plan.exists())
        (self.cat.environments / self.runtime / "libdemo.so.1").write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "SHA256"):
            self.add()
        self.assertFalse(self.plan.exists())

    def test_scan_ignores_hidden_files_and_rejects_unsafe_inputs(self):
        for filename, body in [("truncated.gguf", gguf()[:40]), ("wrong.gguf", bytes(200)),
                               ("split.gguf", gguf(extra=[("split.count", 2, struct.pack("<H", 2))])),
                               ("filename-00001-of-00002.gguf", gguf()),
                               ("huge.gguf", gguf(extra=[("a", 8, struct.pack("<Q", 2**63))])),
                               ("array.gguf", gguf(extra=[("a", 9, struct.pack("<IQ", 8, 2**63))])),
                               (".hidden.gguf", gguf()), ("not.gguf.txt", gguf())]:
            (self.cat.imports / filename).write_bytes(body)
        os.mkfifo(self.cat.imports / "pipe.gguf")
        (self.cat.imports / "linked.gguf").symlink_to(self.file)
        rows = self.cat.scan()
        self.assertEqual(len(rows), 9)
        self.assertEqual([r["filename"] for r in rows if r["error"] is None], [self.file.name])
        for path in ("linked.gguf", "pipe.gguf", ".hidden.gguf", "split.gguf", "not.gguf.txt"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                self.add(filename=path)
        os.link(self.file, self.cat.imports / "hard.gguf")
        with self.assertRaises(ValueError):
            self.add()

    def test_parallel_import_publishes_once(self):
        with ThreadPoolExecutor(max_workers=2) as pool:
            jobs = [pool.submit(self.add) for _ in range(2)]
        self.assertEqual(sum(job.exception() is None for job in jobs), 1)
        self.assertEqual(len(self.cat.list_models()), 2)

    def test_catalog_queries_skip_heavy_hashing(self):
        with patch.object(catalog, "_digest", side_effect=AssertionError):
            self.cat.scan()
            self.cat.runtimes()
            self.cat.list_models()
            self.cat.inventory()
            self.cat.rename("qwen", "New name")

    def archive_new(self):
        digest = self.add()["sha256"]
        self.cat.set_enabled("new", False)
        self.cat.set_archived("new", True)
        return self.cat.models / "new.gguf", digest

    def test_purge_exclusive_copy_preserves_metadata_runtime_and_inbox(self):
        path, digest = self.archive_new()
        rows, disk = self.cat.inventory()
        self.assertEqual(disk["models_bytes"], sum(m["size_bytes"] for m in rows))
        self.assertEqual(disk["reclaimable_bytes"], self.file.stat().st_size)
        self.assertGreater(disk["total_bytes"], 0)
        before = self.cat.runtimes()
        with self.assertRaises(ValueError):
            self.cat.purge("new", "wrong", digest, lambda: None)
        with self.assertRaisesRegex(ValueError, "SHA256"):
            self.cat.purge("new", "new", "0" * 64, lambda: None)
        with self.assertRaisesRegex(ValueError, "归档"):
            self.cat.purge("qwen", "qwen", digest, lambda: None)
        self.assertEqual(path.read_bytes(), self.file.read_bytes())
        self.cat.purge("new", "new", digest, lambda: None)
        self.assertFalse(path.exists())
        self.assertTrue(self.file.is_file())
        self.assertEqual(before, self.cat.runtimes())
        rows, disk = catalog.Catalog(self.home).inventory()
        self.assertEqual(disk["reclaimable_bytes"], 0)
        removed = next(row for row in rows if row["name"] == "new")
        self.assertTrue(removed["archived"])
        self.assertFalse(removed["purgeable"])
        self.assertEqual((removed["size_bytes"], removed["display_name"]), (0, "示例模型"))
        with self.assertRaisesRegex(ValueError, "重新导入"):
            self.cat.set_archived("new", False)
        with self.assertRaises(ValueError):
            self.add()

    def test_purge_refuses_shared_or_replaced_artifacts(self):
        path, digest = self.archive_new()
        other = self.cat.disabled / "shared.json"
        spec = json.loads((self.cat.archived / "new.json").read_bytes())
        other.write_text(json.dumps(dict(spec, model_id="shared")))
        other.chmod(0o600)
        rows, disk = self.cat.inventory()
        self.assertEqual(disk["reclaimable_bytes"], 0)
        self.assertEqual(disk["models_bytes"], sum(m["size_bytes"] for m in rows if m["name"] != "shared"))
        with self.assertRaisesRegex(ValueError, "引用"):
            self.cat.purge("new", "new", digest, lambda: None)
        other.unlink()
        saved = path.with_suffix(".copy")
        path.rename(saved)
        for link in (os.link, os.symlink):
            link(saved, path)
            self.assertEqual(self.cat.inventory()[1]["reclaimable_bytes"], 0)
            with self.assertRaises((ValueError, OSError)):
                self.cat.purge("new", "new", digest, lambda: None)
            path.unlink()
        self.assertEqual(saved.read_bytes(), self.file.read_bytes())
        path.write_bytes(gguf())
        with self.assertRaisesRegex(ValueError, "SHA256"):
            self.cat.purge("new", "new", digest, lambda: None)
        self.assertEqual(path.read_bytes(), gguf())
        path.write_bytes(saved.read_bytes())
        with self.assertRaisesRegex(ValueError, "变化"):
            self.cat.purge("new", "new", digest, lambda: None, lambda *_: saved.replace(path))
        self.assertEqual(path.read_bytes(), self.file.read_bytes())

    def test_interrupted_purge_restores_only_the_original_copy(self):
        path, digest = self.archive_new()

        def denied():
            raise ValueError("权限变更")

        with self.assertRaisesRegex(ValueError, "权限变更"):
            self.cat.purge("new", "new", digest, denied)
        self.assertEqual(path.read_bytes(), self.file.read_bytes())
        with patch.object(self.cat, "_recover"), self.assertRaises(ValueError):
            self.cat.purge("new", "new", digest, denied)
        self.assertFalse(path.exists())
        recovered = catalog.Catalog(self.home)
        self.assertFalse(recovered.journal.exists())
        self.assertEqual(path.read_bytes(), self.file.read_bytes())

    def test_scan_cache_invalidated_and_import_rechecks_actual_header(self):
        with patch.object(catalog, "inspect_gguf", wraps=catalog.inspect_gguf) as inspect:
            self.cat.scan()
            self.cat.scan()
            self.assertEqual(inspect.call_count, 1)
            self.file.write_bytes(gguf(18))
            self.assertEqual(self.cat.scan()[0]["variant"], "Q6_K")
            self.assertEqual(inspect.call_count, 2)
        with self.assertRaisesRegex(ValueError, "量化"):
            self.add()
        self.assertFalse(self.plan.exists())

    def test_runtime_executable_required_and_manual_plan_can_return(self):
        self.add()
        self.cat.set_enabled("new", False)
        runtime = self.cat.environments / self.runtime
        fitter = runtime / "llama-fit-params"
        fitter.chmod(0o600)
        self.assertFalse(self.cat.runtimes()[0]["automatic"])
        with self.assertRaisesRegex(ValueError, "不可执行"):
            self.cat.set_enabled("new", True)
        # A pre-existing manual plan may use an older runtime without a fitter.
        fitter.unlink()
        for path in (self.cat.plans / "qwen.json", self.cat.disabled / "new.json"):
            plan = json.loads(path.read_bytes())
            plan["runtime_files"].pop(fitter.name)
            plan.update(resource_mode="manual", vram_mib=1024, memory_mib=4096)
            path.write_text(json.dumps(plan))
        self.assertTrue(self.cat.set_enabled("new", True)["enabled"])
        with self.assertRaisesRegex(ValueError, "显存自动评估"):
            self.add(name="other")


if __name__ == "__main__":
    unittest.main()

"""Live catalog API over an isolated lab and simulated worker; no sockets or GPU."""
import asyncio
import hashlib
from contextlib import contextmanager
from io import BytesIO
import json
from pathlib import Path
import sys
import tempfile
from threading import Event
import unittest
from unittest.mock import patch

from thesis import catalog, download, resources, test_catalog, test_platform
from thesis.demo_engine import DemoNode

URL = "https://modelscope.cn/models/lab/experiment/resolve/master/demo.gguf"
DATA = test_catalog.gguf()
SHA = hashlib.sha256(DATA).hexdigest()


@contextmanager
def remote(*args):
    block = BytesIO(DATA)
    block.getheader = lambda name: str(len(DATA))
    yield block


class DownloadTest(unittest.TestCase):
    def test_restricted_hosts_and_explicit_paths(self):
        self.assertEqual(download.address(URL)[0], "modelscope.cn")
        self.assertEqual(download.address("https://huggingface.co/a/b/resolve/main/model.gguf?download=true")[0],
                         "huggingface.co")
        for url in ("http://modelscope.cn", URL.replace("cn/", "cn.invalid/"), URL.replace("cn/", "cn:4040/"),
                    URL.replace("lab/", "../"), URL + "#access", URL + "?secret", URL.replace("https://", "https://x@")):
            with self.assertRaises(ValueError):
                download.validate(url, "foo.gguf", SHA)
        for url in ("https://evil.test", "https://localhost", "https://nothuggingface.co"):
            with self.assertRaises(ValueError):
                download.address(url, initial=False)
        for ip in ("127.0.0.1", "::1", "192.168.0.1", "169.254.169.254", "224.0.0.1", "::ffff:10.1.1.2"):
            self.assertFalse(download.public_ip(ip))
        for filename in ("../model.gguf", ".hidden.gguf", "model.exe", "a/b.gguf"):
            with self.assertRaises(ValueError):
                download.validate(URL, filename, SHA)

    @unittest.skipUnless(sys.platform == "linux", "Linux file transfer")
    def test_verified_publication_and_cancel(self):
        with tempfile.TemporaryDirectory() as folder, patch.object(download, "remote", remote):
            inbox = Path(folder)
            cancel = Event()
            def fetch(sha, progress=lambda *_: None):
                download.fetch(inbox, URL, "m.gguf", sha, progress, cancel, lambda: None)
            with self.assertRaisesRegex(ValueError, "SHA256"):
                fetch("0" * 64)
            with self.assertRaisesRegex(ValueError, "取消"):
                fetch(SHA, lambda *_: cancel.set())
            self.assertFalse(list(inbox.iterdir()))
            cancel.clear()
            fetch(SHA)
            with self.assertRaisesRegex(ValueError, "同名"):
                fetch(SHA)
            self.assertEqual((inbox / "m.gguf").read_bytes(), DATA)


@unittest.skipUnless(test_platform.HAS_API and sys.platform == "linux", "Linux HTTP stack required")
class ResourceTest(unittest.IsolatedAsyncioTestCase):
    request = test_platform.PlatformTest.request
    client = test_platform.PlatformTest.client
    login = test_platform.PlatformTest.login
    provision = test_platform.PlatformTest.provision
    activate = test_platform.PlatformTest.activate
    finished = test_platform.PlatformTest.finished

    def setUp(self):
        setup = test_catalog.CatalogTest()
        self.addCleanup(setup.doCleanups)
        setup.setUp()
        self.cat = setup.cat
        self.db = test_platform.Store(setup.home / "platform-data/lab.sqlite3")
        self.addCleanup(self.db.close)
        self.db.bootstrap(test_platform.ADMIN, test_platform.INITIAL)
        self.node = DemoNode()
        self.node._service_s = 0
        def refresh(home):
            node = self.node
            node.models = [p.stem for p in self.cat.plans.glob("*.json")]
            node.required = dict.fromkeys(node.models, 750)
            node._load_ms = dict.fromkeys(node.models, 2)
            node.calibrate = lambda: None
            return node
        mock = patch.object(resources, "LocalNode", side_effect=refresh)
        mock.start()
        self.addCleanup(mock.stop)
        self.engine = test_platform.Engine(refresh(setup.home), store=self.db)
        self.addCleanup(self.engine.close)
        self.manager = resources.Resources(setup.home, self.cat, self.engine)
        self.addCleanup(self.manager.close)
        self.app = test_platform.create_app(self.engine, self.db, test_platform.ORIGIN, resources=self.manager)
        self.admin, self.member = self.client(), self.client()

    async def outcome(self, expected="succeeded"):
        await asyncio.to_thread(self.manager.thread.join, 3)
        self.assertFalse(self.manager.thread.is_alive())
        self.assertEqual(self.manager.job["state"], expected, self.manager.job["message"])

    async def test_trial_summary_is_admin_only_and_distinct_from_live_metrics(self):
        await self.activate()
        path = self.manager.home / "trial-summary.json"
        self.assertEqual(await self.request(self.admin, "admin/trials"), {})
        path.write_text(json.dumps(dict(schema=1, source="simulation")))
        path.chmod(0o600)
        await self.request(self.admin, "admin/trials", denied=True)
        path.write_text(json.dumps(dict(schema=1, source="measurement", rounds=3)))
        await self.request(self.member, "admin/trials", denied=True)
        self.assertEqual((await self.request(self.admin, "admin/trials"))["rounds"], 3)
        self.assertEqual((await self.request(self.admin, "admin/tasks"))["total"], 0)

    async def test_admin_controls_and_no_prompt_disclosure(self):
        await self.activate()
        payload = dict(filename="model.gguf", name="new", display_name="New", variant="Q4_K_M", runtime="local-qwen")
        file = dict(filename="file.gguf", url=URL, sha256=SHA)
        for path, body in [("catalog",None), ("import",payload), ("download",file), ("download/cancel",{}),
                           ("catalog",dict(action="disable",name="qwen"))]:
            resp = await self.request(self.member, "admin/" + path, body, denied=True)
            self.assertEqual(resp.status_code, 403)
        with patch.object(download, "remote", remote):
            await self.request(self.admin, "admin/download", file)
            await self.outcome()
        listing = await self.request(self.admin, "admin/catalog")
        self.assertEqual([r["filename"] for r in listing["imports"]], ["file.gguf", "model.gguf"])
        self.assertNotIn(URL, json.dumps(listing))
        await self.request(self.admin, "admin/import", payload)
        await self.outcome()
        state = await self.request(self.member, "status")
        self.assertEqual(state["labels"]["new"], {"display_name":"New","variant":"Q4_K_M"})
        self.assertNotIn("runtime_id", str(state))
        async def change(action, denied=False, **extra):
            return await self.request(self.admin, "admin/catalog", dict(name="new", action=action, **extra), denied=denied)
        await change("edit", display_name="另一个模型")
        await self.request(self.member,"tasks",dict(model="new",prompt="check"))
        await self.finished(self.member)
        await change("disable",denied=True)
        await self.request(self.admin, "models", dict(model="new",action="unload"))
        await self.finished(self.admin,kind="unload")
        await change("disable")
        await self.request(self.member,"tasks",dict(model="new",prompt="check"),denied=True)
        self.assertEqual((await self.request(self.member,"history"))["labels"]["new"]["display_name"], "另一个模型")
        await change("archive")
        await change("restore")
        await change("enable")
        await self.outcome()
        self.assertIn("new", self.engine.node.models)
        await self.request(self.admin, "admin/import", payload)
        await self.outcome("failed")
        self.assertNotIn("new", self.engine.catalog_changes)

    async def test_purge_requires_admin_confirmation_and_checks_resident_models(self):
        await self.activate()
        payload = dict(filename="model.gguf", name="new", display_name="New", variant="Q4_K_M", runtime="local-qwen")
        await self.request(self.admin, "admin/import", payload)
        await self.outcome()
        for action in ("disable", "archive"):
            await self.request(self.admin, "admin/catalog", dict(name="new", action=action))
        listing = await self.request(self.admin, "admin/catalog")
        row = next(m for m in listing["models"] if m["name"] == "new")
        self.assertTrue(row["purgeable"])
        self.assertEqual(listing["disk"]["imports_bytes"], row["size_bytes"])
        body = dict(action="purge", name="new", confirm_name="new", sha256=row["sha256"])
        await self.request(self.member, "admin/catalog", body, denied=True)
        await self.request(self.admin, "admin/catalog", dict(body, confirm_name="other"), denied=True)
        path = self.cat.models / "new.gguf"
        self.assertTrue(path.is_file())
        with patch.object(self.engine, "releasing", "new"):
            await self.request(self.admin, "admin/catalog", body)
            await self.outcome("failed")
        self.assertTrue(path.is_file())
        await self.request(self.admin, "admin/catalog", body)
        await self.outcome()
        self.assertFalse(path.exists())
        self.assertEqual(self.db.audit()[0]["action"], "model.purge")

"""Run the CLI through the real HTTP handler using in-memory streams only."""
import http.client
import io
import os
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from types import SimpleNamespace
from unittest.mock import patch

if __package__:
    from . import cli, web
else:
    import cli
    import web


ID = "11111111-2222-3333-4444-555555555555"


class Engine:
    def __init__(self):
        self.tasks = []
        self.policy = "fifo"
        self.submissions = []

    def status(self, user):
        return dict(simulation=True, policy=self.policy, online=True, queued=0, running=0,
                    gpu=dict(name="模拟", free_mib=256, total_mib=512),
                    models=[dict(name="demo", state="idle", used=0, slots=1)], tasks=self.tasks)

    def submit(self, user, model, prompt, kind="infer"):
        self.submissions.append((user, model, prompt, kind))
        self.tasks = [dict(id=ID, state="queued", kind=kind, model=model, answer=None)]

    def cancel(self, user, task):
        if task != ID:
            raise ValueError("任务不存在。")
        self.tasks[0]["state"] = "cancelled"

    def set_policy(self, user, policy):
        self.policy = policy


class CliTest(unittest.TestCase):
    def setUp(self):
        self.engine = Engine()
        # Do not bind a port. Provide only the fields used by web.Handler.
        self.server = object.__new__(web.LocalServer)
        self.server.engine = self.engine
        self.server.server_port = 18765
        self.server.sessions = {}
        self.server.guard = threading.Lock()
        self.server.cookie = "thesis_session_18765"
        self.server.passwords = {name: os.urandom(16).hex() for name in ("admin", "student1")}

    def connection(self, host, port, timeout):
        self.assertEqual((host, port), ("127.0.0.1", 18765))
        output = io.BytesIO()

        def request(method, path, body, headers):
            wire = f"{method} {path} HTTP/1.1\r\nContent-Length: {len(body or b'')}\r\n"
            wire += "".join(f"{name}: {value}\r\n" for name, value in headers.items()) + "\r\n"
            sock = SimpleNamespace(makefile=lambda *_: io.BytesIO(wire.encode() + (body or b"")),
                                   sendall=output.write, settimeout=lambda _: None)
            web.Handler(sock, ("127.0.0.1", port), self.server)

        def response():
            reply = http.client.HTTPResponse(SimpleNamespace(makefile=lambda *_: io.BytesIO(output.getvalue())))
            reply.begin()
            return reply
        return SimpleNamespace(request=request, getresponse=response, close=lambda: None)

    def finish(self, delay):
        self.engine.tasks[0].update(state="succeeded", answer="完成\x1b[31m")

    def invoke(self, *args, user="student1", interrupt=False, expected=0):
        out = io.StringIO()
        with patch.object(cli.http.client, "HTTPConnection", side_effect=self.connection), \
                patch.object(cli.getpass, "getpass", return_value=self.server.passwords[user]), \
                patch.object(cli.time, "sleep", side_effect=KeyboardInterrupt if interrupt else self.finish), \
                patch.dict(os.environ, {"HTTP_PROXY": "http://proxy.invalid:80"}), \
                redirect_stdout(out), redirect_stderr(out):
            self.assertEqual(cli.main(["--user", user, *args]), expected, out.getvalue())
        self.assertFalse(self.server.sessions)
        self.assertNotIn(self.server.passwords[user], out.getvalue())
        self.assertNotIn("\x1b", out.getvalue())
        return out.getvalue()

    def test_status_and_ask(self):
        self.assertIn("离线模拟", self.invoke("status"))
        with patch("builtins.input", return_value="测试问题"):
            reply = self.invoke("ask", "demo")
        self.assertIn("排队中", reply)
        self.assertIn("已完成", reply)
        self.assertEqual(self.engine.submissions, [("student1", "demo", "测试问题", "infer")])

    def test_cancel_by_command_or_interrupt(self):
        self.engine.submit("student1", "demo", "test")
        self.assertIn("已请求取消", self.invoke("cancel"))
        self.assertEqual(self.engine.tasks[0]["state"], "cancelled")
        self.engine.tasks.clear()
        self.assertIn("已请求取消", self.invoke("ask", "demo", "test", interrupt=True, expected=130))
        self.assertEqual(self.engine.tasks[0]["state"], "cancelled")
        self.invoke("cancel", "../policy", expected=1)

    def test_admin_actions_and_denial(self):
        self.invoke("policy", "cost", expected=1)
        self.invoke("load", "demo", expected=1)
        self.assertEqual(self.engine.policy, "fifo")
        self.assertFalse(self.engine.submissions)
        self.invoke("policy", "warm", user="admin")
        self.assertEqual(self.engine.policy, "warm")
        self.invoke("load", "demo", user="admin")
        self.engine.tasks.clear()
        self.invoke("unload", "demo", user="admin")
        self.assertEqual([call[-1] for call in self.engine.submissions], ["prewarm", "unload"])

    def test_no_resubmission_on_ambiguous_status(self):
        self.engine.submit("student1", "demo", "old")
        self.assertIn("避免重复提交", self.invoke("ask", "demo", "new", expected=1))
        self.assertEqual(len(self.engine.submissions), 2)


if __name__ == "__main__":
    unittest.main()

"""Offline checks. Never change the actual user systemd directory or open a port."""
import io
import os
from pathlib import Path
import shutil
import sqlite3
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from types import SimpleNamespace
from unittest.mock import patch

if __package__:
    from . import install
else:
    import install


class ConfigTest(unittest.TestCase):
    def test_private_config_and_ssh(self):
        with tempfile.TemporaryDirectory() as folder:
            config = Path(folder) / "web.json"
            config.write_text('{"mode":"local","host":"127.0.0.1","port":8080}')
            self.assertEqual(install.read_network(config).origin, "http://127.0.0.1:8080")
            config.write_text('{"mode":"lan","host":"10.2.0.5","port":8080,"allow":"10.2.0.0/24"}')
            self.assertEqual(install.read_network(config).origin, "http://10.2.0.5:8080")
            for text in (
                '{"mode":"lan","host":"0.0.0.0","port":8080,"allow":"0.0.0.0/0"}',
                '{"mode":"lan","host":"8.8.8.8","port":8080,"allow":"8.8.8.0/24"}',
                '{"mode":"lan","host":"10.2.0.2","port":8080,"allow":"10.2.4.0/24"}',
                '{"mode":"local","host":"10.2.0.2","port":8080}',
                '{"mode":"local","host":"127.0.0.1","port":8080,"port":9000}',
                '{"mode":"local","host":"127.0.0.1","port":true}',
                '{"mode":"lan","host":"10.2.0.5","port":8080}',
            ):
                config.write_text(text)
                with self.assertRaises(ValueError):
                    install.read_network(config)

    def test_address_allowlist_and_headers(self):
        text = install.render("192.168.1.4", ["192.168.1.0/24", "10.8.2.9/32"])
        for directive in (
            "listen 192.168.1.4:19443 ssl;", "allow 192.168.1.0/24;", "allow 10.8.2.9/32;",
            "deny all;", "limit_req zone=login_limit", "proxy_set_header Forwarded \"\";",
            "proxy_set_header X-Forwarded-For $remote_addr;", "proxy_set_header Host 192.168.1.4:19443;",
            "proxy_set_header X-Forwarded-Proto https;", "proxy_set_header X-Real-IP $remote_addr;",
            "proxy_pass http://127.0.0.1:18766;", "client_max_body_size 32k;",
        ):
            self.assertIn(directive, text)
        self.assertEqual(text.count("listen "), 1)
        for bad, networks in (("0.0.0.0", ["10.0.0.0/8"]), ("8.8.8.8", ["10.0.0.0/8"]),
                              ("10.0.0.1", []), ("10.0.0.1", ["0.0.0.0/0"]),
                              ("10.0.0.1", ["10.0.0.1; allow all"]),
                              ("127.0.0.1", ["10.0.0.1"])):
            with self.assertRaises(ValueError):
                install.render(bad, networks)

    def test_path_validation(self):
        for value in ("/x/../lab", "/server $HOME", "/server%u", "/a\nExecStart=/bin/false"):
            with self.assertRaises(ValueError):
                install.path_arg(value)


@unittest.skipUnless(sys.platform == "linux", "Ubuntu services")
class LinuxTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.home = self.base / "state"
        self.home.mkdir(mode=0o700)
        self.units = self.base / "units"
        self.units.mkdir(mode=0o700)
        self.args = SimpleNamespace(home=self.home, ip="127.0.0.1", allow=["127.0.0.1/32"],
                                    lib_dir=None, cert=None, key=None, venv=None, demo=True, dry_run=True,
                                    nginx=None)
        mask = os.umask(0o077)
        self.addCleanup(os.umask, mask)

    def test_nonroot_units_and_private_lib(self):
        self.args.lib_dir = self.base
        services = install.units(self.args, Path("/usr/sbin/nginx"), self.base)
        app, proxy = services[install.APP], services[install.PROXY]
        self.assertIn("--origin https://127.0.0.1:19443 --demo", app)
        self.assertIn("PYTHONPATH=" + str(self.base / "vendor"), app)
        self.assertNotIn("LD_LIBRARY_PATH", app)
        self.assertIn("LD_LIBRARY_PATH=" + str(self.base), proxy)
        for name, unit in services.items():
            self.assertIn("UMask=0077", unit)
            self.assertIn("WantedBy=default.target", unit)
            self.assertIn("NoNewPrivileges=yes", unit)
            self.assertNotIn("sudo", unit)
            install.new_text(self.units / name, unit)
        self.args.demo = False
        self.assertNotIn("--demo", install.units(self.args, Path("/usr/sbin/nginx"), self.base)[install.APP])

    def test_reject_foreign_units_before_stop(self):
        (self.units / install.APP).write_text("[Service]\nExecStart=/bin/true\n")
        with patch.object(install, "control") as control:
            with self.assertRaises(ValueError):
                install.uninstall(self.home, self.units)
            control.assert_not_called()
        self.assertIn("ExecStart", (self.units / install.APP).read_text())

    def test_http_needs_no_proxy_or_certificates(self):
        self.args.network = self.home / "web.json"
        self.args.ip = self.args.allow = None
        self.args.network.write_text('{"mode":"local","host":"127.0.0.1","port":8080}')
        with patch.object(install, "tls_setup", side_effect=AssertionError), redirect_stdout(io.StringIO()):
            install.install(self.args, self.units)
        units = install.units(self.args, None, self.base)
        self.assertEqual(list(units), [install.HTTP])
        self.assertIn("--network " + str(self.args.network), units[install.HTTP])
        self.assertNotIn("nginx", units[install.HTTP])
        self.assertFalse((self.home / "proxy").exists())
        path = self.units / install.HTTP
        install.new_text(path, units[install.HTTP])
        with patch.object(install, "control", return_value=str(path)) as control, redirect_stdout(io.StringIO()):
            install.uninstall(self.home, self.units, http=True)
            control.assert_any_call("disable", "--now", install.HTTP)
        self.assertFalse(path.exists())
        self.assertTrue(self.args.network.exists())

    def test_own_units_removed_and_data_preserved(self):
        for name, text in install.units(self.args, Path("/usr/sbin/nginx"), self.base).items():
            install.new_text(self.units / name, text)
        trace = []
        def ctl(*argv):
            trace.append(argv)
            if argv[0] == "show":
                return str(self.units / argv[1])
        with patch.object(install, "control", side_effect=ctl), redirect_stdout(io.StringIO()):
            install.uninstall(self.home, self.units)
        self.assertIn(("disable", "--now", install.PROXY, install.APP), trace)
        self.assertEqual(list(self.units.iterdir()), [])
        self.assertTrue(self.home.is_dir())

    @unittest.skipUnless(shutil.which("openssl"), "OpenSSL required")
    def test_install_is_scoped_and_conflicts_block_activation(self):
        root = self.base / "app"
        (root / "thesis").mkdir(parents=True)
        (root / "thesis/platform_server.py").touch()
        (root / "thesis/frontend/dist/assets").mkdir(parents=True)
        (root / "thesis/frontend/dist/index.html").touch()
        self.args.nginx = Path("/usr/bin/true")
        self.args.dry_run = False
        calls = []
        def ctl(*args):
            calls.append(args)
            return "not-found"
        real_run = install.run
        def cmd(*args, **kwargs):
            if args[0] == "loginctl":
                self.assertEqual(args[1], "show-user")
                return b"no"
            return real_run(*args, **kwargs)
        with patch.object(install, "ROOT", root), patch.object(install, "control", side_effect=ctl), \
                patch.object(install, "run", side_effect=cmd), patch.object(install, "ng_test"), \
                patch.object(install.socket, "socket") as sock, redirect_stdout(io.StringIO()):
            probe = sock.return_value.__enter__.return_value
            with self.assertRaisesRegex(ValueError, "初始化管理员"):
                install.install(self.args, self.units)
            (self.home / "demo-data").mkdir()
            db = sqlite3.connect(self.home / "demo-data/lab.sqlite3")
            db.execute("CREATE TABLE users (enabled,admin)")
            with self.assertRaisesRegex(ValueError, "初始化管理员"):
                install.install(self.args, self.units)
            db.execute("INSERT INTO users VALUES(1,1)")
            db.commit()
            db.close()
            probe.bind.side_effect = OSError()
            with self.assertRaises(ValueError):
                install.install(self.args, self.units)
            self.assertFalse(calls)
            probe.bind.side_effect = None
            install.install(self.args, self.units)
            with self.assertRaises(ValueError):
                install.install(self.args, self.units)
        self.assertEqual(calls.count(("enable", "--now", install.APP, install.PROXY)), 1)
        self.assertTrue((self.home / "proxy/tls/ca.crt").is_file())
        for name in (install.APP, install.PROXY):
            self.assertEqual(stat.S_IMODE((self.units / name).stat().st_mode), 0o600)

    @unittest.skipUnless(shutil.which("openssl"), "OpenSSL required")
    def test_local_ca_import_and_ip_binding(self):
        tls = self.base / "tls"
        install.tls_setup(tls, self.args.ip)
        self.assertEqual({x.name for x in tls.iterdir()}, {"server.key", "server.crt", "ca.crt"})
        self.assertEqual(stat.S_IMODE((tls / "server.key").stat().st_mode), 0o600)
        install.tls_check(tls, self.args.ip)
        with self.assertRaises(ValueError):
            install.tls_check(tls, "127.0.0.2")
        imported = self.base / "import"
        install.tls_setup(imported, self.args.ip, tls / "server.crt", tls / "server.key")
        install.tls_check(imported, self.args.ip)
        self.assertFalse((imported / "ca.crt").exists())

    @unittest.skipUnless(shutil.which("openssl"), "OpenSSL required")
    def test_dry_run_has_no_side_effects(self):
        with patch.object(install, "control", side_effect=AssertionError), redirect_stdout(io.StringIO()):
            install.install(self.args, self.units)
        self.assertEqual(list(self.home.iterdir()), [])
        self.assertEqual(list(self.units.iterdir()), [])


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""启动本目录中已初始化的单卡实验。只关闭本次创建的子进程。"""
import argparse
import contextlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

if __package__:
    from . import lab, setup_lab
else:
    import lab, setup_lab


def wait_ready(settings, child):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise ValueError("节点已经退出。请核对显卡、实验目录，或确认原节点是否仍在运行。")
        result = subprocess.run(setup_lab.node_command(settings, "status"),
                                env=setup_lab.node_env(settings), timeout=5, capture_output=True)
        if result.returncode == 0:
            snapshot = json.loads(result.stdout)
            if snapshot.get("local_status") == "running":
                if (snapshot.get("runtime") or {}).get("pid") != child.pid:
                    raise ValueError("该目录已有计算节点。请使用 lab.py 连接它。")
                return
        time.sleep(.15)
    raise ValueError("等待节点启动超时。")


@contextlib.contextmanager
def own_node(home):
    settings = setup_lab.load_lab(home)
    cmd = [sys.executable, "-B", str(Path(__file__).with_name("setup_lab.py")),
           "serve", "--home", str(home)]
    child = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, start_new_session=True)
    try:
        wait_ready(settings, child)
        yield child
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=90)
            except subprocess.TimeoutExpired:
                print("实验子进程未确认退出，请核对节点状态。", file=sys.stderr)
            else:
                if child.returncode:
                    print("节点退出状态异常，请核对资源释放情况。", file=sys.stderr)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--home", type=Path, default=Path.cwd() / "state")
    parser.add_argument("--port", type=int, default=18765)
    parser.add_argument("--credentials-file", type=Path)
    args = parser.parse_args(argv)
    if sys.platform != "linux":
        parser.error("单卡实测请使用 Linux。离线练习请运行 python thesis/lab.py --demo。")
    home = args.home.expanduser().absolute()
    options = ["--home", str(home), "--port", str(args.port), "--calibrate"]
    if args.credentials_file:
        options.extend(["--credentials-file", str(args.credentials_file)])
    elif not sys.stdout.isatty():
        parser.error("请在交互终端启动，或使用 --credentials-file 指定新建的口令文件。")
    previous = signal.signal(signal.SIGTERM, lab.stop)
    old = os.umask(0o077)
    try:
        with own_node(home):
            return lab.main(options)
    except FileNotFoundError:
        print("请在项目根目录执行，先用 setup_lab.py 初始化并添加模型。", file=sys.stderr)
    except (OSError, KeyError, TypeError, json.JSONDecodeError, subprocess.SubprocessError):
        print("请核对单卡实验路径、配置及节点启动状态。", file=sys.stderr)
    except ValueError as e:
        print(str(e), file=sys.stderr)
    except KeyboardInterrupt:
        return 130
    finally:
        signal.signal(signal.SIGTERM, previous)
        os.umask(old)
    return 1


if __name__ == "__main__":
    sys.exit(main())

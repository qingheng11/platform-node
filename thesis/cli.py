#!/usr/bin/env python3
"""单卡实验台的本机命令行。每次登录会使同账号的旧会话失效。

python3 thesis/cli.py status
python3 thesis/cli.py ask demo-06
python3 thesis/cli.py cancel
python3 thesis/cli.py --user admin load demo-17
python3 thesis/cli.py --user admin unload demo-17
python3 thesis/cli.py --user admin policy cost
"""
import argparse
import getpass
import http.client
import json
import re
import sys
import time
import warnings
from contextlib import suppress


ACTIVE = ("queued", "running", "cancelling")
STATES = dict(queued="排队中", running="运行中", cancelling="取消中", cancelled="已取消",
              succeeded="已完成", expired="排队超时", failed="执行失败", unknown="结果未知")


class Error(Exception):
    pass


def clean(value):
    # Never interpret control sequences supplied by a model.
    return "".join(ch for ch in str(value) if ch.isprintable() or ch == "\n")


class Client:
    def __init__(self, port):
        self.port = port
        self.cookie = ""

    def api(self, path, body=None):
        # Direct HTTPConnection ignores HTTP_PROXY and never follows redirects.
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        headers = {"Content-Type": "application/json", "Host": f"127.0.0.1:{self.port}"}
        if self.cookie:
            headers["Cookie"] = self.cookie
        try:
            raw = None if body is None else json.dumps(body, ensure_ascii=False).encode()
            conn.request("GET" if raw is None else "POST", "/api/" + path, raw, headers)
            response = conn.getresponse()
            if response.status != 200:
                if response.status == 401:
                    raise Error("账号或口令错误，或会话已失效。")
                if response.status in (400, 403, 404, 409):
                    raise Error(clean(json.loads(response.read())["error"]))
                raise Error("请求未确认，请运行 status 核对后再操作。")
            data = json.loads(response.read())
            if path == "login":
                cookie = response.getheader("Set-Cookie", "").split(";", 1)[0]
                if not re.fullmatch(rf"thesis_session_{self.port}=[A-Za-z0-9_-]+", cookie):
                    raise Error("未取得实验会话。")
                self.cookie = cookie
            return data
        finally:
            conn.close()

    def cancel(self, task_id):
        if not re.fullmatch(r"[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}", task_id):
            raise Error("请指定有效任务编号。")
        self.api(f"tasks/{task_id}/cancel", {})
        print("已请求取消，请用 status 核对最终状态。")

    def submit(self, before, model, kind, prompt=None):
        known = {t["id"] for t in before["tasks"]}
        if kind == "infer":
            self.api("tasks", {"model": model, "prompt": prompt})
        else:
            self.api("models", {"model": model, "action": kind})
        # web.py acknowledges submission with {ok:true}. Only follow a unique
        # new task for this account, model and operation; never auto-resubmit.
        new = [t for t in self.api("status")["tasks"] if t["id"] not in known
               and t["model"] == model and t["kind"] == kind]
        if len(new) != 1:
            raise Error("无法唯一确认新任务，请用 status 查看，避免重复提交。")
        task = new[0]
        task_id, state = task["id"], None
        try:
            while True:
                if task["state"] != state:
                    state = task["state"]
                    print(clean(task["id"]), STATES[state], flush=True)
                if state not in ACTIVE:
                    break
                time.sleep(0.5)
                task = next((t for t in self.api("status")["tasks"] if t["id"] == task_id), None)
                if task is None:
                    raise Error("任务已不在记录中，请检查本机服务。")
        except KeyboardInterrupt:
            if kind == "infer":
                self.cancel(task_id)
            else:
                print("已停止等待，管理任务可能仍在运行。")
            return 130
        if state != "succeeded":
            raise Error(clean(task["reason"]))
        if task.get("answer"):
            print(clean(task["answer"]))
        return 0

    def run(self, args):
        with warnings.catch_warnings():
            warnings.simplefilter("error", getpass.GetPassWarning)
            self.api("login", {"user": args.user, "password": getpass.getpass("实验账号口令：")})
        status = self.api("status")
        if status["simulation"]:
            print("【离线模拟，未执行 GPU 推理】")
        if args.action == "status":
            gpu = status["gpu"]
            print("在线" if status["online"] else "离线", "策略", clean(status["policy"]),
                  "排队", status["queued"], "执行中", status["running"])
            print(clean(gpu["name"]), "可用 / 总显存", gpu["free_mib"], "/", gpu["total_mib"], "MiB")
            for model in status["models"]:
                print(clean(model["name"]), clean(model["state"]), model["used"], "/", model["slots"])
            for task in status["tasks"][:5]:
                print(clean(task["id"]), clean(task["model"]), STATES[task["state"]])
        elif args.action == "cancel":
            active = [t["id"] for t in status["tasks"] if t["state"] in ACTIVE]
            if not args.task and len(active) != 1:
                raise Error("未找到唯一在途任务，请用 status 核对。")
            self.cancel(args.task or active[0])
        elif args.action == "policy":
            self.api("policy", {"policy": args.policy})
            print("当前调度策略", args.policy)
        elif args.action == "ask":
            return self.submit(status, args.model, "infer", args.prompt or input("问题："))
        else:
            return self.submit(status, args.model, "prewarm" if args.action == "load" else "unload")
        return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--port", type=int, default=18765)
    parser.add_argument("--user", choices=("student1", "student2", "admin"), default="student1")
    actions = parser.add_subparsers(dest="action", required=True)
    actions.add_parser("status", help="查看节点、模型和本人最近五项任务")
    actions.add_parser("cancel", help="取消本人的在途任务").add_argument("task", nargs="?")
    actions.add_parser("policy", help="切换调度策略").add_argument("policy", choices=("fifo", "warm", "cost"))
    for action, label in (("ask", "提交问题并等待回答"), ("load", "预热模型"), ("unload", "回收空闲模型")):
        sub = actions.add_parser(action, help=label)
        sub.add_argument("model")
        if action == "ask":
            sub.add_argument("prompt", nargs="?", help="省略可避免问题留在 shell 历史中，等待时按 Ctrl+C 请求取消")
    args = parser.parse_args(argv)
    if not 1 <= args.port <= 65535:
        parser.error("端口无效。")
    client = Client(args.port)
    try:
        return client.run(args)
    except Error as exc:
        print(str(exc), file=sys.stderr)
    except KeyboardInterrupt:
        print("已中断，请运行 status 核对任务状态。", file=sys.stderr)
        return 130
    except (getpass.GetPassWarning, EOFError):
        print("请在支持隐藏输入的交互终端运行。", file=sys.stderr)
    except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError):
        print("请检查本机实验服务及端口，重试前先用 status 核对。", file=sys.stderr)
    finally:
        if client.cookie:
            with suppress(Exception):
                client.api("logout", {})
            client.cookie = ""
    return 1


if __name__ == "__main__":
    sys.exit(main())

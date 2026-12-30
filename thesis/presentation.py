#!/usr/bin/env python3
"""从同一目录的 bench.py 与 experiment.py 输出生成单文件答辩页。

python3 thesis/presentation.py --data evidence --out evidence/defense.html

仅适用于本次 V100 的模型顺序和实验配置，硬件及模型名称来自实验记录。
不读取凭据、日志或网络，不将 CSV 内任意字符串嵌入页面。
"""
import argparse
import csv
import math
from pathlib import Path
from statistics import mean


POLICIES = {"fifo": "先来先服务", "warm": "驻留优先", "cost": "代价优先"}
SCENES = {"sparse": "稀疏", "burst": "突发"}
STATES = dict(succeeded="成功", expired="超时", failed="失败", cancelled="取消", unknown="未知")
MODELS = ("M1", "M2", "M3")
BOOL = {"True": True, "False": False, "": None}


def check(ok):
    if not ok:
        raise ValueError("数据与实验格式不符")


def number(value, optional=False):
    if optional and value == "":
        return None
    n = float(value)
    check(math.isfinite(n) and 0 <= n <= 1e12)
    return n


def read(path, parse, errors):
    try:
        with path.open("r", encoding="utf-8-sig", newline="") as f:
            rows = list(csv.DictReader(f, strict=True))
        return parse(rows)
    except FileNotFoundError:
        errors.append(f"缺少 {path.name}")
    except (csv.Error, OSError, KeyError, TypeError, ValueError, OverflowError):
        errors.append(f"{path.name} 不完整或格式不符")
    return None


def measured(rows, policy):
    """一轮只有一次计时，不能把重复保存的批次时长累加三次。"""
    check(len(rows) == 6)
    data, rounds, free = {}, {}, {}
    for r in rows:
        check(r["source"] == "measurement" and r["policy"] == policy)
        turn, model = r["round"], r["model"]
        check(turn in ("1", "2") and model in MODELS and r["user"] == "U" + model[1])
        check((turn, model) not in data and r["state"] in STATES)
        resident = BOOL[r["initial_resident"]]
        check(resident is not None)
        elapsed = number(r["round_elapsed_ms"]) / 1000
        check(elapsed > 0 and rounds.setdefault(turn, elapsed) == elapsed)
        mib = number(r["initial_free_mib"], True)
        check(free.setdefault(turn, mib) == mib)
        times = {k: number(r[k + "_ms"], True) for k in ("wait", "load", "generation", "total")}
        data[turn, model] = dict(state=r["state"], warm=BOOL[r["warm"]], resident=resident,
                                 output=number(r["output_tokens"], True), **times)
    done = [v for v in data.values() if v["state"] == "succeeded"]
    waits = [v["wait"] / 1000 for v in data.values() if v["wait"] is not None]
    cold = sum(v["warm"] is False for v in done)
    known = sum(v["warm"] is not None for v in done)
    return dict(rows=data, free=free, rounds=rounds, completed=len(done),
                avg=mean(waits) if waits else None, peak=max(waits) if waits else None,
                count=len(waits), cold=cold, known=known, rate=len(done) / sum(rounds.values()))


def simulation(rows):
    check(len(rows) == 6)
    data = {}
    for r in rows:
        scene, policy = r["scenario"], r["policy"]
        check(r["source"] == "simulation" and scene in SCENES and policy in POLICIES)
        check((scene, policy) not in data and int(r["requests"]) == 30)
        done, cold = int(r["completed"]), int(r["cold_loads"])
        check(0 <= cold <= done <= 30 and int(r["timeouts"]) == 30 - done)
        data[scene, policy] = dict(avg=number(r["mean_queue_wait_s"]),
                                   peak=number(r["p95_queue_wait_s"]), completed=done,
                                   rate=number(r["throughput_req_s"]), cold=cold)
    return data


def fmt(n, precision=3):
    return "—" if n is None else f"{n:,.{precision}f}"


def table(head, body):
    return ('<div class="scroll" tabindex="0"><table><thead><tr>'
            + "".join(f'<th scope="col">{h}</th>' for h in head)
            + "</tr></thead><tbody>" + "".join(body) + "</tbody></table></div>")


def label(p):
    return f'<b class="{p}">{p.upper()}</b> {POLICIES[p]}'


def bar(value, maximum, p):
    width = 0 if value is None or not maximum else value * 100 / maximum
    return (f'<td><div class="metric"><span class="track"><i class="{p}" '
            f'style="width:{width:.3f}%"></i></span>{fmt(value)}</div></td>')


def resident(s, turn):
    return "、".join(m for m in MODELS if s["rows"][turn, m]["resident"]) or "空卡"


def details(p, s):
    body = []
    for turn in ("1", "2"):
        body.append(f'<tr class="band"><th colspan="8">第 {turn} 轮　初始驻留 {resident(s, turn)}'
                    f'　可用显存 {fmt(s["free"][turn], 0)} MiB　整轮 {fmt(s["rounds"][turn])} 秒</th></tr>')
        for m in MODELS:
            r = s["rows"][turn, m]
            mode = {True: "复用", False: "冷加载", None: "—"}[r["warm"]]
            times = "".join(f'<td>{fmt(r[k], 0)}</td>' for k in ("wait", "load", "generation", "total"))
            body.append(f'<tr><th>U{m[1]} · {m}</th><td>{STATES[r["state"]]}</td><td>{mode}</td>'
                        f'{times}<td>{fmt(r["output"], 0)}</td></tr>')
    return (f'<details><summary>{label(p)}　逐请求记录</summary>'
            + table(("用户 · 模型", "结果", "实例", "排队 ms", "加载 ms", "生成 ms", "总计 ms", "输出 Token"), body)
            + "</details>")


def describe(data):
    if len(data) < 3 or not all(s["count"] == s["completed"] == 6 for s in data.values()):
        return "实测数据有缺失或未成功请求，暂不比较三种策略的平均排队时间。"
    if any(resident(s, "1") != "M3" for s in data.values()):
        return "首轮初始驻留与计划不一致，请先核对各组实例后再比较。"
    lines = []
    for p in ("warm", "cost"):
        delta = data[p]["avg"] - data["fifo"]["avg"]
        diff = f'{"少" if delta < 0 else "多"}等 {abs(delta):.3f} 秒' if abs(delta) >= .0005 else "等待时间相当"
        lines.append(f"{POLICIES[p]}平均{diff}")
    summary = "本次每组 6 条请求。与 FIFO 相比，" + "，".join(lines) + "。"
    first = [data[p]["rows"]["1", "M3"]["wait"] / 1000 for p in POLICIES]
    summary += ("首轮 M3 已驻留。它在 FIFO、驻留优先和代价优先下分别排队 "
                + "、".join(fmt(v) for v in first) + " 秒。")
    if all(s["cold"] == 2 and s["known"] == 6 and resident(s, "2") == "M1、M2、M3"
           for s in data.values()):
        summary += "三种策略均冷加载两次，第二轮开始时三个模型都还在显存中。"
    return summary


def live_panel(data):
    if not data:
        return '<p class="note">暂无可核对的实测结果。下方模拟数据仅用于说明调度策略。</p>'
    maximum = max((s["avg"] or 0) for s in data.values())
    body = []
    for p, s in data.items():
        extra = "" if s["count"] == 6 else f'（{s["count"]} 条）'
        body.append(f'<tr><th>{label(p)}{extra}</th>{bar(s["avg"], maximum, p)}'
                    f'<td>{fmt(s["peak"])}</td><td>{s["completed"]}/6</td>'
                    f'<td>{s["cold"]}/{s["known"]}</td><td>{fmt(s["rate"], 4)}</td></tr>')
    return (table(("调度策略", "平均排队 · 秒", "最长排队 · 秒", "成功数", "冷加载 / 已知", "请求 / 秒"), body)
            + f'<p class="note">{describe(data)}</p>'
            + '<p class="fine">等待统计包含所有取得计时的请求。冷加载仅统计成功且复用状态已知的记录。'
              '吞吐按成功数除以两轮时长之和计算。缺测显示为“—”。</p>'
            + "".join(details(p, s) for p, s in data.items()))


def sim_panel(data):
    if not data:
        return '<p class="note">当前没有完整的模拟汇总。</p>'
    maximum = max(s["avg"] for s in data.values())
    body = []
    for (scene, p), s in sorted(data.items(), key=lambda x: (list(SCENES).index(x[0][0]),
                                                             list(POLICIES).index(x[0][1]))):
        body.append(f'<tr><th>{SCENES[scene]}　{label(p)}</th>{bar(s["avg"], maximum, p)}'
                    f'<td>{fmt(s["peak"])}</td><td>{s["completed"]}/30</td>'
                    f'<td>{s["cold"]}</td><td>{fmt(s["rate"], 5)}</td></tr>')
    text = ""
    if all(data["sparse", p]["avg"] == 0 for p in POLICIES):
        text += "稀疏到达时，三种策略都没有排队。"
    warm, cost = data["burst", "warm"], data["burst", "cost"]
    if warm["cold"] == cost["cold"] and warm["completed"] == cost["completed"]:
        text += (f'突发场景下，驻留优先与代价优先完成数、冷加载次数相同，平均排队分别为 '
                 f'{fmt(warm["avg"])} 秒和 {fmt(cost["avg"])} 秒。')
    return (table(("场景与策略", "平均排队 · 秒", "P95 排队 · 秒", "完成数", "冷加载次数", "请求 / 秒"), body)
            + (f'<p class="note">{text}</p>' if text else "")
            + '<p class="fine">排队时间含超时，P95 取排序后第 29 条。吞吐按完成数除以场景总时长计算。'
              '模拟固定每次推理 2 秒，忽略卸载开销、显存波动与生成长度差异。</p>')


def warnings(errors):
    return '<p class="warning">' + "。".join(errors) + "。对应结果未展示。</p>" if errors else ""


def render(folder):
    live_errors, sim_errors, live = [], [], {}
    for p in POLICIES:
        item = read(folder / f"measured-{p}.csv", lambda rows: measured(rows, p), live_errors)
        if item:
            live[p] = item
    sim = read(folder / "simulation.csv", simulation, sim_errors)
    return (PAGE.replace("<!--live-->", warnings(live_errors) + live_panel(live))
            .replace("<!--sim-->", warnings(sim_errors) + sim_panel(sim))), live_errors + sim_errors


PAGE = """<!doctype html>
<html lang="zh-CN"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'">
<title>单卡多模型调度 · 毕业设计答辩</title>
<style>
*{box-sizing:border-box}
:root{--ink:#122f36;--muted:#4c666d;--edge:#d7e2df;--green:#00735a;--light:#e8f5ef}
body{margin:0;background:#f3f6f5;color:var(--ink);font:16px/1.72 "Segoe UI","Microsoft YaHei",sans-serif;font-variant-numeric:tabular-nums}
main,nav{max-width:1140px;margin:auto;padding:0 32px}
nav,nav div,.name{display:flex;align-items:center;gap:24px}
nav{justify-content:space-between;min-height:76px}
.name{gap:10px;font-size:18px;font-weight:700}
a{color:var(--muted);font-size:15px;text-decoration:none}
a:hover{color:var(--green);text-decoration:underline}
header,section{padding:clamp(24px,4vw,48px);border-radius:22px;margin-bottom:24px}
header{background:#103d3c;color:white;position:relative;overflow:hidden}
header svg{position:absolute;width:36%;right:-1%;top:50%;transform:translateY(-50%)}
header p, header h1{position:relative;max-width:67%}
header p{color:#d2eae5;font-size:18px}
h1,h2,h3,p{margin:0}
h1{font-size:clamp(30px,4.3vw,48px);line-height:1.32;margin:14px 0}
h2{font-size:clamp(23px,3vw,30px);line-height:1.45;margin:7px 0 14px}
h3{font-size:19px;margin:5px 0}
section{background:#fff;border:1px solid var(--edge);scroll-margin-top:12px}
section p{color:var(--muted)}
.tag,b{font-size:14px;font-weight:700;letter-spacing:.05em;color:var(--green)}
header .tag{color:#8de8c3}
.flow,.three{display:grid;gap:22px;margin:26px 0}
.flow{grid-template-columns:repeat(4,1fr);gap:32px}
.flow div{padding:17px 12px;border-radius:12px;position:relative;text-align:center;background:#f2f6f6}
.flow div:nth-child(2){background:var(--light)}
.flow div+div:before{content:"→";position:absolute;top:50%;transform:translateY(-50%);left:-29px;color:var(--green);font-size:26px}
.flow p,.fine{font-size:14px}
.three{grid-template-columns:repeat(3,1fr)}
.three div{border-top:2px solid var(--edge);padding-top:12px}
.three p{font-size:15px}
.note,.warning{background:var(--light);border-left:3px solid #1d9378;padding:15px 18px;margin:22px 0 15px;color:#174c43}
.warning{border-color:#bb7020;background:#fff6e9;color:#804514;overflow-wrap:anywhere}
.violet .tag{color:#684899}
.violet .note{background:#f4f1f9;color:#493866;border-color:#805aae}
.fifo{color:#516b89}.warm{color:#00735a}.cost{color:#925113}
.scroll{overflow-x:auto;margin:19px 0}
table{width:100%;border-collapse:collapse;white-space:nowrap;font-size:15px}
td,th{padding:12px 10px;border-bottom:1px solid var(--edge);text-align:right}
th{text-align:left;font-weight:600}
thead th,.band th{background:#f3f7f6;font-size:14px;color:var(--muted)}
thead th:not(:first-child){text-align:right}
td:nth-child(2){width:27%}
.metric{display:grid;grid-template-columns:1fr 70px;align-items:center;gap:8px;font-weight:600}
.track{background:#ecf0f0;min-width:92px}
.track,i{display:block;height:10px;border-radius:3px}
i{background:currentColor}
details{margin-top:12px;border-top:1px solid var(--edge)}
details td:nth-child(2){width:auto}
summary{padding:13px 0 0;color:var(--muted);cursor:pointer;font-size:15px}
summary:hover{color:var(--green)}
footer{color:var(--muted);padding:0 0 38px;font-size:14px}
@media(max-width:880px){
 main,nav{padding:0 18px}nav,nav div{gap:14px}
 .flow,.three{grid-template-columns:1fr;gap:16px}
 .flow{gap:29px}.flow div+div:before{content:"↓";top:-15px;left:49%;font-size:21px}
 .flow div{padding:9px}.flow h3{margin:0;font-size:17px}.flow br{display:none}
 header p,header h1{max-width:none}header svg{display:none}
}
@media(max-width:630px){
 nav{align-items:start;flex-direction:column;padding:18px;gap:9px}
 nav div{width:100%;justify-content:space-between;gap:6px}
 a{font-size:14px}header,section{padding:22px 18px;border-radius:16px;margin-bottom:14px}
 header p{font-size:16px}header h1{font-size:27px}.note,.warning{padding:12px}
}
@media print{
 body{background:white;font-size:12pt}main{padding:0}nav,header svg{display:none}
 header,section{background:white;border:0;padding:0;margin-bottom:24px}
 header h1,header p,header .tag{color:var(--ink);max-width:none}
 h1{font-size:26pt}h2{font-size:20pt}h3{font-size:12pt}
 .flow{grid-template-columns:repeat(4,1fr)}.flow div+div:before{display:none}
 .three{grid-template-columns:repeat(3,1fr)}.scroll{overflow:visible}
 .track{display:none}.metric{display:block}th,td,thead th,table{font-size:9pt;padding:6px 4px}
 td:nth-child(2){width:auto}details:not([open]){display:none}
 #real,#sim{break-before:page}table,.three,.flow,details{break-inside:avoid}
}
</style></head>
<body>
<nav><span class="name">
<svg width="32" height="32" viewBox="0 0 32 32" aria-hidden="true">
<rect width="32" height="32" rx="9" fill="#006956"/><path d="M7 10H13L19 22H25M7 22H13L19 10H25" stroke="white" fill="none" stroke-width="2.5"/>
<circle cx="24" cy="10" r="3" fill="#8de8c3"/></svg>推理调度实验室</span>
<div><a href="#design">系统设计</a><a href="#real">单卡实测</a><a href="#sim">离线模拟</a><a href="#limits">结论与边界</a></div></nav>
<main>
<header>
<svg viewBox="0 0 360 262" aria-hidden="true">
<g fill="none" stroke="#467e76" stroke-width="2">
<path d="M13 53H105Q122 53 136 69L178 117Q190 131 208 131H333M13 131H192M13 209H105Q122 209 136 193L178 145Q190 131 208 131"/>
<rect x="228" y="79" width="104" height="104" rx="18" fill="#154b46" stroke="#83d7b8"/>
<path d="M250 65V79M270 65V79M290 65V79M310 65V79M250 183V197M270 183V197M290 183V197M310 183V197"/></g>
<g fill="#8de8c3"><circle cx="55" cy="53" r="7"/><circle cx="95" cy="53" r="7"/><circle cx="150" cy="131" r="7"/><circle cx="73" cy="209" r="7"/><circle cx="113" cy="208" r="7"/>
<rect x="247" y="98" width="66" height="66" rx="9"/></g>
<path fill="#0e5243" d="M260 112h39v9h-39zM260 127h26v9h-26zM260 142h34v9h-34z"/></svg>
<p class="tag">本科毕业设计　/　单机单卡</p>
<h1>多用户共享一张 GPU，<br>模型如何排队与复用？</h1>
<p>当三名用户同时请求不同模型时，系统决定下一个运行哪个模型，并保护正在使用的实例。</p>
</header>
<section id="design"><div class="tag">01　系统设计</div>
<h2>多个模型可以同时驻留，推理请求逐条执行</h2>
<p>共享设备上的冲突常发生在切换模型时。用户只提交请求，调度器统一管理队列与模型实例，避免其他人为了腾出显存而中断正在执行的任务。</p>
<div class="flow" role="group" aria-label="用户入口、调度器、计算节点、单张显卡的请求流向">
<div><h3>网页与命令行</h3><p>身份校验<br> 每人最多一条在途请求</p></div>
<div><h3>调度器</h3><p>排队、选序与超时<br> 读取显存和实例状态</p></div>
<div><h3>本地计算节点</h3><p>复核容量与空闲状态<br> 加载、推理与回收</p></div>
<div><h3>单张 GPU</h3><p>显存容纳多个实例<br> 返回结果与运行指标</p></div>
</div>
<div class="three">
<div><b class="fifo">FIFO</b><h3>先来先服务</h3><p>只考虑最早到达的请求。队首暂时无法运行时，后面的请求继续等待。</p></div>
<div><b class="warm">WARM</b><h3>驻留优先</h3><p>先选已有空闲实例的请求，条件相同时按到达顺序执行，减少重复加载。</p></div>
<div><b class="cost">COST</b><h3>代价优先</h3><p>优先选择分数较低的请求。分数为预估加载时间加上回收后重载的代价，再减去已等待时间。</p></div>
</div>
<p class="fine">后两种策略在队首等待满 30 秒时停止让后来的请求插队。显存不足时仅考虑回收空闲实例，实际能否运行由计算节点复核。</p>
</section>
<section id="real"><div class="tag">02　单卡实测　/　真实推理</div>
<h2>三人同时入队，第二轮重复相同任务</h2>
<p>实验配置为 Tesla V100 16 GB。每种策略分两轮，每轮三名用户各提交同一道短题，分别使用以下模型。第一轮开始前只预热 M3，第二轮沿用第一轮结束时的状态。</p>
<div class="three">
<div><b>U1 · M1</b><h3>Qwen3-1.7B</h3><p>Q8_0</p></div>
<div><b>U2 · M2</b><h3>Qwen3-8B</h3><p>Q4_K_M</p></div>
<div><b>U3 · M3</b><h3>Qwen3-0.6B</h3><p>Q8_0　·　首轮预热</p></div>
</div>
<!--live-->
</section>
<section id="sim" class="violet"><div class="tag">03　离线模拟　/　合成负载</div>
<h2>固定模型开销，改变请求到达间隔</h2>
<p>每个场景用同一组 30 条请求，从空卡开始。稀疏场景每 12 秒到达一条。突发场景每 30 秒到达一组，每组 10 条、间隔 0.5 秒。模拟允许同一用户有多条请求排队。</p>
<p class="fine">模拟显存 8,192 MiB，预留 512 MiB。三个虚拟模型分别占用 2,800、4,200、6,600 MiB，冷加载耗时分别为 2、4、7 秒。排队超时设为 90 秒。</p>
<!--sim-->
</section>
<section id="limits"><div class="tag">04　结论与边界</div>
<h2>如何解释这些结果</h2>
<div class="three">
<div><h3>先看等待分布</h3><p>优先复用模型可能让部分人提前得到服务，也可能延后其他人。应同时比较平均等待和最长等待。</p></div>
<div><h3>再看实验条件</h3><p>实测每组仅两轮，加载、生成长度和初始显存都会影响结果。单次差异不足以判断哪一种策略普遍更好。</p></div>
<div><h3>区分验证范围</h3><p>当前实现面向单机单卡。跨节点放置、异构设备调度和单模型多卡并行留作扩展。模拟结果也不能直接换算成真机性能。</p></div>
</div>
<p class="fine">实测排队从提交到调度器派发为止。总耗时还包括节点操作及结果确认，不能用排队时间代替首个 Token 延迟。首次运行的总耗时可能明显长于排队、加载和生成三项之和，现有记录无法将其余开销逐项归因。</p>
</section>
<footer>数据来自 bench.py 的逐请求记录和 experiment.py 的离线汇总。设备和模型映射依据本次实验配置。页面只保留匿名编号与统计指标。</footer>
</main></body></html>
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--data", type=Path, default=Path("evidence"), help="四份 CSV 所在目录")
    parser.add_argument("--out", type=Path, help="新建 HTML，默认写入数据目录的 defense.html")
    args = parser.parse_args()
    dest = args.out or args.data / "defense.html"
    if dest.suffix.lower() != ".html" or not args.data.is_dir():
        parser.error("请指定存在的数据目录及 .html 输出路径。")
    page, errors = render(args.data)
    try:
        with dest.open("x", encoding="utf-8", newline="") as stream:
            stream.write(page)
    except FileExistsError:
        parser.error("输出文件已存在，请换一个新文件名。")
    for error in errors:
        print(error)
    print(f"已生成离线答辩页 {dest}")


if __name__ == "__main__":
    main()

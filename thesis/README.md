# 多用户大语言模型部署与资源调度系统 · 单卡版

局域网版请使用 [部署与验收手册](LAN.md)。本页下方的命令用于本机练习与早期单卡实验，使用临时账号。两种模式不要同时连接同一实验目录。

实验室里，一位同学正在用大模型，另一位同学希望马上跑一个小模型。这里让两人都从同一工作台提交任务。后来的人可以等待、撤回自己的请求或换模型，不需要登录服务器手动结束别人的进程。

## 先试一下

**无 GPU 练习**　解压源码包，进入 `platform-node` 根目录。在安装了 Python 3.10 或更高版本的电脑上执行以下命令。Windows 可以把 python3 换成 python 或 py。

```bash
python3 thesis/lab.py --demo
```

打开 http://127.0.0.1:18765/ ，选择 student1、student2 或 admin，输入终端本次生成的对应口令。使用两个不同的浏览器配置文件，或普通窗口和隐私窗口，分别登录两位学生。演练模式明确标记模拟，回答和显存都是合成数据。退出按 Ctrl+C。

**已有真实实验目录**　在包含 compute-node、thesis 和 state 的 Linux 目录里执行。

```bash
python3 -B thesis/start.py
```

启动器会拉起独立节点，等待本次进程就绪，核对显存预算并启动工作台。请保持窗口打开。退出时按一次 Ctrl+C，等待在途任务结束。网页关闭后会停止本次创建的节点，清理临时口令并释放模型资源。直接关闭浏览器不会停止推理。若端口已被占用，启动和转发都改用相同的新端口，例如加 `--port 18766`。

**从自己电脑访问远程服务器**　在本机终端执行以下命令，将 USER 和 HOST 改为自己的用户名与主机。若已有相同的 SSH 转发，直接使用它。

```bash
ssh -L 127.0.0.1:18765:127.0.0.1:18765 USER@HOST
```

登录后在该窗口进入项目目录并启动程序，本机浏览器打开上面的地址。服务只监听回环地址，无需对外开放网页端口。请不要录制或分享登录终端和临时口令。

## 换到个人租用的 GPU 服务器

只需一台 Linux x86_64 主机和一张 NVIDIA GPU。已实测 Ubuntu 22.04、glibc 2.35、Python 3.10、Tesla V100 16 GiB。Python 仅用标准库。预编译包内含本地版 Rust 计算节点，不含权重、CUDA、驱动或 llama.cpp，换机器时需另外准备合法可用的 GGUF 和与硬件、驱动匹配的 Linux llama.cpp。运行目录须直接包含 llama-server、llama-fit-params 和依赖库。先确认 nvidia-smi 正常。自动估算依赖 llama-fit-params。如已测得预算，可在 add 时指定 --vram-mib 和 --memory-mib 手动配置。

建议解压到自己 Linux 家目录下的全新位置。模型和运行环境会按计划复制，实际占用以文件大小为准。用本机文件路径替换示例中的 model 和 runtime。选择 GPU 前查看 nvidia-smi 序号并确认可以使用。

```bash
umask 077
tar -xzf llm-lab-linux-x86_64.tar.gz
cd llm-lab
nvidia-smi --query-gpu=index,name,memory.free --format=csv
python3 thesis/setup_lab.py init --home "$PWD/state" --bin "$PWD/compute-node" --gpu 0
python3 thesis/setup_lab.py add --home "$PWD/state" --name qwen06 \
  --model "$HOME/models/Qwen3-0.6B-Q8_0.gguf" --variant Q8_0 \
  --runtime "$HOME/llama" --output-tokens 128
python3 thesis/start.py
```

首次 init 要求空目录，之后不要重复初始化。要增加模型，退出工作台后重跑 add，给每个模型使用不同的 --name、--model 和 --variant。每次重启只需 start.py。可用 --model-sha256 传入预先核对的权重摘要。配置保存绝对路径和物理 GPU UUID，迁移时使用新目录重新初始化。指定卡缺失时拒绝启动，避免自动借用别人的卡。首次评估可能花几分钟，已有预算按计划内容摘要复用，实际准入仍由计算节点核验。

从源码构建时，在 Linux 源码根目录运行下列命令，然后把上面 init 的 --bin 改为 "$PWD/target/release/compute-node"。

```bash
cargo build --release --locked -p compute-node --no-default-features
python3 -B -m unittest discover -s thesis
cargo test --locked -p compute-node --no-default-features
```

## 演示与权限

- 让 student1 提交一个需要首次加载的模型，在 student2 窗口请求另一个模型。观察全局的执行中、排队中数量和本人的任务状态。student2 可撤回自己排队的请求，再次提交。student1 的任务应继续并有结果。使用短问题时动作要快。
- 同一模型连续问两次，观察历史里的实例复用、加载和总耗时。首次加载涉及文件校验和进程准备，节点的加载计时不能覆盖所有准备工作。不要把总耗时与生成时间相加，也不要把生成时间称为首 Token 延迟。
- 以 admin 登录，切换调度策略或预热模型。只能主动回收空闲且没有等待者的实例。网页通过管理检查后，节点再核实实际槽位。模型计划默认允许空闲 600 秒后自动卸载。
- 一个账号同时最多一个在途任务。只有本人能查自己的历史、取消本人任务、导出本人指标。每人内存保留最近 50 项，进程退出即清空。单次登录有效 1 小时，同账号新登录会让旧会话失效。CSV 不导出问题和回答。
- 这是实验室应用内的权限控制。能以同一 Linux 账号直接操作进程的人员仍有系统权限。正式多人使用需单独部署服务账号、统一身份认证和访问控制。

网页运行时，可在同一台机器的另一终端使用命令行。每次运行会要求输入临时口令，建议与浏览器使用不同的账号。

```bash
python3 thesis/cli.py status
python3 thesis/cli.py ask qwen06
python3 thesis/cli.py cancel
python3 thesis/cli.py --user admin load qwen17
python3 thesis/cli.py --user admin unload qwen17
python3 thesis/cli.py --user admin policy warm
```

## 代码与调度逻辑

| 模块 | 主要职责 |
| --- | --- |
| thesis/index.html、web.py、cli.py | 网页与命令行共用同一个本机 HTTP 服务。登录、请求归属、参数和角色在服务端校验 |
| thesis/engine.py | 单卡串行派发、并发限制、任务状态、等待保护、取消与超时、指标和历史管理 |
| thesis/scheduling.py | 根据到达时间、驻留实例、显存预算、历史加载时间选出下一个任务与可回收的空闲实例 |
| thesis/worker.py、setup_lab.py、start.py | 初始化、绑定指定显卡、准备模型、核对预算、控制计算节点的生命周期 |
| apps/compute-node | 复用原 Rust 节点的模型校验、推理、实例管理与资源估算。新增轻量构建和单卡约束，使用本地 Unix 套接字 |
| thesis/bench.py、experiment.py、presentation.py | 分别负责真实测量、固定负载模拟和离线展示 |

单卡可同时容纳多个模型。工作台一次派发一个任务，其他请求排队，不做抢占。已有任务开始执行后，新请求不能插入它的推理过程。默认预留 512 MiB，队首等待 30 秒后停止让后到的任务插队，120 秒未派发则超时。等待保护不能保证一定在 30 秒内运行。取消运行中的任务需要节点确认，结果不明不会自动提交第二次。

| 策略 | 选取规则 |
| --- | --- |
| fifo | 只考虑最早到达的任务。显存不足时优先考虑最久未用的空闲实例 |
| warm | 优先复用已有空闲实例，同等条件按到达顺序 |
| cost | 综合分值为预计加载秒数加上回收实例的预计重新加载秒数，再减去等待秒数。选择可执行请求中分值最小者 |

代价来自节点报告的加载时长，历史按 70% 旧值和 30% 新值平滑。缺少该模型历史时取已有历史的中位数，全无历史时默认 5 秒。回收时按单位显存的加载代价从小到大考虑空闲实例，排除多余回收。该算法用于排序，无法精确预测文件校验、磁盘访问或整条问答的耗时。

## 复现实验

关闭工作台，单独启动计算节点。以下示例默认已按 qwen17、qwen8、qwen06 三个计划注册 1.7B Q8_0、8B Q4_K_M 和 0.6B Q8_0。其他模型可以替换，答辩页的固定硬件与模型说明也必须同步更改。

```bash
python3 thesis/setup_lab.py serve --home "$PWD/state"
```

在同一目录的新终端执行。--prime-last 会按相同规则准备每组的初始状态，只保留第三个模型驻留，回收前两个已空闲的实验实例。请确保本实验专用且没有其他用户在使用。每组第一轮三名用户同时入队，第二轮重复，节点返回的初始状态也写入 CSV。运行结束后在节点窗口按 Ctrl+C 退出。

```bash
mkdir -p evidence
for p in cost fifo warm
do
  python3 thesis/bench.py --home "$PWD/state" --models qwen17 qwen8 qwen06 \
    --policy "$p" --prime-last --csv "evidence/measured-$p.csv" || break
done
python3 thesis/experiment.py --csv evidence/simulation.csv --trace evidence/simulation-requests.csv
python3 thesis/presentation.py --data evidence --out evidence/defense.html
```

使用新目录保存每次测量。实测 CSV 和展示页拒绝覆盖旧文件。模拟采用 8 GiB 合成显存和固定加载时间，允许同一用户多项排队，只比较调度函数。真实网页的每人一项限制不适用于该模拟。模拟与实测指标分别报告。

## 论文写作边界

真实对照测量在同一台机器上按 cost、fifo、warm 顺序各执行一次，两轮共 18 个请求。每次只预热 0.6B。初始可用显存均为 14914 MiB，第二轮均为 7394 MiB。原始实验由外层脚本准备初始驻留，之后把这一步封装成 --prime-last，并给工作台增加了执行期间的状态刷新和预算缓存。随包测量是此次实验的原始 CSV，不代表再次运行时会取得完全相同的毫秒值。

最有解释力的对照是第一轮最后提交的小模型请求。先到先服务时它等了 76.532 秒，驻留优先和代价优先分别等了 0.046 和 0.045 秒。三组的冷加载数相同，都是 2 次。大模型无需被打断，小模型也可能少排队。三种模型能同时驻留，真实对照没有触发显存紧张下的自动回收。若继续写论文，建议轮换提交和策略顺序、重复多组，增加显存紧张场景及长任务比例，报告离散程度、P95 等待时间与超时率。

本次工作基于 qingheng11/platform-node 的 7e38ab3a54279e9bf25fdc609ea5433e2a473523。完整仓库保留原多节点功能。轻量构建关闭平台连接和拉取功能，独立工作台无需启动原网关、远程调度器或公司网站。提交论文时区分复用代码、本次新增模块和实验结果，按学校要求说明开源与辅助开发来源。原任务书如要求双节点、跨节点放置和首 Token 延迟，需与导师确认变更或补做相应实验。

# 多用户大语言模型部署与资源调度系统

**推理调度实验室** 让多名用户通过浏览器共用一张显卡。一位同学正在用大模型生成回答时，另一位同学也可以提交小模型任务。系统会安排执行顺序，在显存不足时回收空闲模型，保留正在运行的任务。整个过程无需用户登录服务器或手动停止别人的进程。

[部署与验收手册](thesis/LAN.md) · [单卡实验与答辩说明](thesis/README.md) · [服务安装与维护](thesis/deploy/README.md)

## 单卡工作台

一台 Linux 服务器即可运行网页、账号库、调度器和计算节点。显存足够时，**多个模型可以同时留在显存中，每次只执行一个推理任务**。每个账号最多有一个排队中或执行中的任务。

| 角色 | 可以做什么 |
| --- | --- |
| 普通用户 | 选择模型并提交问题，查看排队进度和调度时间线，取消自己的排队任务，查询本人回答、耗时和用量 |
| 管理员 | 除普通用户的操作外，还可管理账号和每日额度，导入、上架或归档模型，预热和回收空闲实例，调整调度策略，查看全局任务、运行统计和操作日志 |

每个账号只能查看自己的问答。管理员可以查看全局任务的状态和调度决策，统计页面和导出的指标中都不包含问题与回答正文。

## 任务如何排队

假设小模型已在显存中，大模型还需要加载。先到的任务要用大模型，后到的任务要用小模型。两个任务都在排队，谁先执行？

| 调度策略 | 选择规则 | 在这个例子中 |
| --- | --- | --- |
| 先进先出 | 按提交顺序处理，只考虑队首任务 | 先加载大模型，处理先到的任务 |
| 驻留优先 | 优先处理可以复用显存中已有模型的任务 | 先用小模型回答后到的请求 |
| 代价优先 | 按预计加载时间、回收后重载的代价和已等待时间综合排序 | 小模型可以直接复用，但大模型的任务等得越久，就越有机会先执行 |

代价优先策略的得分为「预计加载时间 ＋ 被回收模型的预计重载时间 − 已等待时间」，得分越低越优先。

后两种策略都提供**队首保护**。默认情况下，队首任务等待满 30 秒后，调度器只考虑该任务，避免新请求不断插队。管理员可调整保护时间、排队超时、显存预留和空闲回收时间。具体规则见[调度算法](thesis/scheduling.py)。

## 试用新版网页

没有显卡也可以体验账号管理、排队和任务记录。模拟模式使用独立数据库，回答与显存数据均为模拟值，不能用于评价真实推理性能。

以下步骤适用于已安装 Python 3.10 和 Node.js 22.13 或更新兼容版本的 Linux 环境。在仓库根目录执行以下命令，首次运行时按提示设置管理员密码。

```bash
python3 -m venv .venv
source .venv/bin/activate
python3 -m pip install -r thesis/requirements.txt
(cd thesis/frontend && npm ci && npm run build)
python3 -B -m thesis.platform_server --demo --home "$HOME/lab-demo" --init-admin admin
python3 -B -m thesis.platform_server --demo --home "$HOME/lab-demo"
```

打开[本机工作台](http://127.0.0.1:18766/)，用 `admin` 登录并创建一个普通账号。在浏览器隐私窗口登录普通账号，按提示修改初始密码。在一个窗口提交任务，趁它还在执行时，在另一个窗口选择同一模型提问，就能观察排队和实例复用。再次启动时，激活虚拟环境并运行最后一条命令即可。

旧版[轻量练习页](thesis/README.md)通过 `python3 thesis/lab.py --demo` 启动，使用 `18765` 端口和临时账号。新版工作台使用 `18766` 端口。

## 使用真实显卡

部署时需要一张可用的 NVIDIA 显卡、适配的 llama.cpp 运行环境和 GGUF 模型。按[部署与验收手册](thesis/LAN.md)选定显卡、登记首个模型并创建管理员。此后管理员可在网页中导入服务器上的模型文件，也可提供下载链接和校验值，待校验通过后导入并上架。

- **实验室局域网**可在可信的演示网络内使用 HTTP。密码、会话和问答以明文传输，请使用独立测试密码，避免提交敏感信息。
- **远程租用服务器**可让服务只监听服务器本机地址，通过 SSH 隧道在自己的电脑上打开工作台，无需向公网开放网页端口。项目也保留了可选的 HTTPS 部署方式。

### 对比三种调度策略

[单卡对照实验](thesis/trials.py)使用独立的实验目录。每批由六个模拟用户同时提交相同的问题，计算节点在真实显卡上逐个推理。每批开始前清空驻留模型，每轮调整三种策略的执行顺序。

比较时固定显卡、模型、显存预算和任务顺序，观察等待时间、模型加载耗时、实例复用率及整批完成时间。实验直接调用计算节点，未测量网页登录和浏览器请求耗时。核对结果后，可用[摘要发布脚本](thesis/publish_trials.py)将结果展示在管理员的「对照实验」页面。

## 代码结构

| 目录或文件 | 作用 |
| --- | --- |
| [网页前端](thesis/frontend/) | 使用 Vue 3 和 TypeScript 实现调度工作台、任务详情和管理页面 |
| [网页接口](thesis/platform_api.py)和[数据库](thesis/store.py) | 使用 FastAPI 提供接口，使用 SQLite 保存账号、任务历史和调度设置 |
| [任务执行](thesis/engine.py)和[调度算法](thesis/scheduling.py) | 维护队列，选择任务，决定复用、加载或回收哪些模型 |
| [计算节点](apps/compute-node/) | 使用 Rust 管理本地模型实例，调用 llama.cpp 执行推理 |

## 多节点调度参考实现

仓库还保留了用 Rust 编写的多节点调度器。单卡工作台使用自己的任务队列和本地计算节点，无需启动多节点调度器、网关或中继服务。

<details>
<summary>展开查看多节点架构、任务流程、构建与安装说明</summary>

### 组件与职责

多节点调度器为多台 Linux x86_64 服务器分配文本推理任务，选择具备匹配模型计划和空闲资源的节点。各计算节点管理本机推理进程，并上报显存、已加载模型和执行中的任务。调度器和计算节点可以独立于网页应用运行。

| 程序 | 职责 |
| --- | --- |
| `compute-scheduler` 0.2.15 | 管理模型目录、任务受理日志、队列和节点清单，分派任务，按需提供 HTTPS 网关 |
| `compute-node` 0.2.13 | 下载并校验文件，选择显卡，执行推理，流式返回结果并检测重复生成 |

```mermaid
flowchart LR
    C[浏览器] -->|HTTPS| B[应用后端]
    B -->|双向认证| G[HTTPS 网关]
    G -->|本地套接字| S[调度器]
    S -->|心跳与任务分派| N[计算节点]
    N -->|启动 llama.cpp| M[GGUF 模型]
    N -->|iroh| R[中继服务]
    R -->|逐段返回结果| C
```

### 可靠性与资源管理

- **重启恢复**　调度器记录网页请求的受理状态，日志不保存提示词或票据。重启后，它会区分仍在排队的请求和可能已送达节点的请求，并通过安装实例、配置代次、运行和尝试标识排除过期报告。
- **本地访问控制**　私有目录和文件仅允许所有者访问。Unix 套接字核对对端身份，文件锁协调模型安装和服务进程的独占访问。
- **连接认证**　节点与调度器使用双向 TLS 认证，调度器核对预先指定的客户端证书。网关分别管理应用后端和可选发布端的凭据。iroh 通过签名登记结果接收端点。
- **资源估算**　节点根据实测峰值校准每张卡的显存估算、多卡张量分配比例、处理器线程数和主机内存预算。无法确认进程是否退出时，相关资源会暂时隔离。

### 多节点代码目录

| 目录 | 内容 |
| --- | --- |
| [调度器](apps/compute-scheduler/) | 任务受理日志、队列、分派和网关 |
| [计算节点](apps/compute-node/) | 模型池、实例生命周期、资源规划和远程连接 |
| [节点通信协议](crates/platform-node-link/) | 消息分帧、双向认证、心跳、任务下发和结果上报 |
| [硬件检测](crates/hardware-probe/) | 通过 NVML 获取显卡信息，检测处理器和主机内存 |
| [部署工具](scripts/platform-node/) | 打包、模型准备、基础功能测试和 systemd 服务配置 |

### 从登记模型到返回回答

1. **登记模型清单**　调度器默认由管理员手动登记，将计划名称与模型、版本、文件校验值和运行参数关联。登记时不会下载模型。自动发布需显式开启平台模式并配置独立的发布端证书。
2. **准备文件**　获得授权的节点按需校验和复用缓存，下载缺少的文件并生成本地执行计划。受保护的运行环境下载依赖兼容的票据签发服务。调度器须同时配置 HTTPS 服务地址、服务标识和私有凭据文件。
3. **执行推理**　节点优先复用可用实例，或根据显存和剩余容量加载模型。[资源规划模块](apps/compute-node/src/resource_plan.rs)支持多卡分配，资源充足时同一节点可以容纳多个模型。
4. **接收结果**　配套的网页客户端可逐段接收思考内容和回答，从指定位置继续接收或取消任务。节点对两路文本分别检测重复生成。客户端应保留 `stop_reason` 和 `usage_status`，未知的词元数量不能记成零。

### 排队与异常恢复

[多节点调度队列](apps/compute-scheduler/src/queue.rs)最多容纳 64 个等待任务，总计跟踪 256 个任务。命令行任务的排队时限为 120 秒，网页任务可继续等待。超出队列容量的请求需由应用后端持久化保存。

- 网关返回可重试的 `queue_full` 且 `accepted=false` 时，等待一段时间再用原任务标识重试。
- 服务重启后，仅当调度器明确返回 `replay_required=true` 且 `execution_state=not_executed` 时，才重新提交原先排队的请求。
- 收到 `outcome_unknown` 时，节点可能已经执行过该任务，禁止自动重提。

### 构建与测试

在 Linux x86_64 上准备 Rust、C 编译器、Python 3.9 或更高版本以及 OpenSSL。

```sh
cargo test --workspace --locked
cargo build --release --locked -p compute-scheduler -p compute-node
./target/release/compute-scheduler --help
./target/release/compute-node doctor --json
```

以下测试使用临时文件、模拟制品和本机 HTTPS 服务，无需显卡或下载模型。

```sh
python3 -B -m unittest discover -s scripts/platform-node -v
python3 -B apps/compute-node/tests/pull_https.py ./target/release/compute-node
python3 -B apps/compute-scheduler/tests/publication_https.py ./target/release/compute-scheduler
python3 -B apps/compute-scheduler/tests/wait_lifecycle_https.py ./target/release/compute-scheduler
```

真实推理需要兼容的 llama.cpp 运行环境、GGUF 模型和节点模型计划。配置与服务命令见[调度器安装说明](scripts/platform-node/service-packages/scheduler/README.txt)和[计算节点安装说明](scripts/platform-node/service-packages/node/README.txt)。示例使用本机测试地址。

### 打包与安装

建议在计划支持的最旧发行版上构建，分别为两个程序生成安装包。

```sh
(cd target/release && sha256sum compute-scheduler > compute-scheduler.sha256)
(cd target/release && sha256sum compute-node > compute-node.sha256)
python3 scripts/platform-node/package-services.py \
  --scheduler-binary target/release/compute-scheduler \
  --node-binary target/release/compute-node \
  --output dist --date "$(date +%Y%m%d)"
```

在目标主机上用配套的 SHA-256 文件核对安装包，解压后以运行服务的账号执行 `bash install.sh`。安装脚本将启动命令放入 `~/.local/bin`，并将该目录加入 Bash 的 `PATH`。按安装包中的说明配置并启动服务，再检查运行状态。

```sh
compute-scheduler status
compute-scheduler node list
compute-scheduler model list
compute-scheduler task list --json
compute-node status
compute-node gpu list
compute-node model list
compute-node generation show
```

安装脚本提供的启动命令会读取已配置的状态目录。直接运行二进制文件时需要显式指定目录，例如 `./target/release/compute-scheduler model /path/to/state list`。在脚本中可用 `--json` 获取结构化结果。

安装后，`compute-scheduler model show PLAN` 显示计划摘要，`compute-scheduler model manifest PLAN --json` 显示脱敏清单。请勿将包含私有信息的导出文件提交到版本库。

### 从 0.1 版本升级

先停止分派新任务，等计算节点完成现有任务，备份配置和状态，再按安装包说明使用 `install.sh --upgrade` 升级两个程序。重新连接前应对照示例检查配置和证书名称。

旧节点配置缺少 `prepare_sources` 时会保留本地计划，也不会授予远程安装权限。示例为受信任的调度器启用了 `prepare_sources.accept_published_models`。节点配置目录的权限须为 `0700`，配置文件的权限须为 `0600`。

默认输出上限由模型计划决定。`compute-node generation unlimited` 取消后续请求的固定输出词元上限，但上下文、运行环境和传输限制仍然生效。`compute-node generation plan` 恢复计划设置。两种模式均保留重复生成检测。

### 使用范围

多节点部分提供调度器、计算节点、通信协议和 Linux 服务工具。模型、推理运行环境和凭据由部署者提供。若要通过浏览器接收多节点推理结果，还需另行准备配套的应用后端、网页客户端、中继服务和账号管理。两个可选集成测试需要已部署的模型和已配置的网络。此实现未提供兼容 OpenAI 的接口。

</details>

## 许可证

本项目采用 [MIT 许可证](LICENSE)。重复生成检测算法改编自 [dsh-loop-detector](https://github.com/viego-qiin/dsh-loop-detector)，详见[第三方许可声明](docs/platform-node/third-party/dsh-loop-detector-LICENSE.txt)。

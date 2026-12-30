# 推理调度实验室 · 局域网部署与验收

一台 Ubuntu 服务器承载网页、账号库、单卡调度器和推理节点。用户在浏览器访问管理员提供的网址，用独立账号提交问题。只有部署或维护服务的人需要登录服务器。地址和网段由部署者填写，下面的地址仅用于示例。

## 先用两个账号验证

1. 在浏览器打开 `http://192.168.10.50:8080/`，将 IP 换为部署地址。使用安装时设置的管理员账号登录。局域网 HTTP 只适用于可信的演示网络，密码、会话和问答均为明文。使用独立的测试密码，不提交敏感信息。
2. 管理员从用户管理中新建 `student1`，用独立浏览器或隐私窗口以该账号登录，按提示更换临时密码。新建和重置密码后都需改密。用户可被停用或重新启用，可调整角色。至少保留一个启用的管理员。
3. 学生选择小模型，提交“只回答数字，2 加 3 等于几？”。查看最近任务中的回答、等待时间、加载时间、输入与输出 Token。待完成后再提交一次，在没有其他操作的情况下核对实例复用。总时长包含等待和推理，加载时间只是其中一项。
4. 学生发起稍长的问题时，管理员从另一个浏览器提交任务。核对一个执行、另一个等待。取消本人排队任务后，确认另一人的任务继续运行。各账号只能查看自己的问题、回答和历史。管理员可查看操作审计。
5. 管理员切换先进先出、驻留优先、代价优先三种策略，试用预热及空闲回收。运行中或已有人排队的模型不能手动回收。重启后确认账号、策略和历史保留。历史页可导出本人最近 1,000 条记录的指标，CSV 省略问题与回答。

一张 GPU 允许多个模型同时驻留。本版每次执行一个任务，每个账号最多有一个排队或运行中的任务。默认排队上限 120 秒，预留显存 512 MiB。请求独立处理，不携带前一轮对话。节点异常时服务会尝试重新启动，未完成的历史任务会标为中断，系统不会自动重跑。

在工作台可查看最近 60 秒显存变化，采样从打开页面时开始。排队提示中的人数按到达顺序统计，实际执行顺序还受策略和资源约束影响。驻留优先、代价优先下，队首等待 30 秒后会获得保护，避免长时间被新请求插队。超过整卡容量的模型会被拒绝。模型占用情况变化时，调度器会重新核对回收条件。

“个人用量”按本人历史推理任务比较三种策略。已知的成功样本参与均值与复用率计算，未取得的计数留空。来自不同模型或不同负载的历史数据不能直接用于策略排名。

## 浏览器证书（仅选用旧 HTTPS 方案时需要）

若服务器使用已受信任的机构证书，直接访问。使用内置安装脚本生成的证书时，管理员在服务器核对以下信息，向使用者单独提供公开的 `ca.crt` 及 SHA-256 指纹。

```bash
openssl x509 -in "$STATE/proxy/tls/ca.crt" -noout -fingerprint -sha256
openssl x509 -in "$STATE/proxy/tls/server.crt" -noout -dates -ext subjectAltName
```

在 Windows 中，可用 PowerShell 对下载的证书计算同一个指纹。下面这条命令只读证书。

```powershell
$ca = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new((Resolve-Path .\llm-lab-ca.crt).Path)
([BitConverter]::ToString([System.Security.Cryptography.SHA256]::Create().ComputeHash($ca.RawData))).Replace("-", ":")
```

指纹一致且本机允许时，双击公开证书，依次选择“安装证书”“当前用户”“将所有的证书都放入下列存储”“受信任的根证书颁发机构”。这会影响使用该信任库的应用。重新打开浏览器，使用与证书匹配的 IP。若地址、证书、时间有误，先联系管理员核对，不要忽略证书错误输入密码。实验结束后可在当前用户证书管理器中按指纹定位并移除本次导入的证书。内置证书有效期一年，过期前重新签发并更新客户端信任。服务器私钥、数据库、整个 state 目录均不得分发。

## 新服务器离线部署

推荐 Ubuntu 22.04 x86_64、系统 Python 3.10、OpenSSL、systemd 用户服务以及已安装可用驱动的 NVIDIA GPU。使用有访问 GPU 权限的普通 Linux 账号。程序包提供前后端、Python 运行依赖、代理和计算节点。需另备合法可用的 GGUF 模型和适配显卡的 Linux llama.cpp 目录，目录直接包含 llama-server、llama-fit-params 和依赖库。先校验随包提供的 SHA256SUMS。解压到自己的全新目录，路径不带空格。示例中的模型路径、运行环境目录、IP 地址、访问网段都需要按实机替换。

```bash
umask 077
tar -xzf llm-lab-ubuntu22.04-x86_64.tar.gz
cd llm-lab
STATE="$PWD/state"
nvidia-smi --query-gpu=index,name,memory.free --format=csv
python3 -B thesis/setup_lab.py init --home "$STATE" --bin "$PWD/compute-node" --gpu 0
python3 -B thesis/setup_lab.py add --home "$STATE" --name qwen06 \
  --model "$HOME/models/Qwen3-0.6B-Q8_0.gguf" --variant Q8_0 \
  --runtime "$HOME/llama.cpp/bin"
python3 -B -m thesis.platform_server --home "$STATE" --init-admin admin
```

保留旧实验配置时，将 STATE 设为原 state 目录并跳过已有的初始化和模型添加。不要删除旧目录引用的计算节点和模型。首次创建管理员密码需 12 至 128 个字符。初始化第一个模型和运行环境后，管理员可在网页添加其余模型，无需中断服务。部署脚本不修改防火墙。

## 运行中管理模型与统计

1. 管理员打开「模型管理」。本地导入时，将来自可信来源的单个 GGUF 放入页面指定的 `$STATE/imports`，用服务所属 Linux 账号操作。文件须为本人所有的普通文件，不可使用链接或允许其他用户写入。点击扫描，核对展示名、量化、唯一标识和兼容环境，确认导入。名称来自 GGUF 元数据，可单独编辑。历史与调度仍使用稳定的计划标识。
2. 从链接下载时使用 Hugging Face 的 `https://huggingface.co/作者/仓库/resolve/main/文件.gguf` 或 ModelScope 的 `https://modelscope.cn/models/作者/仓库/resolve/master/文件.gguf` 格式，替换为真实的公开地址，提供发布者列出的文件 SHA256。不要填写私有链接、密钥或签名。仅支持单文件，最多 32 GiB。下载任务可以取消，校验通过后才进入导入目录。确认导入时会复制一份独立制品，预留两份模型文件的空间。源文件保留，校验完成后由维护者管理。
3. 「运行环境」显示已登记的环境和关联计划。导入会重新核对已装运行库及完整性，复用同一份文件。新增另一套可信的可执行环境仍需 Linux 维护人员使用离线工具准备。只在一张指定的 GPU 上验证计划。验证失败会撤销新登记，其他模型继续可用。模型实际兼容性需再通过一次真实问答验证。
4. 停止提供某版本前，先等其所有任务完成，若仍驻留则在工作台回收。下架后普通用户无法选择或提交，归档后可从「已归档」恢复，再上架。至少保留一个已上架计划。上述操作保留磁盘文件和任务历史，不会删除模型文件。
5. 管理员可在「全局任务」查看用户、模型、执行状态和调度决策，在「运行统计」按时间筛选策略和模型指标并导出 CSV。全局页面与导出均不包含问答正文。以提交时间筛选，推理与管理操作分开计数。压力回收按触发任务统计，空闲超时自动回收单独写入操作日志。显存采样保留近期 24 小时。个人页面仍只显示本人记录。
6. 多用户竞争时，当前单卡每次只执行一个推理。对照实验要统一模型、初始驻留、任务顺序和输入规模。手动单次提问主要用于验证功能；模拟节点不读写真实模型。

## 调度设置与用户额度

管理员在「调度设置」调整排队超时、队首保护、空闲回收、显存预留和实验预算。队列清空且节点空闲后保存，参数写入 SQLite，重启后继续使用。保护时间填 0 表示立即保护队首。到达空闲回收时间后，调度器在无任务时检查并释放空闲模型。节点自身仍有 600 秒空闲回收机制。

实验预算按驻留模型预留量计算，0 表示不额外限制。启用预算后，可新增显存取“真实空闲减去预留”和“实验预算减去已驻留估算”中较小的值。它约束调度时的估算，实际显存由驱动监测，加载后节点可能上调预留。若降低预算前已有较多模型驻留，请先回收。要观察切换，可设定能放下较大单个模型、放不下两个模型之和的预算，依次请求两种模型，查看「全局任务 → 决策」。演示结束可把预算改回 0。

「用户管理 → 额度」可设置其他账号每日推理提交次数，0 表示不限。按北京时间自然日统计，排队后取消、过期、失败仍计入。校验未通过的请求和预热、回收不计入。每人同时最多一个在途任务。普通用户在首页提交问题和查看自己的进度，在任务详情展开调度时间线。旧记录没有时间线的部分不作补填。

「模型管理 → 已归档 → 清理文件」会永久删除该计划独占的模型副本，需输入完整标识并通过文件校验。原始导入文件、共享环境、历史和归档标识保留。清理后需要换一个标识重新导入。仅需暂时移除模型时，使用下架或归档即可。

## 真实单卡调度对照实验

进入解压包中的 llm-lab 目录。另行初始化一个全新的 TRIAL 目录，按前文的 init 和 add 步骤加入两个模型，使用相同的量化、上下文与生成上限，绑定同一张物理卡。网页与实验分别有自己的模型计划、控制套接字和数据。实验目录不得含网页配置、账号库或模拟库。确认这张 GPU 空闲，实验期间避免提交其他任务。下例 STATE 是日常工作台，TRIAL 是已准备好的独立实验目录。结果目录使用全新名称。

```bash
umask 077
TRIAL="$HOME/lab-trial-state"
RESULTS="$HOME/lab-results-$(date +%Y%m%d-%H%M%S)"
python3 -B -m thesis.trials --home "$TRIAL" --models qwen06 qwen17 \
  --budget-mib 3200 --rounds 3 --out "$RESULTS"
```

脚本先测两次预热，记录每个模型的加载先验并清空驻留。每轮轮换三种策略的运行顺序。每批六个虚拟身份同时入队，全部使用同一句合成提问，由真实节点串行推理。M1、M2 按命令的模型顺序对应。每批开始时没有驻留实例，系统文件缓存保留。该实验不测浏览器和登录链路。不同硬件或模型应重选预算。

保留 tasks.csv、decisions.json、metadata.json、summary.csv 和 summary.json。逐条记录的时间相对于本批次或该任务。整批时间、显存采样峰值在六行中重复，统计时按轮次和策略去重。节点加载耗时不含部分校验和调度开销，复用时记 0。P95 使用最近秩，每策略 18 个样本时就是样本最大值。固定负载下的排序不能代表所有实际用户。

核对成功后执行以下命令发布摘要。请先核对两个标签与真实文件相符，网页工作台须已有同标识、同摘要的上架模型。仅替换管理员「对照实验」读取的摘要，原始实验数据与网页任务库保持独立。

```bash
python3 -B -m thesis.publish_trials --home "$STATE" --results "$RESULTS" \
  --labels "Qwen3-0.6B Q8_0" "Qwen3-1.7B Q8_0"
```

### 选择一种网络配置

两种模式均由一个 HTTP 服务读取 `$STATE/network.json`。安装前二选一，保存为 UTF-8 普通文件，权限 0600。使用真实内网地址和允许的子网替换示例值。局域网演示时，在服务器执行

```bash
printf '%s\n' '{"mode":"lan","host":"192.168.10.50","port":8080,"allow":"192.168.10.0/24"}' > "$STATE/network.json"
```

使用租用服务器、仅在自己的笔记本上访问时，改用以下配置。它只监听服务器回环地址，云平台无需向公网开放 8080。

```bash
printf '%s\n' '{"mode":"local","host":"127.0.0.1","port":8080}' > "$STATE/network.json"
```

### 安装和启动

确认旧版没有在途任务，旧版 HTTPS 服务如已安装，用 `systemctl --user disable --now llm-lab-proxy.service llm-lab.service` 停止并保留回退配置。新装服务器跳过这一步。在程序包目录中执行

```bash
chmod 600 "$STATE/network.json"
python3 -B thesis/deploy/install.py install --home "$STATE" --network "$STATE/network.json" --dry-run
python3 -B thesis/deploy/install.py install --home "$STATE" --network "$STATE/network.json"
```

若租用的是不提供 systemd 用户服务的容器，直接在服务器终端运行下方命令，并保持该进程运行。使用预编译包时需匹配 Ubuntu 22.04 x86_64 和 Python 3.10。

```bash
PYTHONPATH="$PWD/vendor" python3 -B -m thesis.platform_server --home "$STATE" --network "$STATE/network.json"
```

### 笔记本访问租用服务器

平台需提供可用的 SSH 端口和本地转发权限。在笔记本的 PowerShell 中替换用户名、SSH 主机和端口，运行

```powershell
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:8080:127.0.0.1:8080 -p 32568 ubuntu@gpu.example.com
```

核对主机信息并登录，保留终端，浏览器打开 `http://127.0.0.1:8080/`。两端端口与配置保持一致。按 Ctrl+C 会断开转发，远端服务由服务器管理。

## 运行维护

```bash
systemctl --user is-enabled llm-lab-http.service
systemctl --user is-active llm-lab-http.service
loginctl show-user "$USER" -p Linger
journalctl --user -u llm-lab-http.service -n 20 --no-pager
```

服务应为 enabled、active。无人登录时自动启动还依赖 Linger=yes。维护前先确认任务结束。修改同一个 network.json 后执行 `systemctl --user restart llm-lab-http.service`，更换网络模式无需重建数据库。临时停用或恢复使用 systemctl --user stop 或 start。移除 HTTP 服务时执行 `python3 -B thesis/deploy/install.py uninstall --http --home "$STATE"`。如保留了原 HTTPS 两个服务，可在停用 HTTP 后用 `systemctl --user enable --now llm-lab.service llm-lab-proxy.service` 恢复。详见 [服务手册](deploy/README.md)。

数据库位于 `$STATE/platform-data/lab.sqlite3`。问答原文、历史指标、用户、会话和审计记录保存在服务器上，文件包含隐私数据。备份前先停服务，复制完整 platform-data 目录到私有备份位置，核对备份后恢复服务。不要将数据库或证书私钥加入源码。网页会话默认有效一小时。初始管理员口令与 Linux 账号无关。

## 从源码开发

前端在 thesis/frontend，使用 Node.js 22.13 或更新的兼容版本，运行 `npm ci`、`npm test`、`npm run build`。Python 使用私有虚拟环境安装 `python3 -m pip install -r thesis/requirements.txt`，另安装 httpx 可运行 API 测试。使用虚拟环境部署时向安装脚本传入 `--venv` 和绝对路径。Linux 下在仓库根目录运行以下测试。

```bash
python3 -B -m unittest discover -s thesis
python3 -B -m unittest discover -s thesis/deploy
```

不接 GPU 练习新版界面时，使用独立目录和以下命令，浏览器访问 `http://127.0.0.1:18766/`。模拟库与正式库隔离。Ubuntu 22.04 离线包可在包根目录先执行 `export PYTHONPATH="$PWD/vendor"`，源码开发则先激活已安装依赖的虚拟环境。

```bash
python3 -B -m thesis.platform_server --demo --home "$HOME/lab-demo" --init-admin admin
python3 -B -m thesis.platform_server --demo --home "$HOME/lab-demo"
```

架构为 Vue 3 与 TypeScript 前端、FastAPI 单进程 HTTP 服务（可选 Nginx HTTPS 入口）、SQLite 账号与历史库和 Rust 计算节点。不要启动多个调度进程访问同一个 GPU 实验目录。旧版练习页只用于对照，不能替代新版网页验收。

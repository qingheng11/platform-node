GPU 节点安装与维护

适用于 Linux x86_64。glibc 要求取决于构建环境。包内 BUILD-INFO.json 记录版本
及程序摘要。compute-node serve 管理本地推理，connect 负责远程登记、上报和接单。

1. 安装

用 sha256sum -c 校验对应的 .tar.gz.sha256，解压到新目录，以普通服务账号执行

    bash ./install.sh
    export PATH="$HOME/.local/bin:$PATH"

安装器使用 Python 3.9 或更高版本，在 ~/.local/lib/compute-node/ 安装程序，
在 ~/.local/bin 注册短命令，在 ~/.config/systemd/user/ 安装两个用户服务。
新 Bash 会话自动使用更新后的 PATH。安装结束不会启动服务。

首次安装时以当前用户创建私有配置。升级时请保留原有文件。

    install -d -m 700 "$HOME/.config/compute-node-service"
    install -m 600 node.example.json "$HOME/.config/compute-node-service/node.json"

替换节点 ID、调度地址、TLS 名称、用户目录及证书绝对路径，私钥权限为 0600。
示例回环地址用于本机或隧道联调。跨机器部署时使用实际可达的调度器地址。
迁移时沿用原身份和数据目录，在 ~/.config/compute-node-service/service.env
设置 XDG_CONFIG_HOME、COMPUTE_NODE_DATA_DIR 和 COMPUTE_NODE_LINK_CONFIG
的绝对路径。新节点先执行 compute-node init，再用 compute-node doctor --json
核对驱动及目录。只有信任调度器提供的完整模型及运行环境清单时才启用示例中的
prepare_sources.accept_published_models。旧配置缺少此字段时默认关闭，仍可使用本地计划。
如需限制来源，可显式设为 false，并配置
prepare_sources.plans、allowed_origins 和按需使用的 mtls_origins。

2. 启动与检查

    compute-node service start --connection
    compute-node service status
    compute-node service status --connection
    compute-node service logs --connection --follow
    compute-node status
    compute-node gpu list
    compute-node plan list
    compute-node model list
    compute-node model show qwen06-auto
    compute-node task list
    compute-node task show <任务UUID>

启动 --connection 会同时启动本机服务。service stop --connection 停止远程连接，
service stop 同时停止两个服务。service enable --connection 开启用户服务自启动。
退出登录后是否继续运行由主机的 systemd 用户服务策略决定。查询脚本请加 --json。
兼容旧命令 model-list、model-estimate、model-cancel 和 model-unload。

3. 准备与推理

调度器下发受信任的准备请求后，节点按清单复用或下载 GGUF 与运行环境，校验大小
和 SHA-256 后写入执行计划。准备完成不代表已加载，提交问题时才按需加载。
本机也可将无取票要求的私有来源清单放到状态目录的 model-sources/<计划名>.json，
再用 compute-node pull <计划名> 准备。使用已有计划时可直接核验和运行。

    compute-node plan validate qwen06-auto
    compute-node model estimate qwen06-auto
    compute-node run qwen06-auto '请只回答 OK'
    compute-node task cancel <任务UUID>
    compute-node model unload qwen06-auto

网页流式结果还需配置 experience_relay_url、experience_relay_token_file，
并接入支持同一协议的后端和网页客户端。未配置的本地问答不需要网页服务。

4. 输出策略

    compute-node generation show
    compute-node generation unlimited
    compute-node generation plan

默认按计划执行。unlimited 对后续任务取消固定输出 Token 限额，仍受上下文容量、
运行时间和协议大小限制。plan 恢复按原计划执行。两种策略都分别检测思考和正文
中的重复循环。因检测而停止且缺失最终用量时，Token 保持未知。第三方 DSH 算法
的授权及适配说明见 licenses/dsh-loop-detector-LICENSE.txt。

5. 升级

管理机先执行 compute-scheduler node drain gpu-1，确认任务已结束后，在节点上执行
compute-node service stop。校验新包，解压后执行 bash ./install.sh --upgrade。
安装器备份被替换的二进制，保留原配置和服务单元。重新启动连接后，核对节点库存，
再由管理机执行 compute-scheduler node resume gpu-1。请将示例节点 ID 换成实际值。

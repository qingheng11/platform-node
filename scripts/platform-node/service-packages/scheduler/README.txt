全局调度器安装与维护

适用于 Linux x86_64。运行调度器不需要 GPU。glibc 要求取决于构建环境。
包内 BUILD-INFO.json 记录版本及程序摘要。

1. 安装

用 sha256sum -c 校验对应的 .tar.gz.sha256，解压到新目录，以普通服务账号执行

    bash ./install.sh
    export PATH="$HOME/.local/bin:$PATH"

安装器使用 Python 3.9 或更高版本，在 ~/.local/lib/compute-scheduler/ 安装程序，
在 ~/.local/bin 注册短命令，在 ~/.config/systemd/user/ 安装用户服务。
新 Bash 会话自动使用更新后的 PATH。安装结束不会启动服务。

把 scheduler.example.json 复制到 ~/.config/compute-scheduler/scheduler.json。
替换示例的用户目录、证书路径、节点、计划和监听地址。state_dir 应提前创建，
归运行账号所有，目录权限 0700，私钥和私有配置权限 0600。
也可以在 ~/.config/compute-scheduler/service.env 中写入绝对路径
COMPUTE_SCHEDULER_CONFIG 和 COMPUTE_GATEWAY_CONFIG 来选择其他配置文件。

短期回环联调可执行 bash remote-test-certs.sh "$HOME/test-pki" gpu-1，
目标目录必须尚不存在。测试证书有效期 7 天。每个节点单独使用自己的证书和私钥，
管理机保留 CA 私钥及调度器私钥。示例中的 127.0.0.1 仅适用于同机或隧道联调。
跨机器部署需配置实际可达的监听地址、TLS 名称和访问策略。

2. 运行

    compute-scheduler service start
    compute-scheduler service status
    compute-scheduler status
    compute-scheduler node list
    compute-scheduler node show gpu-1
    compute-scheduler plan list
    compute-scheduler plan validate qwen06-auto
    compute-scheduler task list
    printf '%s\n' '请只回答 OK' | compute-scheduler submit qwen06-auto
    compute-scheduler task show <任务UUID> --json

短命令从配置读取状态目录。直接调用原始二进制时需显式指定目录，例如
compute-scheduler status /绝对路径/状态目录 --json。查询默认以简表展示，
脚本读取请加 --json。service enable/disable 管理自启动，service logs --follow
查看日志。是否在退出登录后继续运行由主机的 systemd 用户服务策略决定。

3. 模型登记

默认 model_registration 为 manual。登记只保存清单，用户或服务触发准备后才下载。
运行模型时根据资源情况加载或复用推理实例。已有发布系统可显式启用 platform 模式，
并单独配置允许同步的发布证书。manual 模式拒绝自动发布请求。

    compute-scheduler model register /私有目录/登记.json
    compute-scheduler model list
    compute-scheduler model show qwen06-auto
    compute-scheduler model manifest qwen06-auto --json
    compute-scheduler model export qwen06-auto /私有目录/备份.json
    compute-scheduler model disable qwen06-auto
    compute-scheduler model enable qwen06-auto

登记 JSON 应含 model_id、model_variant_id、display_name、plan、os（linux）、
architecture（x86_64）、enabled 及完整 source。包内 publish-model-source.py
可将已批准的计划和带 HTTPS 下载地址的发布信息转换为 source 部分。
model show 显示摘要，manifest 输出脱敏内容。export 创建可重新导入的 0600
私有文件，拒绝覆盖。该文件可能含下载签名，请保存在私有目录，勿提交到仓库。
同一已登记变体保留原计划绑定、资产及运行参数，修改槽位或上下文需做版本迁移。

4. 可选网关与运行环境取票

将 gateway.example.json 复制为 ~/.config/compute-scheduler/gateway.json，
配置独立的双向 TLS 证书及实际模型映射。网关监听回环地址，使用与调度器相同的
服务用户及 state_dir。后端客户端证书和 publisher_certificates 权限分开配置。

    compute-scheduler service start --gateway
    compute-scheduler service logs --gateway --follow

网关保留有限的执行窗口。网页后端需要自己持久保存逻辑任务。若返回可重试的
queue_full 且 accepted=false，请退避后用同一任务 ID 及相同请求重新提交。
重启恢复时仅在确认未派发且明确要求重放时恢复提交。执行结果未知时禁止盲目重放。
普通 CLI 等待仍有时限。网页排队可持续等待，支持通过原任务 ID 查询和取消。

默认不配置取票凭据。若启用受保护的运行环境下载，需在 scheduler.json 同时设置
runtime_ticket_credential_file、runtime_ticket_origin 和 runtime_ticket_service_id。
私有凭据文件使用 0600 权限，api_origin 和 service_id 必须与调度器配置严格匹配。
源站使用 HTTPS，例如 https://api.example.org。默认 pinned_variants 仅用于指定变体。
仅在取票服务已实现授权审核后选择 published_linux_experience。

5. 升级

先暂停新任务并核对队列和执行中任务。依次停止网关（如使用）和调度器，校验新包，
解压后执行 bash ./install.sh --upgrade。安装器在原位置旁备份被替换的二进制，
保留已有服务单元和配置。按调度器、网关的顺序重新启动，再检查 --version、
status、node list 及任务回执。

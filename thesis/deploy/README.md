# Ubuntu 22.04 用户服务

## HTTP 演示与 SSH 远程开发

先在 [工作台手册](../LAN.md) 中根据部署环境选择 lan 或 local，创建 network.json 并初始化管理员。安装命令为 `python3 -B thesis/deploy/install.py install --home "$STATE" --network "$STATE/network.json"`。仅注册 llm-lab-http.service，无需 Nginx 和证书。修改指定文件后重启该服务即可切换。停用并移除时用 `python3 -B thesis/deploy/install.py uninstall --http --home "$STATE"`。切勿在公网直接暴露此 HTTP 服务。

## 可选 HTTPS 部署

以下命令在项目根目录执行，使用普通账号。示例先限制在本机，仅用于模拟。正式使用前完成管理员初始化，并准备单卡实验目录和模型。部署脚本不修改系统 Nginx、系统防火墙、用户登录策略或管理员口令。

## 准备与预检

项目根目录应包含 `thesis/platform_server.py`、编译好的网页和 `vendor/` 的依赖。也可加 `--venv /绝对路径/.venv` 使用现有 Python 环境。使用用户私有的 Linux 目录，实验目录权限为 0700。父目录不可由其他账号改写。路径采用不带空格的英文、数字及 `_-.+`。

```bash
STATE="$HOME/.local/share/llm-lab"
python3 -B thesis/deploy/install.py install --home "$STATE" \
  --ip 127.0.0.1 --allow 127.0.0.1/32 --demo --dry-run
```

预检在临时目录生成配置及测试证书，运行后自动清理，不注册服务。默认检查 `/usr/sbin/nginx`。未安装时预检会提示跳过 Nginx 校验，正式安装需要可用程序。也可追加 `--nginx /绝对路径/nginx --lib-dir /绝对路径/lib` 选用可信的本地程序和私有库，库目录只对代理生效。

## 安装与核对

去掉 `--dry-run` 安装。保留 `--demo` 表示模拟，去掉后转为实际实验。内网使用时将 `--ip` 换为本机内网 IPv4 地址，`--allow` 换为允许访问的内网设备地址或网段，可重复指定。建议先授权单台终端的 /32。仅在获准环境开放。

首次安装可传 `--cert /路径/fullchain.pem --key /路径/server.key`，证书应包含目标 IP 的 SAN，私钥为当前用户所有的 0600 无口令 PEM 文件，使用前应确认签发链和有效期。省略两项时生成专用 CA 和有效期一年的服务器证书。生成后仅保留本次服务器私钥，临时 CA 签名私钥随即销毁。通过可信渠道向指定终端提供 `$STATE/proxy/tls/ca.crt`，核对指纹后按本机规定信任它。不要分发 `server.key`、整个目录或用户凭据。

```bash
systemctl --user is-enabled llm-lab.service llm-lab-proxy.service
systemctl --user is-active llm-lab.service llm-lab-proxy.service
loginctl show-user "$USER" -p Linger
openssl x509 -in "$STATE/proxy/tls/ca.crt" -noout -fingerprint -sha256
curl --noproxy '*' --cacert "$STATE/proxy/tls/ca.crt" https://127.0.0.1:19443/
```

最后两行适用于本机生成证书的示例。内网验证应在获准终端上使用实际 HTTPS 地址和相应公开 CA 文件。直接访问后端端口不能代替代理验证。两份用户服务绑定 `default.target`，失败后每 8 秒重试。只有用户管理器开机可用时才能做到无人登录也启动。若 `Linger=no`，请按组织的用户服务策略处理。安装只读取这一状态。

## 卸载与更新

```bash
python3 -B thesis/deploy/install.py uninstall --home "$STATE"
```

卸载会停止两个服务，先等待所有任务结束。保留数据库、模型、日志、代理配置及证书。相同地址、允许范围和配置可复用原代理目录，重装时省略证书参数。更换证书、地址或访问范围前，请在停用后将旧代理目录完整备份到私有位置，再使用新配置安装。使用新的 CA 时需重新核对和替换原有信任。

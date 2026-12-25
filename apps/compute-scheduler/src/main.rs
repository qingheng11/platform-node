use std::process::ExitCode;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod admission;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod gateway;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod local;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod manifest;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod node;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod output;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod queue;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod ticket;

const HELP: &str = "全局调度服务

常用查询（末尾加 --json 输出当前查询的结构化数据）
  compute-scheduler status <状态目录>                 运行、节点和任务数量
  compute-scheduler node <状态目录> list              节点接单状态
  compute-scheduler node <状态目录> show <节点ID>     单节点资源和模型
  compute-scheduler model <状态目录> list             已登记的体验模型
  compute-scheduler model <状态目录> show <计划名>   单模型登记、状态和能力摘要
  compute-scheduler model <状态目录> manifest <计划名>  完整脱敏下载与运行清单
  compute-scheduler task <状态目录> list              当前保留的任务
  compute-scheduler task <状态目录> show <任务UUID>  任务状态和用量
  compute-scheduler plan <状态目录> list              各计划的节点准备情况
  compute-scheduler plan <状态目录> validate <计划名>  核对单计划的节点状态

模型登记与维护
  compute-scheduler model <状态目录> register <发布清单.json>
  compute-scheduler model <状态目录> export <计划名> <新文件.json>
  compute-scheduler model <状态目录> enable | disable <计划名>
  compute-scheduler model <状态目录> disable <模型ID> <变体ID>
  compute-scheduler node <状态目录> drain | resume <节点ID>
  compute-scheduler task <状态目录> cancel <任务UUID>
  catalog 与 model 等价，task <状态目录> <任务UUID> 继续可用。
  model show / manifest 均支持用 <模型ID> <变体ID> 定位。
  show --json 仍为摘要，manifest --json 包含完整脱敏 source 清单。
  默认由管理员手动登记；平台发布不会自动修改调度器登记。
  export 输出含原始下载地址的私有文件，权限 0600，拒绝覆盖；不要公开转发。
  register 可调整名称、启停及同制品下载地址；既有模型的资产和运行参数保持版本保护。

服务与诊断
  compute-scheduler serve <配置文件>
  compute-scheduler gateway <独立 HTTPS 网关配置文件>
  compute-scheduler submit <状态目录> <计划名> [任务UUID] < 提示文件
  compute-scheduler submit-web <状态目录> <计划名> <浏览器Endpoint ID> [任务UUID] < 提示文件
  compute-scheduler --version

安装后的短命令会自动填写状态目录。提交命令默认输出 JSON。";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => println!("{HELP}"),
        [flag] if flag == "--help" || flag == "-h" => println!("{HELP}"),
        [flag] if flag == "--version" => {
            println!("compute-scheduler {}", env!("CARGO_PKG_VERSION"))
        }
        _ => {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            let result = local::run(&args);
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            let result: Result<(), String> = Err("调度服务当前仅支持 Linux x86_64。".into());
            if let Err(error) = result {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod cli_output;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod doctor;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod generation_policy;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod gpu_scope;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod lifecycle;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod local_model;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod model_pool;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod model_stream;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod private_fs;
#[cfg(all(target_os = "linux", target_arch = "x86_64", feature = "platform"))]
mod pull;
#[cfg(all(target_os = "linux", target_arch = "x86_64", feature = "platform"))]
mod remote;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod repetition_guard;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod resource_plan;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod state;
#[cfg(all(target_os = "linux", target_arch = "x86_64", feature = "platform"))]
mod web_result;

use std::{ffi::OsString, path::PathBuf, process::ExitCode};

const HELP: &str = "计算节点

用法：compute-node <命令> [--data-dir 绝对路径] [--json]

  status                         查看本机服务状态
  model list                     查看已安装模型、运行状态和支持模式
  model show <计划名>            查看单个模型的计划及运行详情
  model unload <计划名>          卸载空闲模型
  model estimate <计划名>        评估本机资源，不加载模型
  pull <计划名>                  下载并校验模型和运行环境
  run <计划名> <提示词>          执行一次本机问答
  task list                      查看正在执行的任务
  task show <任务UUID>           查看单个活动任务
  task cancel <任务UUID>         请求停止任务
  gpu list                       查看显卡与模型占用
  plan list                      查看本机计划和文件准备状态
  plan show <计划名>             查看执行配置
  plan validate <计划名>         校验模型和环境 SHA-256
  doctor                         检查硬件与节点目录
  generation show               查看节点输出策略与 DSH 检测状态
  generation unlimited          不设固定输出 Token 上限，开启 DSH 检测
  generation plan               恢复按发布计划输出，保留 DSH 检测

服务与诊断
  init                           初始化本机节点
  serve                          前台运行本机服务
  connect <调度连接配置>         连接调度器并接收任务
  stop                           停止本机节点
  gpu inventory                  输出调度使用的显卡 JSON
  model-check <计划绝对路径>     加载并执行固定问答后停止
  --version                      显示版本
  --help                         显示帮助

常用查看命令默认输出简表，--json 提供完整机器可读数据。
原 model-list、model-estimate、model-cancel、model-unload 命令继续可用。";

enum Command {
    Help,
    Version,
    Local {
        action: String,
        data_dir: Option<PathBuf>,
        model_spec: Option<PathBuf>,
        model_args: Vec<String>,
        expected_run: Option<String>,
        json: bool,
    },
}

fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments: Vec<_> = arguments.into_iter().collect();
    let aliases = match arguments.first().and_then(|value| value.to_str()) {
        Some("model") => Some((
            "model",
            &[
                ("list", "model-list"),
                ("show", "model-show"),
                ("unload", "model-unload"),
                ("estimate", "model-estimate"),
            ][..],
        )),
        Some("task") => Some((
            "task",
            &[
                ("list", "task-list"),
                ("show", "task-show"),
                ("cancel", "model-cancel"),
            ][..],
        )),
        _ => None,
    };
    if let Some((group, commands)) = aliases {
        let sub = arguments.get(1).and_then(|value| value.to_str());
        let action = commands
            .iter()
            .find(|(name, _)| Some(*name) == sub)
            .map(|(_, action)| *action)
            .ok_or_else(|| format!("请使用 compute-node {group} 的有效子命令，详见 --help。"))?;
        arguments.splice(..2, [OsString::from(action)]);
    }
    let arguments: Vec<_> = arguments.iter().map(|value| value.to_str()).collect();
    match arguments.as_slice() {
        [] | [Some("--help" | "-h")] => Ok(Command::Help),
        [Some("--version" | "-V")] => Ok(Command::Version),
        [Some(
            action @ ("init"
            | "serve"
            | "connect"
            | "status"
            | "stop"
            | "doctor"
            | "generation"
            | "model-check"
            | "model-run"
            | "run"
            | "model-run-stdin"
            | "model-estimate"
            | "model-list"
            | "model-show"
            | "task-list"
            | "task-show"
            | "model-cancel"
            | "model-unload"
            | "gpu"
            | "plan"
            | "pull"
            | "pull-received"
            | "model-prewarm"
            | "model-run-stream-stdin"
            | "model-stream-events"),
        ), options @ ..] => {
            #[cfg(not(feature = "platform"))]
            if matches!(*action, "pull" | "pull-received" | "connect") {
                return Err("本机构建未启用平台命令，请执行 compute-node --help。".into());
            }
            let mut data_dir = None;
            let mut json = false;
            let mut expected_run = None;
            let mut index = 0;
            let model_spec = if *action == "model-check" {
                let path = options
                    .first()
                    .and_then(|value| *value)
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or("model-check 需要本机模型计划绝对路径。")?;
                index += 1;
                Some(path)
            } else {
                None
            };
            let model_count = match *action {
                "model-run" => 3,
                "run" => 2,
                "model-run-stdin" | "model-stream-events" => 2,
                "model-run-stream-stdin" => 4,
                "plan" if matches!(options.first(), Some(Some("validate" | "show"))) => 2,
                "plan" | "pull" | "pull-received" | "model-prewarm" => 1,
                "model-estimate" | "model-cancel" | "model-unload" | "model-show" | "task-show"
                | "gpu" | "connect" | "generation" => 1,
                _ => 0,
            };
            let model_args = options
                .get(index..index + model_count)
                .and_then(|items| {
                    items
                        .iter()
                        .map(|item| item.map(str::to_owned))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or("模型命令参数不足或不是 UTF-8。")?;
            index += model_count;
            if *action == "gpu" && !matches!(model_args[0].as_str(), "list" | "inventory") {
                return Err("请使用 compute-node gpu list 或 gpu inventory。".into());
            }
            if *action == "generation"
                && !matches!(model_args[0].as_str(), "show" | "unlimited" | "plan")
            {
                return Err("请使用 compute-node generation show、unlimited 或 plan。".into());
            }
            while index < options.len() {
                match options[index] {
                    Some("--json") if !json && !matches!(*action, "serve" | "connect") => {
                        json = true
                    }
                    Some("--expected-run")
                        if expected_run.is_none()
                            && matches!(
                                *action,
                                "model-run-stdin"
                                    | "model-cancel"
                                    | "model-prewarm"
                                    | "model-run-stream-stdin"
                                    | "model-stream-events"
                            ) =>
                    {
                        index += 1;
                        expected_run = Some(
                            options
                                .get(index)
                                .and_then(|value| *value)
                                .ok_or("--expected-run 需要节点运行 UUID。")?
                                .to_owned(),
                        );
                    }
                    Some("--data-dir") if data_dir.is_none() => {
                        index += 1;
                        let Some(Some(value)) = options.get(index) else {
                            return Err("--data-dir 缺少绝对路径。".into());
                        };
                        data_dir = Some(PathBuf::from(value));
                    }
                    _ => return Err("节点参数无效或重复，请执行 compute-node --help。".into()),
                }
                index += 1;
            }
            Ok(Command::Local {
                action: (*action).into(),
                data_dir,
                model_spec,
                model_args,
                expected_run,
                json,
            })
        }
        _ => Err("命令或参数无效，请执行 compute-node --help。".into()),
    }
}

fn execute() -> Result<(), String> {
    match parse(std::env::args_os().skip(1))? {
        Command::Help => {
            for line in HELP.lines() {
                #[cfg(not(feature = "platform"))]
                if line.starts_with("  pull ") || line.starts_with("  connect ") {
                    continue;
                }
                println!("{line}");
            }
        }
        Command::Version => println!("compute-node {}", env!("CARGO_PKG_VERSION")),
        Command::Local {
            action,
            data_dir,
            model_spec,
            model_args,
            expected_run,
            json,
        } => {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            run_local(
                &action,
                data_dir,
                model_spec,
                model_args,
                expected_run,
                json,
            )?;
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            {
                let _ = (action, data_dir, model_spec, model_args, expected_run, json);
                return Err("平台节点当前仅支持 Linux x86_64。".into());
            }
        }
    }
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn run_local(
    action: &str,
    data_dir: Option<PathBuf>,
    model_spec: Option<PathBuf>,
    model_args: Vec<String>,
    expected_run: Option<String>,
    json: bool,
) -> Result<(), String> {
    if action == "doctor" {
        return doctor::run(data_dir, json);
    }
    if action == "init" {
        let (paths, installation) = state::initialize(data_dir)?;
        if json {
            println!(
                "{}",
                serde_json::json!({"schema_version":1,"installation":installation,"paths":paths,
                "platform_registration":"not_implemented","platform_tasks_ready":false})
            );
        } else {
            println!("本机节点初始化完成。");
            println!("安装身份：{}", installation.installation_id);
            println!("数据目录：{}", paths.state.display());
        }
        return Ok(());
    }
    let paths = state::resolve(data_dir)?;
    if action == "generation" {
        state::require_installation(&paths)?;
        state::validate_existing_paths(&paths)?;
        match model_args[0].as_str() {
            "unlimited" => {
                generation_policy::set(&paths, generation_policy::OutputLimit::Unlimited)?
            }
            "plan" => generation_policy::set(&paths, generation_policy::OutputLimit::Plan)?,
            "show" => {}
            _ => unreachable!(),
        }
        let view = generation_policy::view(&paths)?;
        cli_output::print(&view, json, cli_output::format_generation_policy);
        return Ok(());
    }
    #[cfg(feature = "platform")]
    if matches!(action, "pull" | "pull-received") {
        state::require_installation(&paths)?;
        state::validate_existing_paths(&paths)?;
        let plan = if action == "pull" {
            local_model::resolve_legacy_alias(&paths.state.join("model-sources"), &model_args[0])
        } else {
            &model_args[0]
        };
        let result = lifecycle::runtime()?.block_on(pull::install(
            &paths,
            plan,
            action == "pull-received",
            !json,
        ));
        let report = match result {
            Ok(report) => report,
            Err(pull::InstallError::RuntimeTicketRequired) if action == "pull-received" && json => {
                println!(
                    "{}",
                    serde_json::json!({"plan":plan,"status":"runtime_ticket_required"})
                );
                return Ok(());
            }
            Err(error) => return Err(error.to_string()),
        };
        if json {
            println!(
                "{}",
                serde_json::to_string(&report).map_err(|e| e.to_string())?
            );
        } else {
            println!(
                "计划 {} 已就绪，下载 {} 字节，复用 {} 字节。",
                report.plan, report.downloaded_bytes, report.reused_bytes
            );
        }
        return Ok(());
    }
    if action == "gpu" && model_args[0] == "inventory" {
        let gpus = gpu_scope::gpu_inventory()?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "gpus": gpus }))
                .map_err(|error| error.to_string())?
        );
        return Ok(());
    }
    #[cfg(feature = "platform")]
    if action == "connect" {
        state::require_installation(&paths)?;
        return remote::run(PathBuf::from(&model_args[0]), paths);
    }
    if action == "plan" {
        state::validate_existing_paths(&paths)?;
        let result = match model_args.as_slice() {
            [sub] if sub == "list" => {
                if json {
                    serde_json::json!({"plan_assets": local_model::plan_assets(&paths)?})
                } else {
                    let view = cli_output::models(&paths, None)?;
                    println!("{}", cli_output::format_models(&view));
                    return Ok(());
                }
            }
            [sub, plan] if sub == "show" => {
                let view = cli_output::model(&paths, plan, None)?;
                cli_output::print(&view, json, cli_output::format_model);
                return Ok(());
            }
            [sub, plan] if sub == "validate" => {
                let plan =
                    local_model::resolve_legacy_alias(&paths.state.join("model-plans"), plan);
                local_model::local_plan(&paths, plan)?.verify(&paths)?;
                if !json {
                    println!("计划 {plan} 的模型和运行环境 SHA-256 校验通过。");
                    return Ok(());
                }
                serde_json::json!({"plan": plan, "verified": true})
            }
            _ => {
                return Err(
                    "请使用 compute-node plan list、show <计划名> 或 validate <计划名>。".into(),
                )
            }
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if matches!(action, "model-show" | "task-list" | "task-show")
        || (action == "model-list" && !json)
    {
        state::validate_existing_paths(&paths)?;
        let status = lifecycle::status(paths.clone())?;
        let live = if status.local_status == "running" {
            Some(lifecycle::model_request(
                paths.clone(),
                model_pool::ModelRequest::List,
                None,
            )?)
        } else {
            None
        };
        match action {
            "model-list" => {
                let view = cli_output::models(&paths, live.as_ref())?;
                println!("{}", cli_output::format_models(&view));
            }
            "model-show" => {
                let view = cli_output::model(&paths, &model_args[0], live.as_ref())?;
                cli_output::print(&view, json, cli_output::format_model);
            }
            "task-list" => {
                let view = cli_output::tasks(live.as_ref());
                cli_output::print(&view, json, cli_output::format_tasks);
            }
            "task-show" => {
                let id = &model_args[0];
                uuid::Uuid::parse_str(id).map_err(|_| "任务 UUID 无效。")?;
                let view = cli_output::tasks(live.as_ref());
                let task = view["tasks"]
                    .as_array()
                    .and_then(|rows| {
                        rows.iter()
                            .find(|task| task["task_id"].as_str() == Some(id))
                    })
                    .ok_or("当前活动任务中没有该 UUID，可在调度器查询任务回执。")?;
                cli_output::print(task, json, cli_output::format_task);
            }
            _ => unreachable!(),
        }
        return Ok(());
    }
    if let Some(spec) = model_spec {
        return local_model::check(paths, &spec, json);
    }
    use model_pool::ModelRequest;
    use std::io::Read;
    let mut model_args = model_args;
    let action = if action == "run" {
        model_args.insert(1, uuid::Uuid::new_v4().to_string());
        "model-run"
    } else {
        action
    };
    let model = match (action, model_args.as_slice()) {
        ("model-run", [plan, task_id, prompt]) => Some(ModelRequest::Infer {
            plan: plan.clone(),
            task_id: task_id.clone(),
            prompt: prompt.clone(),
            streaming: None,
        }),
        ("model-run-stdin" | "model-run-stream-stdin", [plan, task_id, rest @ ..]) => {
            let mut prompt = String::new();
            std::io::stdin()
                .take(2049)
                .read_to_string(&mut prompt)
                .map_err(|_| "提示输入无效，请提供 UTF-8 文本。")?;
            if prompt.trim().is_empty() || prompt.len() > 2048 {
                return Err("提示必须非空且不超过 2048 字节。".into());
            }
            let streaming = match rest {
                [] => None,
                [attempt, mode] => {
                    let attempt =
                        uuid::Uuid::parse_str(attempt).map_err(|_| "流式执行编号无效。")?;
                    let mode = serde_json::from_value(serde_json::json!(mode))
                        .map_err(|_| "流式模式无效。")?;
                    Some(model_pool::Streaming { attempt, mode })
                }
                _ => return Err("流式参数无效。".into()),
            };
            Some(ModelRequest::Infer {
                plan: plan.clone(),
                task_id: task_id.clone(),
                prompt,
                streaming,
            })
        }
        ("model-stream-events", [attempt, after]) => Some(ModelRequest::StreamEvents {
            attempt: uuid::Uuid::parse_str(attempt).map_err(|_| "流式执行编号无效。")?,
            after: after.parse().map_err(|_| "流式游标无效。")?,
        }),
        ("model-list", []) => Some(ModelRequest::List),
        ("model-prewarm", [plan]) => Some(ModelRequest::Prewarm { plan: plan.clone() }),
        ("model-estimate", [plan]) => Some(ModelRequest::Estimate { plan: plan.clone() }),
        ("gpu", [_]) => Some(ModelRequest::GpuList),
        ("model-cancel", [task_id]) => Some(ModelRequest::Cancel {
            task_id: task_id.clone(),
        }),
        ("model-unload", [plan]) => Some(ModelRequest::Unload { plan: plan.clone() }),
        _ => None,
    };
    if let Some(request) = model {
        let expected_run = expected_run
            .as_deref()
            .map(uuid::Uuid::parse_str)
            .transpose()
            .map_err(|_| "--expected-run 需要节点运行 UUID。")?;
        let result = lifecycle::model_request(paths.clone(), request, expected_run)?;
        if !json {
            if action == "gpu" {
                println!("{}", cli_output::format_gpus(&paths, &result));
                return Ok(());
            }
            if action == "model-unload" {
                println!("计划 {} 的模型已卸载。", model_args[0]);
                return Ok(());
            }
            if action == "model-cancel" {
                println!("已请求停止任务 {}。", model_args[0]);
                return Ok(());
            }
            if action == "model-estimate" {
                println!("{}", cli_output::format_estimate(&result));
                return Ok(());
            }
            if let Some(text) = cli_output::format_answer(&result["answer"]) {
                println!("{text}");
                return Ok(());
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if action == "serve" {
        return lifecycle::serve(paths);
    }
    let view = if action == "stop" {
        lifecycle::stop(paths)?
    } else {
        lifecycle::status(paths)?
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&view).map_err(|_| "状态编码失败。")?
        );
    } else {
        let status = match view.local_status.as_str() {
            "uninitialized" => "尚未初始化",
            "running" => "正在响应（本机）",
            "stopped" => "已停止",
            _ => "无法确认本机进程响应",
        };
        println!("本机节点状态：{status}");
        if let Some(record) = view.runtime {
            println!("启动代次：{} · PID {}", record.generation, record.pid);
        }
        println!("数据目录：{}", view.paths.state.display());
        println!("模型和任务详情请使用 model list、task list 或 gpu list。");
    }
    Ok(())
}

fn main() -> ExitCode {
    match execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn command(args: &[&str]) -> Command {
        parse(args.iter().map(OsString::from)).unwrap()
    }

    #[test]
    fn grouped_model_and_task_commands_keep_machine_output_option() {
        for (args, expected) in [
            (&["model", "list", "--json"][..], "model-list"),
            (&["model", "show", "small", "--json"][..], "model-show"),
            (&["task", "list", "--json"][..], "task-list"),
            (&["task", "show", "uuid", "--json"][..], "task-show"),
        ] {
            let Command::Local { action, json, .. } = command(args) else {
                panic!("expected local command");
            };
            assert_eq!(action, expected);
            assert!(json);
        }
    }

    #[test]
    fn legacy_commands_and_plan_show_remain_accepted() {
        let Command::Local { action, json, .. } = command(&["model-list", "--json"]) else {
            panic!("expected legacy model command");
        };
        assert_eq!(action, "model-list");
        assert!(json);
        let Command::Local { model_args, .. } = command(&["plan", "show", "small"]) else {
            panic!("expected plan show command");
        };
        assert_eq!(model_args, ["show", "small"]);
        assert!(parse([OsString::from("model"), OsString::from("unknown")]).is_err());
    }

    #[test]
    fn generation_policy_commands_are_explicit_and_reject_unknown_modes() {
        for sub in ["show", "unlimited", "plan"] {
            let Command::Local {
                action,
                model_args,
                json,
                ..
            } = command(&["generation", sub, "--json"])
            else {
                panic!("expected generation policy command");
            };
            assert_eq!(action, "generation");
            assert_eq!(model_args, [sub]);
            assert!(json);
        }
        assert!(parse([
            OsString::from("generation"),
            OsString::from("disable-guard")
        ])
        .is_err());
        assert!(parse([OsString::from("generation")]).is_err());
        assert!(parse([
            OsString::from("generation"),
            OsString::from("unlimited"),
            OsString::from("show")
        ])
        .is_err());
    }
}

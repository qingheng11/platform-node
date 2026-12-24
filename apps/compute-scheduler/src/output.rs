use serde_json::{json, Value};

pub enum View {
    Status,
    Nodes,
    Node(String),
    NodeAction,
    Models,
    Model(Vec<String>),
    Manifest(Vec<String>),
    Plans,
    Plan,
    Tasks,
    Task,
    Json,
}

pub fn print(view: View, value: &Value, json_output: bool) -> Result<(), String> {
    let value = select(&view, value)?;
    let text = if json_output || matches!(view, View::Json) {
        serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?
    } else {
        render(&view, &value)
    };
    println!("{text}");
    Ok(())
}

fn select(view: &View, value: &Value) -> Result<Value, String> {
    match view {
        View::Nodes => Ok(json!({"nodes": value["nodes"]})),
        View::Node(id) => value["nodes"]
            .as_array()
            .and_then(|nodes| nodes.iter().find(|node| node["id"].as_str() == Some(id)))
            .cloned()
            .ok_or_else(|| "未找到登记节点。".into()),
        View::Model(selector) | View::Manifest(selector) => {
            let models: Vec<_> = rows(value, "models")
                .iter()
                .filter(|model| match selector.as_slice() {
                    [plan] => {
                        model["plan"].as_str() == Some(plan)
                            || model["model_id"].as_str() == Some(plan)
                    }
                    [model_id, variant] => {
                        model["model_id"].as_str() == Some(model_id)
                            && model["model_variant_id"].as_str() == Some(variant)
                    }
                    _ => false,
                })
                .collect();
            match models.as_slice() {
                [model] => {
                    let mut model = (*model).clone();
                    if matches!(view, View::Model(_)) {
                        let fields = model.as_object_mut().expect("model object");
                        fields.remove("source");
                        fields.remove("manifest_origin");
                    }
                    Ok(model)
                }
                [] => Err("未找到登记模型，请使用 model list 查看计划名称。".into()),
                _ => Err("该模型有多个变体，请使用 model show <模型ID> <变体ID>。".into()),
            }
        }
        _ => Ok(value.clone()),
    }
}

fn render(view: &View, value: &Value) -> String {
    match view {
        View::Status => render_status(value),
        View::Nodes => render_nodes(value),
        View::Node(_) => render_node(value),
        View::NodeAction => format!(
            "节点 {} · {} · 活动任务 {}",
            text(value, "node"),
            drain_state(value),
            number(value, "active_tasks")
        ),
        View::Models => render_models(value),
        View::Model(_) => render_model(value),
        View::Manifest(_) => format!(
            "{}\n{}",
            render_model(value),
            crate::manifest::render_manifest(&value["source"])
        ),
        View::Plans => render_plans(value, false),
        View::Plan => render_plans(value, true),
        View::Tasks => render_tasks(value),
        View::Task => render_task(value),
        View::Json => unreachable!("JSON output is formatted before rendering"),
    }
}

fn rows<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("未知")
}

fn number(value: &Value, key: &str) -> String {
    value[key]
        .as_u64()
        .map_or_else(|| "未知".into(), |number| number.to_string())
}

fn online(node: &Value) -> bool {
    node["inventory"].is_object()
}

fn drain_state(node: &Value) -> &'static str {
    if node["drained"] == true {
        "已排空"
    } else if node["draining"] == true {
        "排空中"
    } else {
        "接单中"
    }
}

fn node_state(node: &Value) -> &'static str {
    if !online(node) {
        "离线"
    } else {
        drain_state(node)
    }
}

fn render_status(value: &Value) -> String {
    let nodes = rows(value, "nodes");
    let online_count = nodes.iter().filter(|node| online(node)).count();
    let draining = nodes.iter().filter(|node| node["draining"] == true).count();
    let models = rows(value, "published_models");
    let enabled = models
        .iter()
        .filter(|model| model["enabled"] == true)
        .count();
    let available = models
        .iter()
        .filter(|model| model["service_available"] == true)
        .count();
    let registration = match value["model_registration"].as_str() {
        Some("manual") => "管理员手动登记",
        Some("platform") => "平台同步登记",
        _ => "旧版登记模式",
    };
    format!(
        "调度器 正在响应 · {registration}\n节点 {online_count}/{} 在线 · {draining} 台排空\n模型 {enabled} 个已开放 · {available} 个服务可用\n任务 {} 个排队 · {} 个执行中\n详情使用 node list、model list、task list，完整诊断使用 status --json。",
        nodes.len(),
        number(value, "queued"),
        number(value, "dispatched")
    )
}

fn render_nodes(value: &Value) -> String {
    let nodes = rows(value, "nodes");
    if nodes.is_empty() {
        return "尚未登记节点。".into();
    }
    let mut lines = vec!["节点 · 状态 · 活动任务 · GPU · 已缓存计划".into()];
    for node in nodes {
        let inventory = &node["inventory"];
        let cached = inventory["plan_assets"]
            .as_object()
            .map(|assets| assets.values().filter(|ready| **ready == true).count());
        let gpu_count = inventory["gpus"].as_array().map(Vec::len);
        lines.push(format!(
            "{} · {} · {} · {} · {}",
            text(node, "id"),
            node_state(node),
            number(node, "active_tasks"),
            gpu_count.map_or_else(|| "未知".into(), |count| count.to_string()),
            cached.map_or_else(|| "未知".into(), |count| count.to_string())
        ));
    }
    lines.join("\n")
}

fn gib(value: &Value) -> String {
    value.as_u64().map_or_else(
        || "未知".into(),
        |bytes| format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0),
    )
}

fn render_node(value: &Value) -> String {
    let mut lines = vec![
        format!("节点 {} · {}", text(value, "id"), node_state(value)),
        format!("活动任务 {}", number(value, "active_tasks")),
    ];
    if let Some(error) = value["last_error"].as_str() {
        lines.push(format!("最近错误 {error}"));
    }
    if !online(value) {
        lines.push("等待节点上报最新资源。".into());
        return lines.join("\n");
    }
    let inventory = &value["inventory"];
    for gpu in rows(inventory, "gpus") {
        lines.push(format!(
            "GPU {} · {} · 可用 {} / 总计 {}",
            number(gpu, "index"),
            text(gpu, "name"),
            gib(&gpu["vram_free_bytes"]),
            gib(&gpu["vram_total_bytes"])
        ));
    }
    let assets = inventory["plan_assets"].as_object();
    for plan in rows(value, "plans") {
        let Some(plan) = plan.as_str() else { continue };
        let state = match assets
            .and_then(|assets| assets.get(plan))
            .and_then(Value::as_bool)
        {
            Some(true) => "文件已齐备",
            Some(false) => "文件待准备",
            None => "文件状态未上报",
        };
        lines.push(format!("计划 {plan} · {state}"));
    }
    lines.push(format!("模型实例 {}", rows(inventory, "models").len()));
    for model in rows(inventory, "models") {
        lines.push(format!(
            "  {} · {} · 槽位 {}/{}",
            text(model, "plan"),
            model_state(model),
            number(model, "slots_used"),
            number(model, "slots_total")
        ));
    }
    lines.join("\n")
}

fn model_state(model: &Value) -> &str {
    if model["unloading"] == true {
        return "卸载中";
    }
    if model["slots_used"].as_u64().is_some_and(|used| used > 0) {
        return "执行中";
    }
    match model["instance"]["phase"].as_str() {
        Some("loading" | "starting") => "加载中",
        Some("ready" | "idle") => "已加载",
        Some("stopping" | "unloading") => "卸载中",
        Some("stopped") => "已停止",
        Some("quarantined") => "待检查",
        _ => "未知",
    }
}

fn service(model: &Value) -> &'static str {
    if model["enabled"] == false {
        "未开放"
    } else if model["service_available"] == true {
        "服务可用"
    } else {
        "服务暂不可用"
    }
}

fn disk_state(value: &Value) -> &str {
    match value.as_str() {
        Some("warm") => "已加载",
        Some("cached") => "已缓存",
        Some("available_to_prepare") => "可自动准备",
        Some("preparing") => "准备中",
        Some("failed") => "准备失败",
        Some("timed_out") => "准备超时",
        Some("unavailable") => "暂不可准备",
        _ => "未知",
    }
}

fn modes(model: &Value) -> String {
    let capabilities = &model["capabilities"];
    let supported = model["supported_modes"]
        .as_array()
        .or_else(|| capabilities["supported_modes"].as_array());
    let Some(supported) = supported else {
        return "未上报".into();
    };
    if supported.is_empty() {
        return "暂无可用模式".into();
    }
    supported
        .iter()
        .map(|mode| match mode.as_str() {
            Some("NORMAL") => "普通",
            Some("THINKING") => "思考",
            Some(mode) => mode,
            None => "未知",
        })
        .collect::<Vec<_>>()
        .join("、")
}

fn streaming(model: &Value) -> &'static str {
    match model["streaming"]
        .as_bool()
        .or_else(|| model["capabilities"]["streaming"].as_bool())
    {
        Some(true) => "流式",
        Some(false) => "整段返回",
        None => "未上报",
    }
}

fn render_models(value: &Value) -> String {
    let models = rows(value, "models");
    if models.is_empty() {
        return "尚未登记体验模型。".into();
    }
    let mut lines = vec!["模型 · 计划 · 服务 · 文件准备 · 模式 · 输出".into()];
    for model in models {
        lines.push(format!(
            "{} · {} · {} · {} · {} · {}",
            text(model, "display_name"),
            text(model, "plan"),
            service(model),
            disk_state(&model["prepare_state"]),
            modes(model),
            streaming(model)
        ));
    }
    lines.join("\n")
}

fn render_model(value: &Value) -> String {
    let mut lines = vec![
        format!("模型 {} · {}", text(value, "display_name"), service(value)),
        format!("计划 {}", text(value, "plan")),
        format!("模型 ID {}", text(value, "model_id")),
        format!("变体 ID {}", text(value, "model_variant_id")),
        format!(
            "平台 {} / {}",
            text(value, "os"),
            text(value, "architecture")
        ),
        format!("文件 {}", disk_state(&value["prepare_state"])),
        format!("模式 {} · 输出 {}", modes(value), streaming(value)),
    ];
    if let Some(present) = value["manifest_present"].as_bool() {
        lines.push(format!(
            "发布清单 {}",
            if present { "已登记" } else { "待补充" }
        ));
    }
    if let Some(release) = value["release_ref"].as_str() {
        lines.push(format!("发布版本 {release}"));
    }
    lines.join("\n")
}

fn render_plans(value: &Value, detail: bool) -> String {
    let plans = rows(value, "plans");
    if plans.is_empty() {
        return "尚未登记节点计划。".into();
    }
    let mut lines = Vec::new();
    for plan in plans {
        lines.push(format!(
            "{} · 可接单节点 {} · 已加载副本 {} / 预热目标 {}",
            text(plan, "plan"),
            number(plan, "accepting_nodes"),
            number(plan, "ready_replicas"),
            number(plan, "min_ready_replicas")
        ));
        if detail {
            for node in rows(plan, "nodes") {
                let state = if node["online"] != true {
                    "离线"
                } else if node["draining"] == true {
                    "排空中"
                } else if node["accepting"] == true {
                    "接单中"
                } else {
                    "暂不可接单"
                };
                let assets = match node["assets_present"].as_bool() {
                    Some(true) => "文件已齐备",
                    Some(false) => "文件待准备",
                    None => "文件状态未上报",
                };
                lines.push(format!(
                    "  {} · {state} · {assets} · {}",
                    text(node, "node"),
                    if node["ready"] == true {
                        "模型已加载"
                    } else {
                        "模型未就绪"
                    }
                ));
                if node["slots_total"].is_number() {
                    lines.push(format!(
                        "    槽位 {}/{} · 使用 GPU {} · 加载耗时 {} ms",
                        number(node, "slots_used"),
                        number(node, "slots_total"),
                        number(node, "gpu_count"),
                        number(node, "load_duration_ms")
                    ));
                }
            }
        }
    }
    lines.join("\n")
}

fn task_state(task: &Value) -> &str {
    match task["state"].as_str() {
        Some("queued") => "排队中",
        Some("dispatched" | "running") => "执行中",
        Some("succeeded") => "已完成",
        Some("failed") => "失败",
        Some("cancelling") => "停止中",
        Some("cancelled") => "已停止",
        Some("outcome_unknown") => "结果待确认",
        _ => "未知",
    }
}

fn render_tasks(value: &Value) -> String {
    let tasks = rows(value, "tasks");
    if tasks.is_empty() {
        return "当前保留的任务为空。".into();
    }
    let mut lines = vec!["任务 ID · 计划 · 状态 · 节点".into()];
    for task in tasks {
        lines.push(format!(
            "{} · {} · {} · {}",
            text(task, "task_id"),
            text(task, "plan"),
            task_state(task),
            task["node"].as_str().unwrap_or("尚未分配")
        ));
    }
    lines.join("\n")
}

fn render_task(value: &Value) -> String {
    let mut lines = vec![
        format!("任务 {} · {}", text(value, "task_id"), task_state(value)),
        format!("计划 {}", text(value, "plan")),
    ];
    if let Some(node) = value["node"].as_str() {
        lines.push(format!("节点 {node}"));
    }
    if let Some(error) = value["error"].as_str() {
        lines.push(format!("错误 {error}"));
    }
    if let Some(retry) = value["last_retry"].as_str() {
        lines.push(format!("最近重试 {retry}"));
    }
    if value["output"]["answer"].is_object() {
        let answer = &value["output"]["answer"];
        lines.push(format!(
            "Token 输入 {} · 输出 {}",
            number(answer, "input_tokens"),
            number(answer, "output_tokens")
        ));
        if let Some(text) = answer["text"].as_str() {
            lines.push(text.into());
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_excludes_transport_and_hardware_identifiers() {
        let status = json!({
            "nodes":[{"id":"gpu-1","inventory":{"run":{"run_id":"private-run"},
                "gpus":[{"uuid":"private-gpu"}],"streaming_plans":["model-auto"]},
                "iroh_endpoint":{"endpoint_id":"private-endpoint"},"draining":false}],
            "published_models":[{"enabled":true,"service_available":true}],
            "queued":0,"dispatched":1
        });
        let output = render(&View::Status, &status);
        assert!(output.contains("1/1 在线"));
        assert!(output.contains("1 个服务可用"));
        assert!(output.contains("1 个执行中"));
        assert!(!output.contains("private-"));
        assert!(!output.contains("streaming_plans"));
        assert_eq!(select(&View::Status, &status).unwrap(), status);
    }

    #[test]
    fn model_selection_requires_variant_when_model_is_ambiguous() {
        let value = json!({"models":[
            {"plan":"model-q8","model_id":"m","model_variant_id":"q8"},
            {"plan":"model-q4","model_id":"m","model_variant_id":"q4"}
        ]});
        assert!(select(&View::Model(vec!["m".into()]), &value).is_err());
        assert_eq!(
            select(&View::Model(vec!["m".into(), "q8".into()]), &value).unwrap()["plan"],
            "model-q8"
        );
        assert!(select(&View::Model(vec!["missing".into()]), &value).is_err());
    }

    #[test]
    fn model_summary_stays_short_and_manifest_includes_redacted_download_details() {
        let value = json!({"display_name":"Qwen3-1.7B","plan":"Qwen3-1.7B-auto",
            "enabled":true,"service_available":true,"prepare_state":"cached",
            "capabilities":{"supported_modes":["NORMAL","THINKING"],"streaming":true},
            "source":{"model":{"url":"https://user:password@download.example/model.gguf?ticket=private"}}});
        let output = render_model(&value);
        assert!(output.contains("普通、思考"));
        assert!(output.contains("输出 流式"));
        assert!(!output.contains("下载与运行清单"));
        assert!(!output.contains("https://"));
        let manifest = render(&View::Manifest(vec![]), &value);
        assert!(manifest.contains("下载与运行清单"));
        assert!(manifest.contains("https://download.example/model.gguf"));
        assert!(!manifest.contains("private"));
        assert!(!manifest.contains("password"));
        let wrapped = json!({"models":[value]});
        let summary = select(&View::Model(vec!["Qwen3-1.7B-auto".into()]), &wrapped).unwrap();
        assert!(summary.get("source").is_none());
        let detail = select(&View::Manifest(vec!["Qwen3-1.7B-auto".into()]), &wrapped).unwrap();
        assert!(detail.get("source").is_some());
        assert_eq!(modes(&json!({})), "未上报");
        assert_eq!(streaming(&json!({})), "未上报");
    }

    #[test]
    fn missing_manifest_is_only_explained_by_manifest_view() {
        let mut value =
            json!({"display_name":"legacy","plan":"legacy-auto","manifest_present":false});
        assert!(!render_model(&value).contains("下载与运行清单"));
        value["source"] = Value::Null;
        assert!(!render_model(&value).contains("下载与运行清单"));
        assert!(render(&View::Manifest(vec![]), &value).contains("未登记完整发布清单"));
    }

    #[test]
    fn offline_nodes_do_not_report_zero_resources() {
        let value = json!({"nodes":[{"id":"gpu-2","inventory":null,"active_tasks":0}]});
        let output = render_nodes(&value);
        assert!(output.contains("离线 · 0 · 未知 · 未知"));
        assert!(select(&View::Node("missing".into()), &value).is_err());
    }
}

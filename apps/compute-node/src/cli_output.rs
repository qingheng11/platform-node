use serde_json::{json, Value};

use crate::{generation_policy, local_model, state::Paths};

fn generation_view(
    policy: &generation_policy::Policy,
    spec: &local_model::ModelSpec,
) -> Result<Value, String> {
    let configuration = serde_json::to_value(spec).map_err(|error| error.to_string())?;
    let published = configuration["output_tokens"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("模型计划输出参数无效。")?;
    Ok(policy.effective(published))
}

pub(super) fn print(view: &Value, json: bool, format: fn(&Value) -> String) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(view).expect("JSON value")
        );
    } else {
        println!("{}", format(view));
    }
}

fn runtime<'a>(live: Option<&'a Value>, plan: &str) -> Option<&'a Value> {
    live.and_then(|view| view["instances"].as_array())
        .and_then(|items| {
            items
                .iter()
                .find(|entry| entry["plan"].as_str() == Some(plan))
        })
}

pub(super) fn models(paths: &Paths, live: Option<&Value>) -> Result<Value, String> {
    let mut rows = Vec::new();
    let policy = generation_policy::load(paths)?;
    for (plan, ready) in local_model::plan_assets(paths)? {
        let mut row = json!({"plan": plan, "files_ready": ready, "runtime": runtime(live, &plan)});
        match local_model::local_plan(paths, &plan) {
            Ok(spec) => {
                row["model_id"] = json!(spec.model_id);
                row["variant_id"] = json!(spec.variant_id);
                row["capabilities"] = json!(spec.capabilities());
                row["generation_policy"] = generation_view(&policy, &spec)?;
            }
            Err(error) => row["plan_error"] = json!(error),
        }
        rows.push(row);
    }
    Ok(json!({"models": rows, "node_running": live.is_some()}))
}

pub(super) fn model(paths: &Paths, requested: &str, live: Option<&Value>) -> Result<Value, String> {
    let plan = local_model::resolve_legacy_alias(&paths.state.join("model-plans"), requested);
    let spec = local_model::local_plan(paths, plan)?;
    let ready = spec.check_assets(paths, false).is_ok();
    let generation = generation_view(&generation_policy::load(paths)?, &spec)?;
    Ok(json!({
        "plan": plan,
        "files_ready": ready,
        "capabilities": spec.capabilities(),
        "configuration": spec,
        "generation_policy": generation,
        "runtime": runtime(live, plan),
        "node_running": live.is_some(),
    }))
}

pub(super) fn tasks(live: Option<&Value>) -> Value {
    let mut rows = Vec::new();
    for entry in live
        .and_then(|view| view["instances"].as_array())
        .into_iter()
        .flatten()
    {
        let ids: Vec<_> = match entry["active_task_ids"].as_array() {
            Some(ids) => ids.iter().filter_map(Value::as_str).collect(),
            None => entry["active_task_id"].as_str().into_iter().collect(),
        };
        for id in ids {
            rows.push(json!({
                "task_id": id,
                "plan": entry["plan"],
                "instance_id": entry["instance"]["instance_id"],
                "state": entry["instance"]["phase"],
            }));
        }
    }
    rows.sort_by(|a, b| a["task_id"].as_str().cmp(&b["task_id"].as_str()));
    json!({"tasks": rows, "node_running": live.is_some()})
}

type GpuModelNames =
    std::collections::BTreeMap<(String, String), std::collections::BTreeSet<String>>;

fn opaque_identifier(value: &str) -> bool {
    value.starts_with("model_")
        || value.starts_with("mv_")
        || uuid::Uuid::parse_str(value).is_ok()
        || (value.len() >= 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn plan_model_name(plan: &str, spec: &local_model::ModelSpec) -> Option<String> {
    // Version suffixes are part of the real plan ID. Only remove the published
    // variant's exact suffix when deriving a human-readable model label.
    let versioned = plan.rsplit_once("-auto-").and_then(|(name, suffix)| {
        (suffix.len() == 8
            && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            && spec.variant_id.ends_with(suffix))
        .then_some(name)
    });
    let named = versioned.or_else(|| plan.strip_suffix("-auto"));
    named
        .filter(|name| local_model::valid_component(name) && !opaque_identifier(name))
        .or_else(|| {
            (local_model::valid_component(&spec.model_id) && !opaque_identifier(&spec.model_id))
                .then_some(spec.model_id.as_str())
        })
        .map(str::to_owned)
}

fn gpu_model_names(paths: &Paths) -> GpuModelNames {
    let directory = paths.state.join("model-plans");
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return GpuModelNames::new();
    };
    let plans: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter_map(|name| name.strip_suffix(".json").map(str::to_owned))
        .filter(|name| local_model::valid_component(name))
        .take(257)
        .collect();
    if plans.len() > 256 {
        return GpuModelNames::new();
    }
    let mut names = GpuModelNames::new();
    for plan in plans {
        let Ok(spec) = local_model::local_plan(paths, &plan) else {
            continue;
        };
        if spec.validate_template().is_err() {
            continue;
        }
        if let Some(name) = plan_model_name(&plan, &spec) {
            names
                .entry((spec.model_id, spec.variant_id))
                .or_default()
                .insert(name);
        }
    }
    names
}

fn gpu_instance_name(instance: &Value, names: &GpuModelNames) -> String {
    let model = instance["model_id"].as_str().unwrap_or("?");
    let variant = instance["variant_id"].as_str().unwrap_or("?");
    if let Some(candidates) = names.get(&(model.to_owned(), variant.to_owned())) {
        if candidates.len() == 1 {
            return candidates.first().expect("one name").clone();
        }
    }
    format!("未知模型（{model} / {variant}）")
}

pub(super) fn format_gpus(paths: &Paths, view: &Value) -> String {
    // Name lookup reads only private plan JSON, never model weights or assets.
    // Machine-readable GPU output still returns the original IPC value.
    format_gpus_with_names(view, &gpu_model_names(paths))
}

fn format_gpus_with_names(view: &Value, names: &GpuModelNames) -> String {
    fn mib(bytes: &Value) -> String {
        bytes
            .as_u64()
            .map(|bytes| (bytes / local_model::MIB).to_string())
            .unwrap_or_else(|| "未知".into())
    }
    fn instances(lines: &mut Vec<String>, instances: &Value, names: &GpuModelNames) {
        for instance in instances.as_array().into_iter().flatten() {
            let state = match instance["state"].as_str() {
                Some("starting") => "加载中",
                Some("idle") => "空闲",
                Some("in_use") => "使用中",
                Some("unloading") => "卸载中",
                Some("quarantined") => "隔离",
                _ => "已停止",
            };
            lines.push(format!(
                "  {} · 实例 {} · {} · 显存 {} MiB · 预留 {} MiB · 槽位 {}/{}",
                gpu_instance_name(instance, names),
                instance["instance_id"].as_str().unwrap_or("?"),
                state,
                mib(&instance["vram_used_bytes"]),
                mib(&instance["vram_reserved_bytes"]),
                instance["slots_used"],
                instance["slots_total"],
            ));
        }
    }
    let mut lines = Vec::new();
    if view["gpus"].as_array().is_some_and(Vec::is_empty) {
        lines.push("未取得本机 GPU 采样。".into());
    }
    for gpu in view["gpus"].as_array().into_iter().flatten() {
        lines.push(format!(
            "GPU {} · {} · {} · 显存 {} / {} MiB",
            gpu["index"],
            gpu["name"].as_str().unwrap_or("?"),
            gpu["uuid"].as_str().unwrap_or("UUID 未知"),
            mib(&gpu["vram_used_bytes"]),
            mib(&gpu["vram_total_bytes"]),
        ));
        instances(&mut lines, &gpu["instances"], names);
    }
    if view["instances_without_gpu_sample"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
    {
        lines.push("GPU 采样缺失的实例".into());
        instances(&mut lines, &view["instances_without_gpu_sample"], names);
    }
    lines.join("\n")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("未知")
}

fn readiness(view: &Value) -> &'static str {
    match view["files_ready"].as_bool() {
        Some(true) => "已就绪",
        Some(false) => "文件缺失或无效",
        None => "未知",
    }
}

fn modes(view: &Value) -> String {
    let names: Vec<_> = view["capabilities"]["supported_modes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|mode| match mode.as_str() {
            Some("NORMAL") => Some("普通"),
            Some("THINKING") => Some("思考"),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        "未知".into()
    } else {
        names.join("／")
    }
}

fn streaming(view: &Value) -> &'static str {
    match view["capabilities"]["streaming"].as_bool() {
        Some(true) => "支持",
        Some(false) => "关闭",
        None => "未知",
    }
}

fn output_limit(view: &Value) -> String {
    if view["generation_policy"]["output_limit"] == "unlimited" {
        "不设固定上限（节点策略）".into()
    } else {
        view["generation_policy"]["plan_output_tokens"]
            .as_u64()
            .or_else(|| view["configuration"]["output_tokens"].as_u64())
            .map(|tokens| format!("{tokens} Token（按发布计划）"))
            .unwrap_or_else(|| "按发布计划".into())
    }
}

pub(super) fn format_generation_policy(view: &Value) -> String {
    let output = if view["output_limit"] == "unlimited" {
        "不设固定上限（节点策略）"
    } else {
        "按模型发布计划"
    };
    format!(
        "输出 Token 上限：{output}\n循环检测：DSH\n生效范围：本节点后续任务\n发布清单：保留原始记录\n配置状态：{}",
        if view["configured"] == true { "已显式设置" } else { "默认策略" },
    )
}

pub(super) fn format_answer(answer: &Value) -> Option<String> {
    let mut rendered = answer["text"].as_str()?.to_owned();
    let reason = match answer["stop_reason"].as_str() {
        Some("repetition") => Some("检测到重复输出，已停止生成。"),
        Some("output_size") => Some("达到输出内容大小边界，已停止生成。"),
        Some("length") => Some("达到上下文或生成预算边界，回答可能未完整。"),
        _ => None,
    };
    if let Some(reason) = reason {
        if !rendered.is_empty() {
            rendered.push_str("\n\n");
        }
        rendered.push_str(reason);
    }
    if answer["usage_status"] == "unknown" {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str("本次生成的完整用量未返回，Token 计数未知。");
    }
    Some(rendered)
}

fn state(view: &Value, live_queried: bool) -> &'static str {
    if view.is_null() {
        return if live_queried {
            "未加载"
        } else {
            "未查询"
        };
    }
    if view["unloading"].as_bool() == Some(true) {
        return "卸载中";
    }
    if view["slots_used"].as_u64().is_some_and(|used| used > 0) {
        return "执行中";
    }
    match view["instance"]["phase"].as_str() {
        Some("loading" | "starting") => "加载中",
        Some("ready") => "已加载",
        Some("stopping" | "unloading") => "卸载中",
        Some("stopped") => "已停止",
        Some("quarantined") => "待检查",
        _ => "已加载",
    }
}

fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    fn width(value: &str) -> usize {
        value
            .chars()
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum()
    }
    let mut widths: Vec<_> = headers.iter().map(|value| width(value)).collect();
    for row in rows {
        for (index, value) in row.iter().enumerate() {
            widths[index] = widths[index].max(width(value));
        }
    }
    let render = |row: &[&str]| {
        row.iter()
            .enumerate()
            .map(|(index, value)| {
                let padding = if index + 1 == row.len() {
                    0
                } else {
                    widths[index] - width(value) + 2
                };
                format!("{value}{}", " ".repeat(padding))
            })
            .collect::<String>()
    };
    let mut lines = vec![render(headers)];
    for row in rows {
        lines.push(render(&row.iter().map(String::as_str).collect::<Vec<_>>()));
    }
    lines.join("\n")
}

pub(super) fn format_models(view: &Value) -> String {
    let rows: Vec<_> = view["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|model| {
            vec![
                text(model, "plan").into(),
                readiness(model).into(),
                state(
                    &model["runtime"],
                    view["node_running"].as_bool() == Some(true),
                )
                .into(),
                modes(model),
                streaming(model).into(),
                if model["generation_policy"]["output_limit"] == "unlimited" {
                    "不限".into()
                } else {
                    model["generation_policy"]["plan_output_tokens"]
                        .as_u64()
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "按计划".into())
                },
            ]
        })
        .collect();
    if rows.is_empty() {
        return "本机尚未安装模型计划。".into();
    }
    table(
        &["模型计划", "文件", "运行", "模式", "流式", "输出 Token"],
        &rows,
    )
}

pub(super) fn format_model(view: &Value) -> String {
    let config = &view["configuration"];
    let mut result = format!(
        "模型计划：{}\n文件状态：{}\n运行状态：{}\n支持模式：{}\n流式输出：{}\n模型 ID：{}\n变体 ID：{}\n模型文件：{}\n运行环境：{}\n资源策略：{}\n上下文：{} Token／槽\n实际输出上限：{}\n发布计划记录：{} Token\n循环检测：DSH\n并发槽位：{}\n空闲卸载：{}",
        text(view, "plan"), readiness(view),
        state(&view["runtime"], view["node_running"].as_bool() == Some(true)),
        modes(view), streaming(view), text(config, "model_id"), text(config, "variant_id"),
        text(config, "model_file"), text(config, "runtime_id"), text(config, "resource_mode"),
        config["context_tokens"], output_limit(view), config["output_tokens"], config["parallel_slots"],
        config["idle_unload_seconds"].as_u64().map(|seconds| format!("{seconds} 秒")).unwrap_or_else(|| "未配置".into()),
    );
    if !view["runtime"].is_null() {
        result.push_str(&format!(
            "\n实例 ID：{}\n活动任务：{}／{}",
            text(&view["runtime"]["instance"], "instance_id"),
            view["runtime"]["slots_used"],
            view["runtime"]["slots_total"]
        ));
    }
    result
}

pub(super) fn format_tasks(view: &Value) -> String {
    let rows: Vec<_> = view["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|task| {
            vec![
                text(task, "task_id").into(),
                text(task, "plan").into(),
                text(task, "instance_id").into(),
            ]
        })
        .collect();
    if rows.is_empty() {
        return if view["node_running"].as_bool() == Some(true) {
            "当前没有活动任务。"
        } else {
            "本机服务当前不可查询，请使用 status 检查。"
        }
        .into();
    }
    table(&["任务 UUID", "模型计划", "实例 ID"], &rows)
}

pub(super) fn format_task(view: &Value) -> String {
    format!(
        "任务 UUID：{}\n模型计划：{}\n实例 ID：{}\n状态：正在执行",
        text(view, "task_id"),
        text(view, "plan"),
        text(view, "instance_id")
    )
}

pub(super) fn format_estimate(view: &Value) -> String {
    fn mib(value: &Value) -> String {
        value
            .as_u64()
            .map(|bytes| format!("{} MiB", bytes / local_model::MIB))
            .unwrap_or_else(|| "未知".into())
    }
    let placement = &view["placement"];
    let rows: Vec<_> = placement["gpus"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|gpu| {
            vec![
                text(gpu, "gpu_uuid").into(),
                mib(&gpu["estimated_bytes"]),
                mib(&gpu["reserved_bytes"]),
            ]
        })
        .collect();
    let source = if view["already_loaded"].as_bool() == Some(true) {
        "已加载实例"
    } else {
        "本次资源评估"
    };
    let gpu_table = if rows.is_empty() {
        "GPU 规划不可用。".into()
    } else {
        table(&["GPU UUID", "预计显存", "预算显存"], &rows)
    };
    format!(
        "模型计划：{}\n规划来源：{source}\n预计内存：{}\n预算内存：{}\n{gpu_table}",
        text(view, "plan"),
        mib(&placement["host_estimated_bytes"]),
        mib(&placement["host_reserved_bytes"])
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_summary_keeps_disk_readiness_separate_from_loaded_state() {
        let view = json!({"node_running":true,"models":[{
            "plan":"Qwen3-1.7B-auto","files_ready":true,"runtime":null,
            "capabilities":{"streaming":true,"supported_modes":["NORMAL","THINKING"]}
        }]});
        let text = format_models(&view);
        assert!(text.contains("已就绪"));
        assert!(text.contains("未加载"));
        assert!(text.contains("普通／思考"));
        assert!(!text.contains("streaming_plans"));
    }

    #[test]
    fn task_list_reads_all_active_slots_and_preserves_full_identifiers() {
        let view = json!({"instances":[{"plan":"small","instance":{"instance_id":"instance"},
            "active_task_ids":["bb-uuid","aa-uuid"]}]});
        let result = tasks(Some(&view));
        assert_eq!(result["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(result["tasks"][0]["task_id"], "aa-uuid");
        assert!(format_tasks(&result).contains("bb-uuid"));
        assert!(format_tasks(&tasks(None)).contains("不可查询"));
    }

    #[test]
    fn legacy_024_plan_remains_readable_and_displays_its_defaulted_capabilities() {
        // Synthetic identifiers and hashes with the legacy 0.2.4 field layout.
        // The fixture intentionally has no explicit `streaming` field.
        let spec: local_model::ModelSpec =
            serde_json::from_str(include_str!("fixtures/qwen06-0.2.4-plan.json")).unwrap();
        spec.validate_template().unwrap();
        assert_eq!(spec.runtime_files.len(), 37);
        let view = json!({
            "plan":"Qwen3-0.6B-auto", "files_ready":false,
            "capabilities":spec.capabilities(),"configuration":spec,"runtime":null,
        });
        let rendered = format_model(&view);
        assert!(rendered.contains("支持模式：普通／思考"));
        assert!(rendered.contains("流式输出：支持"));
        assert!(rendered.contains("上下文：2048 Token／槽"));
        assert!(rendered.contains("运行状态：未查询"));
    }

    #[test]
    fn operator_policy_is_shown_separately_from_original_plan_budget() {
        let view = json!({
            "plan":"Qwen3-0.6B-auto", "files_ready":true,
            "configuration":{"output_tokens":800,"context_tokens":2048},
            "generation_policy":{"output_limit":"unlimited","plan_output_tokens":800,
                "max_tokens":-1,"dsh_guard":true},
        });
        let rendered = format_model(&view);
        assert!(rendered.contains("实际输出上限：不设固定上限（节点策略）"));
        assert!(rendered.contains("发布计划记录：800 Token"));
        assert!(rendered.contains("循环检测：DSH"));
        assert!(format_models(&json!({"models":[view]})).contains("不限"));
    }

    #[test]
    fn stopped_answer_preserves_body_and_does_not_invent_usage_or_print_reasoning() {
        let answer = json!({"text":"有效回答", "reasoning_text":"不应打印的思考内容",
            "stop_reason":"repetition","usage_status":"unknown",
            "input_tokens":null,"output_tokens":null});
        let rendered = format_answer(&answer).unwrap();
        assert!(rendered.starts_with("有效回答\n\n"));
        assert!(rendered.contains("检测到重复输出，已停止生成"));
        assert!(rendered.contains("Token 计数未知"));
        assert!(!rendered.contains("不应打印的思考内容"));
        assert!(!rendered.contains("Token：0"));
        for reason in ["output_size", "length"] {
            let rendered = format_answer(&json!({"text":"", "stop_reason":reason})).unwrap();
            assert!(!rendered.is_empty());
        }
        assert_eq!(
            format_answer(&json!({"text":"正常完成", "stop_reason":"stop",
            "usage_status":"known","output_tokens":0}))
            .as_deref(),
            Some("正常完成")
        );
    }

    fn gpu_label_paths(root: &std::path::Path) -> Paths {
        let state = root.join("data");
        crate::private_fs::ensure_directory(&state.join("model-plans")).unwrap();
        Paths {
            config: root.join("config.json"),
            models: state.join("Content/Models"),
            environments: state.join("Content/Environments"),
            logs: state.join("logs"),
            runtime: state.join("run"),
            socket: state.join("run/control.sock"),
            state,
        }
    }

    fn write_gpu_label_plan(paths: &Paths, plan: &str, model: &str, variant: &str) {
        let mut spec: Value =
            serde_json::from_str(include_str!("fixtures/qwen06-0.2.4-plan.json")).unwrap();
        spec["model_id"] = json!(model);
        spec["variant_id"] = json!(variant);
        crate::private_fs::write_json(
            &paths.state.join("model-plans").join(format!("{plan}.json")),
            &spec,
        )
        .unwrap();
    }

    #[test]
    fn gpu_names_use_local_binding_for_all_gpus_without_reading_assets_or_changing_json() {
        let temp = tempfile::tempdir().unwrap();
        let paths = gpu_label_paths(temp.path());
        let model = "model_fixture_27b";
        let variant = "mv_fixture_a1b2c3d4";
        write_gpu_label_plan(&paths, "Qwen3.8-27B-auto-a1b2c3d4", model, variant);
        let instance = json!({"model_id":model,"variant_id":variant,"instance_id":"same-instance",
            "state":"idle","vram_used_bytes":8732*local_model::MIB,
            "vram_reserved_bytes":9823*local_model::MIB,"slots_used":0,"slots_total":1});
        let view = json!({"gpus":[
            {"index":0,"name":"V100","uuid":"gpu-0","instances":[instance.clone()]},
            {"index":1,"name":"V100","uuid":"gpu-1","instances":[instance.clone()]}],
            "instances_without_gpu_sample":[instance]});
        let original = view.clone();
        let rendered = format_gpus(&paths, &view);
        assert_eq!(
            rendered.matches("Qwen3.8-27B · 实例 same-instance").count(),
            3
        );
        assert!(rendered.contains("显存 8732 MiB · 预留 9823 MiB · 槽位 0/1"));
        assert!(!rendered.contains(model));
        assert!(!rendered.contains("a1b2c3d4"));
        assert!(!paths.models.exists());
        assert!(!paths.environments.exists());
        assert_eq!(view, original);
    }

    #[test]
    fn gpu_names_keep_unknown_or_ambiguous_bindings_identifiable() {
        let temp = tempfile::tempdir().unwrap();
        let paths = gpu_label_paths(temp.path());
        let model = "model_catalog";
        let variant = "mv_1234abcd";
        let instance = json!({"model_id":model,"variant_id":variant});
        let fallback = "未知模型（model_catalog / mv_1234abcd）";
        assert_eq!(
            gpu_instance_name(&instance, &gpu_model_names(&paths)),
            fallback
        );
        write_gpu_label_plan(&paths, "First-auto", model, variant);
        write_gpu_label_plan(&paths, "Other-auto-1234abcd", model, variant);
        assert_eq!(
            gpu_instance_name(&instance, &gpu_model_names(&paths)),
            fallback
        );
        let missing_variant = json!({"model_id":model,"variant_id":"mv_other"});
        assert!(
            gpu_instance_name(&missing_variant, &gpu_model_names(&paths))
                .contains("未知模型（model_catalog / mv_other）")
        );
    }

    #[test]
    fn gpu_names_only_strip_real_auto_variant_suffixes_and_keep_legacy_labels() {
        let mut spec: local_model::ModelSpec =
            serde_json::from_str(include_str!("fixtures/qwen06-0.2.4-plan.json")).unwrap();
        spec.model_id = "model_catalog".into();
        spec.variant_id = "mv_1234abcd".into();
        assert_eq!(
            plan_model_name("Example-auto", &spec).as_deref(),
            Some("Example")
        );
        assert_eq!(
            plan_model_name("Example-auto-1234abcd", &spec).as_deref(),
            Some("Example")
        );
        assert_eq!(plan_model_name("Example-auto-ffffabcd", &spec), None);
        assert_eq!(plan_model_name("manual-plan", &spec), None);
        assert_eq!(plan_model_name("model_other-auto", &spec), None);
        spec.model_id = "Friendly-Model".into();
        assert_eq!(
            plan_model_name("manual-plan", &spec).as_deref(),
            Some("Friendly-Model")
        );
    }
}

//! Pin all local admission decisions to one physical GPU when configured.
use hardware_probe::HardwareSnapshotV1;
use nvml_wrapper::Nvml;
use platform_node_link::local_node::Gpu;

const PIN: &str = "THESIS_GPU_UUID";

pub(super) fn pinned() -> Result<Option<String>, String> {
    match std::env::var(PIN) {
        Ok(value) => parse_uuid(&value).map(Some),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(format!("{PIN} 必须为 UTF-8。")),
    }
}

fn parse_uuid(value: &str) -> Result<String, String> {
    let uuid = value
        .strip_prefix("GPU-")
        .filter(|id| id.len() == 36)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .ok_or_else(|| format!("{PIN} 必须是单个完整的 NVIDIA GPU UUID，例如 GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx。"))?;
    Ok(format!("GPU-{uuid}"))
}

pub(super) fn validate_plan(plan: Option<&str>) -> Result<(), String> {
    check_selection(pinned()?.as_deref(), plan)
}

fn check_selection(pin: Option<&str>, plan: Option<&str>) -> Result<(), String> {
    if let (Some(pin), Some(requested)) = (pin, plan) {
        if !pin.eq_ignore_ascii_case(requested) {
            return Err(format!("模型计划的 gpu_uuid 与节点 {PIN} 冲突。"));
        }
    }
    Ok(())
}

// Do not fall back to another GPU when the selected card disappears. Filter
// before planning, including every capacity recheck and cached fit lookup.
fn restrict<T>(
    gpus: &mut Vec<T>,
    pin: Option<&str>,
    uuid: impl Fn(&T) -> Option<&str>,
) -> Result<(), String> {
    if let Some(pin) = pin {
        gpus.retain(|gpu| uuid(gpu).is_some_and(|id| id.eq_ignore_ascii_case(pin)));
        if gpus.len() != 1 {
            return Err(format!("{PIN} 指定的 GPU 不存在或不唯一：{pin}。"));
        }
    }
    Ok(())
}

pub(super) fn restrict_hardware(
    hardware: &mut HardwareSnapshotV1,
    pin: Option<&str>,
) -> Result<(), String> {
    restrict(&mut hardware.gpus, pin, |gpu| gpu.uuid.as_deref())
}

pub(super) fn hardware() -> Result<HardwareSnapshotV1, String> {
    let pin = pinned()?;
    let mut hardware = hardware_probe::probe_hardware().map_err(|error| error.to_string())?;
    restrict_hardware(&mut hardware, pin.as_deref())?;
    Ok(hardware)
}

pub(super) fn gpu_inventory() -> Result<Vec<Gpu>, String> {
    let pin = pinned()?;
    // Scheduling only needs NVML device identity and memory. The detailed
    // daemon diagnostic also scans system facts and per-process memory.
    let nvml = Nvml::init().map_err(|error| format!("GPU 库存无法初始化 NVML（{error}）。"))?;
    let count = nvml
        .device_count()
        .map_err(|error| format!("读取 GPU 数量失败（{error}）。"))?;
    let mut gpus = Vec::new();
    for index in 0..count {
        let Ok(device) = nvml.device_by_index(index) else {
            continue;
        };
        let memory = device.memory_info().ok().filter(|memory| memory.total > 0);
        gpus.push(Gpu {
            index,
            name: device
                .name()
                .unwrap_or_else(|_| format!("NVIDIA GPU {index}")),
            uuid: device.uuid().ok(),
            free_bytes: memory.as_ref().map(|memory| memory.free.min(memory.total)),
            total_bytes: memory.map(|memory| memory.total),
        });
    }
    restrict(&mut gpus, pin.as_deref(), |gpu| gpu.uuid.as_deref())?;
    if count != 0 && gpus.iter().all(|gpu| gpu.free_bytes.is_none()) {
        return Err("NVML 未返回可用的逐卡显存信息。".into());
    }
    Ok(gpus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_requires_one_complete_nvidia_uuid() {
        let pin = "GPU-12345678-abcd-4abc-9123-123456789abc";
        assert_eq!(parse_uuid(pin).unwrap(), pin);
        assert_eq!(parse_uuid(&pin.to_uppercase()).unwrap(), pin);
        for bad in ["", "0", "GPU-1234", &pin[4..], &format!("{pin},{pin}")] {
            assert!(parse_uuid(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn conflicting_plan_or_multiple_visible_devices_are_rejected() {
        let pin = "GPU-12345678-abcd-4abc-9123-123456789abc";
        let other = "GPU-12345678-abcd-4abc-9123-123456789abd";
        assert!(check_selection(None, Some(other)).is_ok());
        assert!(check_selection(Some(pin), None).is_ok());
        assert!(check_selection(Some(pin), Some(pin)).is_ok());
        assert!(check_selection(Some(pin), Some(other)).is_err());
        assert!(check_selection(Some(pin), Some(&format!("{pin},{other}"))).is_err());
    }
}

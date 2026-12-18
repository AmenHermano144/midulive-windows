//! Estado del sistema para el panel de GPU: uso de la GPU (los mismos
//! contadores que el Administrador de tareas) y ahorro de energía.

use parking_lot::Mutex;
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW,
    PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

struct Query {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    /// PDH necesita dos muestras para dar un porcentaje.
    primed: bool,
}

// SAFETY: los handles de PDH no están ligados a un hilo; se usan bajo el `Mutex`.
unsafe impl Send for Query {}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: handle propio que no se vuelve a usar.
        unsafe { PdhCloseQuery(self.query) };
    }
}

static QUERY: Mutex<Option<Query>> = Mutex::new(None);

fn open() -> Option<Query> {
    let mut query = PDH_HQUERY::default();
    let mut counter = PDH_HCOUNTER::default();
    let path = crate::wide(r"\GPU Engine(*)\Utilization Percentage");
    // SAFETY: salidas locales y ruta terminada en nulo.
    unsafe {
        if PdhOpenQueryW(windows_core::PCWSTR::null(), 0, &mut query) != 0 {
            return None;
        }
        if PdhAddEnglishCounterW(query, windows_core::PCWSTR(path.as_ptr()), 0, &mut counter) != 0 {
            PdhCloseQuery(query);
            return None;
        }
    }
    Some(Query { query, counter, primed: false })
}

/// «luid_0x00000000_0x0000C2A1» del nombre de una instancia de `GPU Engine`.
fn instance_luid(name: &str) -> Option<u64> {
    let rest = &name[name.find("luid_0x")? + 7..];
    let high = u32::from_str_radix(rest.get(..8)?, 16).ok()?;
    let low = u32::from_str_radix(rest.get(11..19)?, 16).ok()?;
    Some((u64::from(high) << 32) | u64::from(low))
}

/// «…_phys_0_eng_3_engtype_VideoEncode» → (`phys_0_eng_3`, `VideoEncode`).
fn instance_engine(name: &str) -> Option<&str> {
    let start = name.find("phys_")?;
    let end = name.find("_engtype_").unwrap_or(name.len());
    name.get(start..end)
}

/// Uso de la GPU `luid` (0: la más usada) en todo el sistema, en %. Como el
/// Administrador de tareas: el del motor más ocupado (3D, copia, vídeo…),
/// sumando todos los procesos. La primera llamada sólo prepara la medida.
pub fn gpu_utilization(luid: u64) -> Option<f32> {
    let mut guard = QUERY.lock();
    if guard.is_none() {
        *guard = Some(open()?);
    }
    let q = guard.as_mut()?;
    // SAFETY: consulta propia y abierta.
    if unsafe { PdhCollectQueryData(q.query) } != 0 {
        return None;
    }
    if !std::mem::replace(&mut q.primed, true) {
        return None;
    }
    let mut size = 0u32;
    let mut count = 0u32;
    // SAFETY: primero se pide el tamaño (sin búfer); después se pasa un búfer de
    // ese tamaño, alineado para PDH_FMT_COUNTERVALUE_ITEM_W.
    let items = unsafe {
        let rc = PdhGetFormattedCounterArrayW(q.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None);
        if rc != PDH_MORE_DATA || size == 0 {
            return None;
        }
        let words = (size as usize).div_ceil(size_of::<u64>());
        let mut buf = vec![0u64; words];
        let ptr = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        if PdhGetFormattedCounterArrayW(q.counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(ptr)) != 0 {
            return None;
        }
        let items = std::slice::from_raw_parts(ptr, count as usize);
        items
            .iter()
            .filter_map(|item| {
                let name = item.szName.to_string().ok()?;
                Some((name, item.FmtValue.Anonymous.doubleValue))
            })
            .collect::<Vec<_>>()
    };
    let mut engines: std::collections::HashMap<(u64, String), f64> = std::collections::HashMap::new();
    for (name, value) in items {
        let Some(id) = instance_luid(&name) else { continue };
        if luid != 0 && id != luid {
            continue;
        }
        let Some(engine) = instance_engine(&name) else { continue };
        *engines.entry((id, engine.to_string())).or_default() += value;
    }
    let busiest = engines.values().copied().fold(0.0f64, f64::max);
    Some(busiest.clamp(0.0, 100.0) as f32)
}

/// Estado de energía: (ahorro de batería activado, funcionando con batería).
pub fn power_state() -> (bool, bool) {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: estructura local.
    if unsafe { GetSystemPowerStatus(&mut status) }.is_err() {
        return (false, false);
    }
    (status.SystemStatusFlag == 1, status.ACLineStatus == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gpu_engine_instances() {
        let name = "pid_1234_luid_0x00000000_0x0000C2A1_phys_0_eng_3_engtype_VideoEncode";
        assert_eq!(instance_luid(name), Some(0xC2A1));
        assert_eq!(instance_engine(name), Some("phys_0_eng_3"));
    }

    #[test]
    fn samples_gpu_usage() {
        let _ = gpu_utilization(0);
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Some(u) = gpu_utilization(0) {
            assert!((0.0..=100.0).contains(&u));
        }
    }
}

//! Hardware de la máquina, solo informativo: el banco decide con lo que mide, no con esto.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct GpuInfo {
    pub name: String,
    pub vram_gb: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hardware {
    pub os: String,
    pub arch: String,
    pub cpu: String,
    pub physical_cores: Option<usize>,
    pub logical_cores: usize,
    pub ram_total_gb: f64,
    pub ram_available_gb: f64,
    pub gpus: Vec<GpuInfo>,
}

fn gb(bytes: u64) -> f64 {
    (bytes as f64 / 1_073_741_824.0 * 10.0).round() / 10.0
}

pub fn detect() -> Hardware {
    let logical_fallback = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let (cpu, logical_cores, ram_total_gb, ram_available_gb) = match sysinfo::System::new() {
        Ok(mut sys) => {
            sys.refresh_memory();
            sys.refresh_cpu_all();
            let cpu = sys
                .cpus()
                .first()
                .map(|c| c.brand().trim().to_string())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "desconocida".to_string());
            let logical = if sys.cpus().is_empty() { logical_fallback } else { sys.cpus().len() };
            (cpu, logical, gb(sys.total_memory()), gb(sys.available_memory()))
        }
        Err(_) => ("desconocida".to_string(), logical_fallback, 0.0, 0.0),
    };
    let gpus = sysinfo::Gpus::new_with_refreshed_list()
        .map(|list| {
            list.iter()
                .map(|g| GpuInfo {
                    name: g.model().or(g.vendor()).unwrap_or("GPU").trim().to_string(),
                    // Una iGPU informa unos MB "dedicados" y usa la RAM del sistema: no es VRAM.
                    vram_gb: g.total_memory().map(gb).filter(|v| *v >= 0.5),
                })
                .collect()
        })
        .unwrap_or_default();
    Hardware {
        os: sysinfo::System::long_os_version().unwrap_or_else(|_| std::env::consts::OS.to_string()),
        arch: std::env::consts::ARCH.to_string(),
        cpu,
        physical_cores: sysinfo::System::physical_core_count().ok(),
        logical_cores,
        ram_total_gb,
        ram_available_gb,
        gpus,
    }
}

impl Hardware {
    pub fn one_line(&self) -> String {
        let cores = match self.physical_cores {
            Some(p) => format!("{}C/{}T", p, self.logical_cores),
            None => format!("{}T", self.logical_cores),
        };
        let gpus = if self.gpus.is_empty() {
            "sin GPU detectada".to_string()
        } else {
            self.gpus
                .iter()
                .map(|g| match g.vram_gb {
                    Some(v) => format!("{} ({} GB VRAM)", g.name, v),
                    None => format!("{} (memoria compartida)", g.name),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "{} · {} · RAM {} GB ({} GB libres) · {} · {}",
            self.cpu, cores, self.ram_total_gb, self.ram_available_gb, gpus, self.os
        )
    }
}

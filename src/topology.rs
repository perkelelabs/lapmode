#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuInfo {
    pub id: usize,
    pub capacity: Option<u32>,
    pub max_freq_khz: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuTopology {
    pub all_cpus: Vec<usize>,
    pub perf_cpus: Vec<usize>,
    pub eff_cpus: Vec<usize>,
    pub is_hybrid: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPool {
    All,
    Perf,
    Eff,
    /// Half of the efficiency/LP-E cores (at least 1) for cool sustained background work.
    EffHalf,
    /// Single efficiency/LP-E core for ultra-eco background throttling.
    EffSingle,
}

impl CpuPool {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "p" | "perf" | "performance" => Ok(Self::Perf),
            "e" | "eff" | "lpe" | "efficiency" => Ok(Self::Eff),
            "e-half" | "eff-half" | "lpe-half" => Ok(Self::EffHalf),
            "e-1" | "e-single" | "eff-single" | "lpe-1" => Ok(Self::EffSingle),
            other => Err(format!(
                "invalid cpu pool '{other}' (expected all, p, e, e-half, or e-1)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Perf => "p",
            Self::Eff => "e",
            Self::EffHalf => "e-half",
            Self::EffSingle => "e-1",
        }
    }
}

impl CpuTopology {
    /// Classify CPUs into performance (P-core) and efficiency (E / LP-E core) pools.
    ///
    /// Uses kernel `cpu_capacity` when present (preferred on Intel/AMD/ARM hybrid CPUs, where
    /// P-cores report 1024 and E/LP-E cores report a lower capacity like 682). Falls back
    /// to `cpuinfo_max_freq` if `cpu_capacity` is unavailable.
    /// On symmetric CPUs, both `perf_cpus` and `eff_cpus` equal `all_cpus` and `is_hybrid = false`.
    pub fn from_infos(mut infos: Vec<CpuInfo>) -> Self {
        infos.sort_by_key(|c| c.id);
        let all_cpus: Vec<usize> = infos.iter().map(|c| c.id).collect();
        if all_cpus.is_empty() {
            return Self {
                all_cpus: vec![0],
                perf_cpus: vec![0],
                eff_cpus: vec![0],
                is_hybrid: false,
            };
        }

        let all_have_cap = infos.iter().all(|c| c.capacity.is_some());
        if all_have_cap {
            let max_cap = infos
                .iter()
                .filter_map(|c| c.capacity)
                .max()
                .unwrap_or(1024);
            let min_cap = infos
                .iter()
                .filter_map(|c| c.capacity)
                .min()
                .unwrap_or(max_cap);
            if max_cap > min_cap {
                let threshold = (max_cap as u64 * 90) / 100;
                let mut perf = Vec::new();
                let mut eff = Vec::new();
                for info in &infos {
                    if info.capacity.unwrap_or(0) as u64 >= threshold {
                        perf.push(info.id);
                    } else {
                        eff.push(info.id);
                    }
                }
                if !perf.is_empty() && !eff.is_empty() {
                    return Self {
                        all_cpus,
                        perf_cpus: perf,
                        eff_cpus: eff,
                        is_hybrid: true,
                    };
                }
            }
        }

        let all_have_freq = infos.iter().all(|c| c.max_freq_khz.is_some());
        if all_have_freq {
            let max_freq = infos
                .iter()
                .filter_map(|c| c.max_freq_khz)
                .max()
                .unwrap_or(0);
            let min_freq = infos
                .iter()
                .filter_map(|c| c.max_freq_khz)
                .min()
                .unwrap_or(max_freq);
            if max_freq > min_freq && min_freq > 0 {
                let threshold = (max_freq * 90) / 100;
                let mut perf = Vec::new();
                let mut eff = Vec::new();
                for info in &infos {
                    if info.max_freq_khz.unwrap_or(0) >= threshold {
                        perf.push(info.id);
                    } else {
                        eff.push(info.id);
                    }
                }
                if !perf.is_empty() && !eff.is_empty() {
                    return Self {
                        all_cpus,
                        perf_cpus: perf,
                        eff_cpus: eff,
                        is_hybrid: true,
                    };
                }
            }
        }

        Self {
            perf_cpus: all_cpus.clone(),
            eff_cpus: all_cpus.clone(),
            all_cpus,
            is_hybrid: false,
        }
    }

    pub fn cpus_for_pool(&self, pool: CpuPool) -> &[usize] {
        match pool {
            CpuPool::All => &self.all_cpus,
            CpuPool::Perf => &self.perf_cpus,
            CpuPool::Eff => &self.eff_cpus,
            CpuPool::EffHalf => {
                if !self.is_hybrid {
                    &self.all_cpus
                } else {
                    let count = (self.eff_cpus.len() / 2).max(1);
                    &self.eff_cpus[..count]
                }
            }
            CpuPool::EffSingle => {
                if !self.is_hybrid || self.eff_cpus.is_empty() {
                    &self.all_cpus
                } else {
                    &self.eff_cpus[..1]
                }
            }
        }
    }
}

pub fn format_cpu_list(cpus: &[usize]) -> String {
    if cpus.is_empty() {
        return String::from("(none)");
    }
    let mut parts = Vec::new();
    let mut start = cpus[0];
    let mut prev = cpus[0];
    for &c in &cpus[1..] {
        if c == prev + 1 {
            prev = c;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = c;
            prev = c;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_intel_core_ultra_hybrid_4p_4lpe() {
        let infos = vec![
            CpuInfo {
                id: 0,
                capacity: Some(1024),
                max_freq_khz: Some(2100000),
            },
            CpuInfo {
                id: 1,
                capacity: Some(1024),
                max_freq_khz: Some(2100000),
            },
            CpuInfo {
                id: 2,
                capacity: Some(1024),
                max_freq_khz: Some(2100000),
            },
            CpuInfo {
                id: 3,
                capacity: Some(1024),
                max_freq_khz: Some(2100000),
            },
            CpuInfo {
                id: 4,
                capacity: Some(682),
                max_freq_khz: Some(1600000),
            },
            CpuInfo {
                id: 5,
                capacity: Some(682),
                max_freq_khz: Some(1600000),
            },
            CpuInfo {
                id: 6,
                capacity: Some(682),
                max_freq_khz: Some(1600000),
            },
            CpuInfo {
                id: 7,
                capacity: Some(682),
                max_freq_khz: Some(1600000),
            },
        ];
        let topo = CpuTopology::from_infos(infos);
        assert!(topo.is_hybrid);
        assert_eq!(topo.perf_cpus, vec![0, 1, 2, 3]);
        assert_eq!(topo.eff_cpus, vec![4, 5, 6, 7]);
        assert_eq!(format_cpu_list(&topo.perf_cpus), "0-3");
        assert_eq!(format_cpu_list(&topo.eff_cpus), "4-7");
        assert_eq!(topo.cpus_for_pool(CpuPool::EffHalf), &[4, 5]);
        assert_eq!(topo.cpus_for_pool(CpuPool::EffSingle), &[4]);
    }

    #[test]
    fn symmetric_cpu_falls_back_cleanly() {
        let infos = (0..4)
            .map(|id| CpuInfo {
                id,
                capacity: Some(1024),
                max_freq_khz: Some(3000000),
            })
            .collect();
        let topo = CpuTopology::from_infos(infos);
        assert!(!topo.is_hybrid);
        assert_eq!(topo.perf_cpus, vec![0, 1, 2, 3]);
        assert_eq!(topo.eff_cpus, vec![0, 1, 2, 3]);
    }

    #[test]
    fn fallback_to_max_freq_when_capacity_missing() {
        let infos = vec![
            CpuInfo {
                id: 0,
                capacity: None,
                max_freq_khz: Some(4500000),
            },
            CpuInfo {
                id: 1,
                capacity: None,
                max_freq_khz: Some(4500000),
            },
            CpuInfo {
                id: 2,
                capacity: None,
                max_freq_khz: Some(2500000),
            },
            CpuInfo {
                id: 3,
                capacity: None,
                max_freq_khz: Some(2500000),
            },
        ];
        let topo = CpuTopology::from_infos(infos);
        assert!(topo.is_hybrid);
        assert_eq!(topo.perf_cpus, vec![0, 1]);
        assert_eq!(topo.eff_cpus, vec![2, 3]);
    }

    #[test]
    fn formats_non_contiguous_cpu_lists() {
        assert_eq!(format_cpu_list(&[0, 1, 4, 6, 7, 8]), "0-1,4,6-8");
    }
}

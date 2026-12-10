use std::collections::{HashMap, VecDeque};

use crate::policy::{ProcessClass, ProcessSnapshot};

const MAX_5M_SAMPLES: usize = 60;
const MAX_HISTORY_BUCKETS: usize = 720; // 12 hours at 1-minute resolution
const TICKS_PER_SEC: f64 = 100.0; // Standard Linux USER_HZ (sysconf(_SC_CLK_TCK) = 100 on x86_64)
const P_CORE_WEIGHT: f64 = 2.2;
const E_CORE_WEIGHT: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryStatus {
    Discharging,
    Charging,
    Full,
    NotCharging,
    Unknown,
}

impl BatteryStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "discharging" => Self::Discharging,
            "charging" => Self::Charging,
            "full" => Self::Full,
            "not charging" => Self::NotCharging,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discharging => "Discharging",
            Self::Charging => "Charging",
            Self::Full => "Full",
            Self::NotCharging => "AC (Not charging)",
            Self::Unknown => "Unknown",
        }
    }

    pub fn short_char(self) -> char {
        match self {
            Self::Discharging => 'D',
            Self::Charging => 'C',
            Self::Full => 'F',
            Self::NotCharging => 'N',
            Self::Unknown => 'U',
        }
    }

    pub fn from_short_char(c: char) -> Self {
        match c {
            'D' => Self::Discharging,
            'C' => Self::Charging,
            'F' => Self::Full,
            'N' => Self::NotCharging,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BatterySample {
    pub present: bool,
    pub status: Option<BatteryStatus>,
    pub capacity_pct: u8,
    pub energy_now_uwh: u64,
    pub energy_full_uwh: u64,
    pub power_now_uw: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RaplSample {
    pub package_uj: Option<u64>,
    pub package_max_uj: Option<u64>,
    pub core_uj: Option<u64>,
    pub core_max_uj: Option<u64>,
    pub uncore_uj: Option<u64>,
    pub uncore_max_uj: Option<u64>,
    pub dram_uj: Option<u64>,
    pub dram_max_uj: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AppEnergy {
    pub energy_uwh: f64,
    pub cpu_secs: f64,
    pub fg_cpu_secs: f64,
    pub bg_cpu_secs: f64,
}

#[derive(Debug, Clone, Copy)]
struct RollingPoint {
    unix_ts: u64,
    status: BatteryStatus,
    power_uw: u64,
    pkg_uw: u64,
    core_uw: u64,
    uncore_uw: u64,
    dram_uw: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct HistoryBucket {
    pub unix_ts: u64,
    pub capacity_pct: u8,
    pub status: BatteryStatus,
    pub avg_power_mw: u32,
    pub avg_pkg_mw: u32,
}

#[derive(Debug, Clone)]
pub struct BatterySession {
    pub start_ts: u64,
    pub start_pct: u8,
    pub start_energy_uwh: u64,
    pub active_secs: f64,
    pub total_uwh: f64,
    pub pkg_uwh: f64,
    pub core_uwh: f64,
    pub uncore_uwh: f64,
    pub dram_uwh: f64,
    pub apps: HashMap<String, AppEnergy>,
}

impl BatterySession {
    fn new(ts: u64, bat: &BatterySample) -> Self {
        Self {
            start_ts: ts,
            start_pct: bat.capacity_pct,
            start_energy_uwh: bat.energy_now_uwh,
            active_secs: 0.0,
            total_uwh: 0.0,
            pkg_uwh: 0.0,
            core_uwh: 0.0,
            uncore_uwh: 0.0,
            dram_uwh: 0.0,
            apps: HashMap::new(),
        }
    }
}

/// Pure, hardware-free battery & per-app energy tracker.
#[derive(Debug, Default)]
pub struct EnergyTracker {
    last_ts: Option<u64>,
    last_bat: BatterySample,
    last_rapl: Option<RaplSample>,
    last_proc_ticks: HashMap<(i32, u64), u64>,
    rolling_5m: VecDeque<RollingPoint>,
    session: Option<BatterySession>,
    pub history: VecDeque<HistoryBucket>,
    // Accumulator for current 1-minute history bucket
    bucket_start_ts: Option<u64>,
    bucket_samples: u32,
    bucket_power_mw_sum: u64,
    bucket_pkg_mw_sum: u64,
}

pub fn rapl_delta_uj(prev: Option<u64>, cur: Option<u64>, max_range: Option<u64>) -> u64 {
    let (Some(p), Some(c)) = (prev, cur) else {
        return 0;
    };
    if c >= p {
        c - p
    } else if let Some(max_r) = max_range
        && max_r >= p
    {
        (max_r - p).saturating_add(c)
    } else {
        0
    }
}

/// Clean, human-readable application bucket name for energy attribution.
pub fn app_group_name(p: &ProcessSnapshot) -> String {
    let cg_low = p.cgroup.to_ascii_lowercase();
    if cg_low.contains("libpod-") || cg_low.ends_with("/container") {
        return "podman (containers)".to_string();
    }
    if cg_low.contains("docker-") {
        return "docker (containers)".to_string();
    }

    let leaf = p.cgroup.rsplit('/').next().unwrap_or("");
    let leaf_low = leaf.to_ascii_lowercase();
    if let Some(rest) = leaf_low.strip_prefix("app-flatpak-") {
        // e.g. `app-flatpak-org.telegram.desktop-3066191707.scope`
        if let Some(id_part) = rest.rsplit_once('-').map(|(a, _)| a) {
            if let Some(short) = extract_short_app_id(id_part) {
                return short;
            }
        }
    }

    if let Some(exe) = &p.exe_name {
        let low = exe.to_ascii_lowercase();
        if low.starts_with("agy") {
            return "agy".to_string();
        }
        if low.starts_with("kukka") {
            return "kukka".to_string();
        }
        if low.starts_with("1password") {
            return "1password".to_string();
        }
        if low == "firefox" || low == "firefox-bin" {
            return "firefox".to_string();
        }
        return low;
    }

    let comm_low = p.comm.to_ascii_lowercase();
    if comm_low.starts_with("agy") {
        return "agy".to_string();
    }
    if comm_low.starts_with("kukka") {
        return "kukka".to_string();
    }
    comm_low
}

fn extract_short_app_id(app_id: &str) -> Option<String> {
    if app_id.contains("telegram") {
        return Some("telegram".to_string());
    }
    if app_id.contains("slack") {
        return Some("slack".to_string());
    }
    if app_id.contains("firefox") {
        return Some("firefox".to_string());
    }
    let parts: Vec<&str> = app_id.split('.').collect();
    let candidate = parts.last()?.trim();
    if !candidate.is_empty() && candidate != "desktop" && candidate != "app" {
        Some(candidate.to_string())
    } else if parts.len() >= 2 {
        Some(parts[parts.len() - 2].to_string())
    } else {
        None
    }
}

impl EnergyTracker {
    pub fn record_sample(
        &mut self,
        unix_ts: u64,
        bat: BatterySample,
        rapl: RaplSample,
        procs: &[ProcessSnapshot],
        classes: &HashMap<i32, ProcessClass>,
    ) {
        let status = bat.status.unwrap_or(BatteryStatus::Unknown);
        let prev_status = self.last_bat.status;

        // Start a fresh battery session when unplugging (or on first discharging sample)
        let just_unplugged = status == BatteryStatus::Discharging
            && matches!(
                prev_status,
                Some(BatteryStatus::Charging | BatteryStatus::Full | BatteryStatus::NotCharging)
            );
        if just_unplugged || (self.session.is_none() && bat.present) {
            self.session = Some(BatterySession::new(unix_ts, &bat));
        }

        let dt = match self.last_ts {
            Some(prev) if unix_ts > prev => unix_ts - prev,
            _ => 0,
        };

        // Compute per-process CPU tick deltas
        let mut next_ticks: HashMap<(i32, u64), u64> = HashMap::with_capacity(procs.len());
        let mut app_deltas: HashMap<String, (f64, f64, f64)> = HashMap::new(); // (weighted_ticks, fg_secs, bg_secs)
        let mut total_weighted_ticks = 0.0f64;

        for p in procs {
            if p.is_kernel_thread {
                continue;
            }
            let key = (p.pid, p.starttime);
            let cur_ticks = p.cpu_ticks;
            next_ticks.insert(key, cur_ticks);

            if dt > 0
                && dt <= 120
                && let Some(&prev_ticks) = self.last_proc_ticks.get(&key)
                && cur_ticks > prev_ticks
            {
                let d_ticks = (cur_ticks - prev_ticks) as f64;
                let d_secs = d_ticks / TICKS_PER_SEC;
                let is_fg = classes.get(&p.pid).copied() == Some(ProcessClass::Vip);
                let weight = if is_fg { P_CORE_WEIGHT } else { E_CORE_WEIGHT };
                let weighted = d_ticks * weight;
                total_weighted_ticks += weighted;

                let name = app_group_name(p);
                let entry = app_deltas.entry(name).or_insert((0.0, 0.0, 0.0));
                entry.0 += weighted;
                if is_fg {
                    entry.1 += d_secs;
                } else {
                    entry.2 += d_secs;
                }
            }
        }
        self.last_proc_ticks = next_ticks;

        // Process energy accounting for valid non-suspend intervals (1..=120s)
        if dt > 0 && dt <= 120 {
            let dt_f = dt as f64;
            let prev_rapl = self.last_rapl.unwrap_or_default();
            let pkg_uj = rapl_delta_uj(prev_rapl.package_uj, rapl.package_uj, rapl.package_max_uj);
            let core_uj = rapl_delta_uj(prev_rapl.core_uj, rapl.core_uj, rapl.core_max_uj);
            let uncore_uj = rapl_delta_uj(prev_rapl.uncore_uj, rapl.uncore_uj, rapl.uncore_max_uj);
            let dram_uj = rapl_delta_uj(prev_rapl.dram_uj, rapl.dram_uj, rapl.dram_max_uj);

            let pkg_uw = (pkg_uj as f64 / dt_f) as u64;
            let core_uw = (core_uj as f64 / dt_f) as u64;
            let uncore_uw = (uncore_uj as f64 / dt_f) as u64;
            let dram_uw = (dram_uj as f64 / dt_f) as u64;

            // System power: use battery power_now when discharging, else RAPL package as floor
            let sys_power_uw = if bat.power_now_uw > 0 {
                bat.power_now_uw
            } else if status == BatteryStatus::Discharging
                && self.last_bat.energy_now_uwh > bat.energy_now_uwh
            {
                let d_uwh = self.last_bat.energy_now_uwh - bat.energy_now_uwh;
                ((d_uwh as f64 * 3600.0) / dt_f) as u64
            } else {
                pkg_uw
            };

            self.rolling_5m.push_back(RollingPoint {
                unix_ts,
                status,
                power_uw: sys_power_uw,
                pkg_uw,
                core_uw,
                uncore_uw,
                dram_uw,
            });
            while self.rolling_5m.len() > MAX_5M_SAMPLES
                || self
                    .rolling_5m
                    .front()
                    .is_some_and(|p| unix_ts.saturating_sub(p.unix_ts) > 300)
            {
                self.rolling_5m.pop_front();
            }

            // Accumulate into current session (track both discharging and AC, reset on unplug)
            let pkg_uwh = pkg_uj as f64 / 3600.0;
            let core_uwh = core_uj as f64 / 3600.0;
            let uncore_uwh = uncore_uj as f64 / 3600.0;
            let dram_uwh = dram_uj as f64 / 3600.0;
            let total_uwh = (sys_power_uw as f64 * dt_f) / 3600.0;

            if let Some(sess) = &mut self.session {
                sess.active_secs += dt_f;
                sess.total_uwh += total_uwh;
                sess.pkg_uwh += pkg_uwh;
                sess.core_uwh += core_uwh;
                sess.uncore_uwh += uncore_uwh;
                sess.dram_uwh += dram_uwh;

                // Attribute measured CPU package energy (or 35% of battery power if RAPL unavailable)
                // across active apps proportionally to weighted P/E CPU time.
                let cpu_budget_uwh = if pkg_uwh > 0.0 {
                    pkg_uwh
                } else {
                    total_uwh * 0.35
                };

                if total_weighted_ticks > 0.0 {
                    for (app, (weighted, fg_s, bg_s)) in app_deltas {
                        let share = weighted / total_weighted_ticks;
                        let e = sess.apps.entry(app).or_default();
                        e.energy_uwh += cpu_budget_uwh * share;
                        e.cpu_secs += fg_s + bg_s;
                        e.fg_cpu_secs += fg_s;
                        e.bg_cpu_secs += bg_s;
                    }
                }
            }

            // 1-minute history bucket aggregation
            let b_start = *self.bucket_start_ts.get_or_insert(unix_ts);
            self.bucket_samples += 1;
            self.bucket_power_mw_sum += sys_power_uw / 1000;
            self.bucket_pkg_mw_sum += pkg_uw / 1000;

            if unix_ts.saturating_sub(b_start) >= 60 && self.bucket_samples > 0 {
                self.history.push_back(HistoryBucket {
                    unix_ts,
                    capacity_pct: bat.capacity_pct,
                    status,
                    avg_power_mw: (self.bucket_power_mw_sum / self.bucket_samples as u64) as u32,
                    avg_pkg_mw: (self.bucket_pkg_mw_sum / self.bucket_samples as u64) as u32,
                });
                while self.history.len() > MAX_HISTORY_BUCKETS {
                    self.history.pop_front();
                }
                self.bucket_start_ts = Some(unix_ts);
                self.bucket_samples = 0;
                self.bucket_power_mw_sum = 0;
                self.bucket_pkg_mw_sum = 0;
            }
        }

        self.last_ts = Some(unix_ts);
        self.last_bat = bat;
        self.last_rapl = Some(rapl);
    }

    pub fn avg_5m_watts(&self) -> (f64, f64, f64, f64, f64) {
        let cur_status = self.last_bat.status.unwrap_or(BatteryStatus::Unknown);
        let matching: Vec<&RollingPoint> = self
            .rolling_5m
            .iter()
            .filter(|p| p.status == cur_status && p.power_uw > 0)
            .collect();
        if matching.is_empty() {
            let now_w = self.last_bat.power_now_uw as f64 / 1_000_000.0;
            return (now_w, 0.0, 0.0, 0.0, 0.0);
        }
        let n = matching.len() as f64;
        let sys_w = matching.iter().map(|p| p.power_uw as f64).sum::<f64>() / (n * 1_000_000.0);
        let pkg_w = matching.iter().map(|p| p.pkg_uw as f64).sum::<f64>() / (n * 1_000_000.0);
        let core_w = matching.iter().map(|p| p.core_uw as f64).sum::<f64>() / (n * 1_000_000.0);
        let uncore_w = matching.iter().map(|p| p.uncore_uw as f64).sum::<f64>() / (n * 1_000_000.0);
        let dram_w = matching.iter().map(|p| p.dram_uw as f64).sum::<f64>() / (n * 1_000_000.0);
        (sys_w, pkg_w, core_w, uncore_w, dram_w)
    }

    /// Format a clean, human-readable energy & battery-life report (like macOS Energy + Battery).
    pub fn format_report(&self, now_ts: u64) -> String {
        let mut out = String::new();
        let bat = &self.last_bat;
        let status = bat.status.unwrap_or(BatteryStatus::Unknown);
        let (avg5_w, avg5_pkg_w, avg5_core_w, avg5_uncore_w, avg5_dram_w) = self.avg_5m_watts();
        let now_w = bat.power_now_uw as f64 / 1_000_000.0;
        let energy_now_wh = bat.energy_now_uwh as f64 / 1_000_000.0;
        let energy_full_wh = bat.energy_full_uwh as f64 / 1_000_000.0;

        if !bat.present {
            out.push_str("Battery        : not detected\n");
        } else {
            out.push_str(&format!(
                "Battery        : {}% {} ({:.2} / {:.2} Wh)\n",
                bat.capacity_pct,
                status.as_str(),
                energy_now_wh,
                energy_full_wh
            ));

            match status {
                BatteryStatus::Discharging => {
                    let est_w = if avg5_w > 0.2 { avg5_w } else { now_w };
                    if est_w > 0.2 {
                        let eta_secs = ((energy_now_wh / est_w) * 3600.0) as u64;
                        let full_secs = ((energy_full_wh / est_w) * 3600.0) as u64;
                        out.push_str(&format!(
                            "Estimated left : ~{}  (@ {:.1} W 5m avg; {:.1} W right now)\n",
                            format_duration(eta_secs),
                            est_w,
                            now_w
                        ));
                        out.push_str(&format!(
                            "Full-charge est: ~{}  at this pace\n",
                            format_duration(full_secs)
                        ));
                    } else {
                        out.push_str("Estimated left : calculating...\n");
                    }
                }
                BatteryStatus::Charging => {
                    let rem_wh = (energy_full_wh - energy_now_wh).max(0.0);
                    if now_w > 0.5 && rem_wh > 0.05 {
                        let eta_secs = ((rem_wh / now_w) * 3600.0) as u64;
                        out.push_str(&format!(
                            "Time to full   : ~{}  (+{:.1} W charging)\n",
                            format_duration(eta_secs),
                            now_w
                        ));
                    } else {
                        out.push_str(&format!("Charging       : {:.1} W\n", now_w));
                    }
                }
                _ => {
                    out.push_str(&format!(
                        "Power draw     : {:.1} W (5m avg {:.1} W)\n",
                        now_w, avg5_w
                    ));
                }
            }
        }

        if let Some(sess) = &self.session {
            let elapsed = now_ts.saturating_sub(sess.start_ts).max(1);
            let sess_avg_w = if sess.active_secs >= 10.0 {
                (sess.total_uwh * 3600.0) / (sess.active_secs * 1_000_000.0)
            } else {
                avg5_w
            };
            let delta_wh = if sess.start_energy_uwh > bat.energy_now_uwh {
                (sess.start_energy_uwh - bat.energy_now_uwh) as f64 / 1_000_000.0
            } else {
                sess.total_uwh / 1_000_000.0
            };

            let label = if status == BatteryStatus::Discharging {
                "Since unplug   "
            } else {
                "Current session"
            };
            out.push_str(&format!(
                "{label}: {}  ({}% -> {}%, -{:.2} Wh, avg {:.1} W)",
                format_duration(elapsed),
                sess.start_pct,
                bat.capacity_pct,
                delta_wh,
                sess_avg_w
            ));
            if status == BatteryStatus::Discharging && sess.active_secs >= 60.0 && sess_avg_w > 0.2
            {
                let sess_eta = ((energy_now_wh / sess_avg_w) * 3600.0) as u64;
                out.push_str(&format!(
                    "  -> ~{} left at session pace",
                    format_duration(sess_eta)
                ));
            }
            out.push('\n');

            // Power breakdown (RAPL + Platform/Display)
            let platform_w = (avg5_w - avg5_pkg_w).max(0.0);
            let other_pkg_w = (avg5_pkg_w - avg5_core_w - avg5_uncore_w).max(0.0);
            out.push('\n');
            out.push_str("Power breakdown (5m avg):\n");
            if avg5_pkg_w > 0.01 {
                out.push_str(&format!(
                    "  CPU Cores    : {:>5.2} W   (Package total: {:.2} W)\n",
                    avg5_core_w, avg5_pkg_w
                ));
                out.push_str(&format!(
                    "  iGPU/Uncore  : {:>5.2} W   (SoC/Ring: {:.2} W)\n",
                    avg5_uncore_w, other_pkg_w
                ));
                out.push_str(&format!("  DRAM         : {:>5.2} W\n", avg5_dram_w));
                if bat.present && status == BatteryStatus::Discharging {
                    out.push_str(&format!(
                        "  Display/Rest : {:>5.2} W   (screen, Wi-Fi, NVMe, chassis)\n",
                        platform_w
                    ));
                }
            } else {
                out.push_str(&format!("  System total : {:>5.2} W\n", avg5_w));
            }

            // Per-app energy table
            let mut ranked: Vec<(&String, &AppEnergy)> = sess.apps.iter().collect();
            ranked.sort_by(|a, b| {
                b.1.energy_uwh
                    .partial_cmp(&a.1.energy_uwh)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            let total_app_uwh: f64 = ranked.iter().map(|(_, e)| e.energy_uwh).sum();
            out.push('\n');
            if ranked.is_empty() {
                out.push_str("Top energy consumers: collecting samples (check again in ~10s)...\n");
            } else {
                out.push_str(&format!(
                    "Top energy consumers (this session, {}):\n",
                    format_duration(elapsed)
                ));
                out.push_str(&format!(
                    "  {:<22} {:<6} {:>7} {:>9} {:>7}  {}\n",
                    "APP", "LANE", "AVG W", "USED mWh", "SHARE", "CPU TIME (FG/BG)"
                ));
                let active_hrs = (sess.active_secs / 3600.0).max(1.0 / 3600.0);
                for (name, e) in ranked.into_iter().take(12) {
                    let mwh = e.energy_uwh / 1000.0;
                    let avg_w = (e.energy_uwh / 1_000_000.0) / active_hrs;
                    let share = if total_app_uwh > 0.0 {
                        (e.energy_uwh / total_app_uwh) * 100.0
                    } else {
                        0.0
                    };
                    let lane = if e.fg_cpu_secs > 0.1 && e.bg_cpu_secs > 0.1 {
                        "P+E"
                    } else if e.fg_cpu_secs >= e.bg_cpu_secs {
                        "P"
                    } else {
                        "LP-E"
                    };
                    let name_trunc = if name.len() > 22 { &name[..22] } else { name };
                    out.push_str(&format!(
                        "  {:<22} {:<6} {:>6.2}W {:>8.1} {:>6.1}%  {} ({}/{})\n",
                        name_trunc,
                        lane,
                        avg_w,
                        mwh,
                        share,
                        format_short_secs(e.cpu_secs),
                        format_short_secs(e.fg_cpu_secs),
                        format_short_secs(e.bg_cpu_secs),
                    ));
                }
            }
        }

        // Sparkline if we have >= 2 minutes of history
        if self.history.len() >= 2 {
            out.push('\n');
            let slice: Vec<&HistoryBucket> = self
                .history
                .iter()
                .rev()
                .take(48)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let watts_spark = sparkline(
                &slice
                    .iter()
                    .map(|b| b.avg_power_mw as f64)
                    .collect::<Vec<_>>(),
            );
            let pct_first = slice.first().map(|b| b.capacity_pct).unwrap_or(0);
            let pct_last = slice.last().map(|b| b.capacity_pct).unwrap_or(0);
            let max_w = slice.iter().map(|b| b.avg_power_mw).max().unwrap_or(0) as f64 / 1000.0;
            let min_w = slice.iter().map(|b| b.avg_power_mw).min().unwrap_or(0) as f64 / 1000.0;
            out.push_str(&format!(
                "Power history ({}m, {}% -> {}%, {:.1}-{:.1} W):\n  {}\n",
                slice.len(),
                pct_first,
                pct_last,
                min_w,
                max_w,
                watts_spark
            ));
        }

        out
    }

    pub fn serialize_history(&self) -> String {
        let mut s = String::from("# unix_ts\tcapacity_pct\tstatus\tavg_power_mw\tavg_pkg_mw\n");
        for b in &self.history {
            s.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                b.unix_ts,
                b.capacity_pct,
                b.status.short_char(),
                b.avg_power_mw,
                b.avg_pkg_mw
            ));
        }
        s
    }

    pub fn load_history(&mut self, raw: &str) {
        self.history.clear();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = trimmed.split('\t').collect();
            if cols.len() < 5 {
                continue;
            }
            if let (Ok(ts), Ok(pct), Some(sc), Ok(pmw), Ok(pkg)) = (
                cols[0].parse::<u64>(),
                cols[1].parse::<u8>(),
                cols[2].chars().next(),
                cols[3].parse::<u32>(),
                cols[4].parse::<u32>(),
            ) {
                self.history.push_back(HistoryBucket {
                    unix_ts: ts,
                    capacity_pct: pct,
                    status: BatteryStatus::from_short_char(sc),
                    avg_power_mw: pmw,
                    avg_pkg_mw: pkg,
                });
            }
        }
        while self.history.len() > MAX_HISTORY_BUCKETS {
            self.history.pop_front();
        }
    }
}

pub fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{secs}s")
    }
}

fn format_short_secs(secs: f64) -> String {
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn sparkline(values: &[f64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if values.is_empty() {
        return String::new();
    }
    let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let span = (max - min).max(1.0);
    values
        .iter()
        .map(|&v| {
            let idx = (((v - min) / span) * 7.0).round().clamp(0.0, 7.0) as usize;
            BARS[idx]
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub bat_power_dw: Vec<u16>,
    pub pkg_power_dw: Vec<u16>,
    pub pkg_c: Vec<u16>,
    pub skin_c: Vec<u16>,
}

/// Rolling time-bucketed telemetry history for TUI and GNOME Shell sparklines.
///
/// Averages incoming live samples into fixed `bucket_secs` (10s) windows so graphs
/// scroll smoothly over 8 minutes (`48 * 10s`) instead of racing across on every tick.
/// Keeps battery power (`bat_power_dw`) and RAPL CPU package power (`pkg_power_dw`)
/// strictly separated so AC hold / charging transitions never mix units.
#[derive(Debug, Clone)]
pub struct TelemetryHistory {
    bucket_secs: u64,
    max_buckets: usize,
    power_dw: VecDeque<u16>,
    pkg_dw: VecDeque<u16>,
    pkg_c: VecDeque<u16>,
    skin_c: VecDeque<u16>,
    cur_bucket: Option<u64>,
    power_sum: u64,
    power_cnt: u32,
    pkg_w_sum: u64,
    pkg_w_cnt: u32,
    pkg_sum: u64,
    pkg_cnt: u32,
    skin_sum: u64,
    skin_cnt: u32,
}

impl Default for TelemetryHistory {
    fn default() -> Self {
        Self::new(10, 48)
    }
}

impl TelemetryHistory {
    pub fn new(bucket_secs: u64, max_buckets: usize) -> Self {
        Self {
            bucket_secs: bucket_secs.max(1),
            max_buckets: max_buckets.max(2),
            power_dw: VecDeque::new(),
            pkg_dw: VecDeque::new(),
            pkg_c: VecDeque::new(),
            skin_c: VecDeque::new(),
            cur_bucket: None,
            power_sum: 0,
            power_cnt: 0,
            pkg_w_sum: 0,
            pkg_w_cnt: 0,
            pkg_sum: 0,
            pkg_cnt: 0,
            skin_sum: 0,
            skin_cnt: 0,
        }
    }

    pub fn bucket_secs(&self) -> u64 {
        self.bucket_secs
    }

    pub fn push(
        &mut self,
        unix_ts: u64,
        bat_power_w: Option<f64>,
        pkg_power_w: Option<f64>,
        pkg_c: Option<f64>,
        skin_c: Option<f64>,
    ) {
        let bucket = unix_ts / self.bucket_secs;
        if let Some(prev) = self.cur_bucket
            && bucket != prev
        {
            self.flush_current();
        }
        self.cur_bucket = Some(bucket);

        if let Some(w) = bat_power_w
            && w > 0.05
        {
            self.power_sum += (w * 10.0).round().clamp(0.0, u16::MAX as f64) as u64;
            self.power_cnt += 1;
        }
        if let Some(w) = pkg_power_w
            && w > 0.05
        {
            self.pkg_w_sum += (w * 10.0).round().clamp(0.0, u16::MAX as f64) as u64;
            self.pkg_w_cnt += 1;
        }
        if let Some(t) = pkg_c
            && t > 0.0
        {
            self.pkg_sum += t.round().clamp(0.0, u16::MAX as f64) as u64;
            self.pkg_cnt += 1;
        }
        if let Some(t) = skin_c
            && t > 0.0
        {
            self.skin_sum += t.round().clamp(0.0, u16::MAX as f64) as u64;
            self.skin_cnt += 1;
        }
    }

    fn flush_current(&mut self) {
        let limit = self.max_buckets.saturating_sub(1);
        if self.power_cnt > 0 {
            self.power_dw
                .push_back((self.power_sum / self.power_cnt as u64) as u16);
            while self.power_dw.len() > limit {
                self.power_dw.pop_front();
            }
        }
        if self.pkg_w_cnt > 0 {
            self.pkg_dw
                .push_back((self.pkg_w_sum / self.pkg_w_cnt as u64) as u16);
            while self.pkg_dw.len() > limit {
                self.pkg_dw.pop_front();
            }
        }
        if self.pkg_cnt > 0 {
            self.pkg_c
                .push_back((self.pkg_sum / self.pkg_cnt as u64) as u16);
            while self.pkg_c.len() > limit {
                self.pkg_c.pop_front();
            }
        }
        if self.skin_cnt > 0 {
            self.skin_c
                .push_back((self.skin_sum / self.skin_cnt as u64) as u16);
            while self.skin_c.len() > limit {
                self.skin_c.pop_front();
            }
        }
        self.power_sum = 0;
        self.power_cnt = 0;
        self.pkg_w_sum = 0;
        self.pkg_w_cnt = 0;
        self.pkg_sum = 0;
        self.pkg_cnt = 0;
        self.skin_sum = 0;
        self.skin_cnt = 0;
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let mut p: Vec<u16> = self.power_dw.iter().copied().collect();
        if self.power_cnt > 0 {
            p.push((self.power_sum / self.power_cnt as u64) as u16);
        }
        let mut pw: Vec<u16> = self.pkg_dw.iter().copied().collect();
        if self.pkg_w_cnt > 0 {
            pw.push((self.pkg_w_sum / self.pkg_w_cnt as u64) as u16);
        }
        let mut t: Vec<u16> = self.pkg_c.iter().copied().collect();
        if self.pkg_cnt > 0 {
            t.push((self.pkg_sum / self.pkg_cnt as u64) as u16);
        }
        let mut s: Vec<u16> = self.skin_c.iter().copied().collect();
        if self.skin_cnt > 0 {
            s.push((self.skin_sum / self.skin_cnt as u64) as u16);
        }
        TelemetrySnapshot {
            bat_power_dw: p,
            pkg_power_dw: pw,
            pkg_c: t,
            skin_c: s,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_snap(pid: i32, exe: &str, cgroup: &str, ticks: u64) -> ProcessSnapshot {
        ProcessSnapshot {
            pid,
            ppid: 1,
            pgrp: pid,
            tty_nr: 0,
            tpgid: -1,
            starttime: 1,
            num_threads: 1,
            cpu_ticks: ticks,
            comm: exe.into(),
            exe_name: Some(exe.into()),
            cgroup: cgroup.into(),
            is_kernel_thread: false,
        }
    }

    #[test]
    fn handles_rapl_counter_wraparound() {
        assert_eq!(rapl_delta_uj(Some(100), Some(250), Some(1000)), 150);
        assert_eq!(rapl_delta_uj(Some(900), Some(50), Some(1000)), 150);
        assert_eq!(rapl_delta_uj(None, Some(50), Some(1000)), 0);
    }

    #[test]
    fn attributes_energy_by_weighted_p_vs_e_cpu_and_estimates_battery_life() {
        let mut tracker = EnergyTracker::default();
        let bat0 = BatterySample {
            present: true,
            status: Some(BatteryStatus::Discharging),
            capacity_pct: 80,
            energy_now_uwh: 46_400_000,
            energy_full_uwh: 58_000_000,
            power_now_uw: 8_000_000, // 8.0 W
        };
        let rapl0 = RaplSample {
            package_uj: Some(100_000_000),
            package_max_uj: Some(u64::MAX),
            core_uj: Some(50_000_000),
            core_max_uj: Some(u64::MAX),
            uncore_uj: Some(20_000_000),
            uncore_max_uj: Some(u64::MAX),
            dram_uj: Some(10_000_000),
            dram_max_uj: Some(u64::MAX),
        };
        let p_ff_0 = mk_snap(10, "firefox", "0::/user.slice/ff.scope", 1000);
        let p_pod_0 = mk_snap(
            20,
            "rustc",
            "0::/user.slice/libpod-abc.scope/container",
            2000,
        );
        let mut classes = HashMap::new();
        classes.insert(10, ProcessClass::Vip);
        classes.insert(20, ProcessClass::Other);

        tracker.record_sample(1000, bat0, rapl0, &[p_ff_0, p_pod_0], &classes);

        // 10 seconds later: 8 W system, 3 W package (30 J = 30_000_000 uJ), both ran 100 ticks (1s CPU)
        let bat1 = BatterySample {
            energy_now_uwh: 46_377_778,
            ..bat0
        };
        let rapl1 = RaplSample {
            package_uj: Some(130_000_000),
            core_uj: Some(68_000_000),
            uncore_uj: Some(26_000_000),
            dram_uj: Some(14_000_000),
            ..rapl0
        };
        let p_ff_1 = mk_snap(10, "firefox", "0::/user.slice/ff.scope", 1100);
        let p_pod_1 = mk_snap(
            20,
            "rustc",
            "0::/user.slice/libpod-abc.scope/container",
            2100,
        );

        tracker.record_sample(1010, bat1, rapl1, &[p_ff_1, p_pod_1], &classes);

        let report = tracker.format_report(1010);
        // 46.38 Wh / 8.0 W = ~5h 47m remaining; 58 Wh / 8.0 W = ~7h 15m full-charge
        assert!(report.contains("5h 47m"), "report was:\n{report}");
        assert!(report.contains("7h 15m"), "report was:\n{report}");
        assert!(report.contains("firefox"), "report was:\n{report}");
        assert!(
            report.contains("podman (containers)"),
            "report was:\n{report}"
        );

        // Firefox (P-core weight 2.2) should be attributed more energy than podman (LP-E weight 1.0)
        let sess = tracker.session.as_ref().unwrap();
        assert!(
            sess.apps["firefox"].energy_uwh > sess.apps["podman (containers)"].energy_uwh * 2.0
        );
    }

    #[test]
    fn history_roundtrip_and_duration_formatting() {
        let mut t = EnergyTracker::default();
        t.history.push_back(HistoryBucket {
            unix_ts: 1700000000,
            capacity_pct: 79,
            status: BatteryStatus::Discharging,
            avg_power_mw: 8450,
            avg_pkg_mw: 2100,
        });
        let raw = t.serialize_history();
        let mut t2 = EnergyTracker::default();
        t2.load_history(&raw);
        assert_eq!(t2.history.len(), 1);
        assert_eq!(t2.history[0].capacity_pct, 79);
        assert_eq!(t2.history[0].avg_power_mw, 8450);

        assert_eq!(format_duration(3661), "1h 01m");
        assert_eq!(format_duration(125), "2m");
        assert_eq!(format_duration(42), "42s");
    }

    #[test]
    fn telemetry_history_buckets_by_10s_averages_in_bucket_and_caps_at_max() {
        let mut h = TelemetryHistory::new(10, 4);

        // Multiple samples within bucket 100 (t=1000..1009) average into a single bar
        h.push(1001, Some(6.0), Some(4.0), Some(48.0), Some(38.0));
        h.push(1005, Some(8.0), Some(6.0), Some(52.0), Some(40.0));
        let snap = h.snapshot();
        assert_eq!(snap.bat_power_dw, vec![70]); // 7.0W average in tenths
        assert_eq!(snap.pkg_power_dw, vec![50]); // 5.0W average in tenths
        assert_eq!(snap.pkg_c, vec![50]);
        assert_eq!(snap.skin_c, vec![39]);

        // Crossing into buckets 101..105 finalizes previous bars and caps total at 4
        for step in 1..=5u64 {
            h.push(
                1000 + step * 10,
                Some(10.0 + step as f64),
                Some(8.0 + step as f64),
                Some(50.0 + step as f64),
                Some(40.0 + step as f64),
            );
        }
        let snap2 = h.snapshot();
        assert_eq!(snap2.bat_power_dw, vec![120, 130, 140, 150]);
        assert_eq!(snap2.pkg_power_dw, vec![100, 110, 120, 130]);
        assert_eq!(snap2.pkg_c, vec![52, 53, 54, 55]);
        assert_eq!(snap2.skin_c, vec![42, 43, 44, 45]);
    }

    #[test]
    fn telemetry_history_keeps_battery_and_rapl_pkg_watts_isolated() {
        let mut h = TelemetryHistory::new(10, 8);
        // On battery: both bat_power_w and pkg_power_w are tracked in separate series
        h.push(1000, Some(8.0), Some(2.5), Some(50.0), Some(38.0));
        // Plugged into AC hold: bat_power_w is None, pkg_power_w spikes to 29.5W
        h.push(1010, None, Some(29.5), Some(91.0), Some(58.0));

        let snap = h.snapshot();
        assert_eq!(snap.bat_power_dw, vec![80]);
        assert_eq!(snap.pkg_power_dw, vec![25, 295]);
    }
}

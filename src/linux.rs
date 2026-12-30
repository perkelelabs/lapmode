use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::acpi_event::ModeKeySocket;
use crate::config::{PowerProfile, normalize_vt_name};
use crate::energy::{BatterySample, BatteryStatus, RaplSample};
use crate::policy::{
    DesiredSysfs, PpdHold, ProcessSnapshot, ThreadKey, ThreadTarget, VtSessionInfo,
};
use crate::topology::{CpuInfo, CpuTopology};

pub const SOCKET_DIR: &str = "/run/lapmode";
pub const SOCKET_PATH: &str = "/run/lapmode/control.sock";
const ACTIVE_VT_PATH: &str = "/sys/class/tty/tty0/active";
const PLATFORM_PROFILE_PATH: &str = "/sys/firmware/acpi/platform_profile";
const PLATFORM_PROFILE_CHOICES_PATH: &str = "/sys/firmware/acpi/platform_profile_choices";

const PF_KTHREAD: u64 = 0x0020_0000;

const SCHED_OTHER: u32 = 0;
const SCHED_BATCH: u32 = 3;
const SCHED_IDLE: u32 = 5;

const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
const SCHED_FLAG_UTIL_CLAMP_MIN: u64 = 0x20;
const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;
const SCHED_FLAG_KEEP_ALL: u64 = SCHED_FLAG_KEEP_POLICY | SCHED_FLAG_KEEP_PARAMS;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SchedAttr {
    pub size: u32,
    pub sched_policy: u32,
    pub sched_flags: u64,
    pub sched_nice: i32,
    pub sched_priority: u32,
    pub sched_runtime: u64,
    pub sched_deadline: u64,
    pub sched_period: u64,
    pub sched_util_min: u32,
    pub sched_util_max: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct ThreadStat {
    pub key: ThreadKey,
    pub nice: i32,
}

#[derive(Debug, Clone)]
pub struct CpuRuntimeStatus {
    pub id: usize,
    pub cur_freq_khz: Option<u64>,
    pub max_freq_khz: Option<u64>,
    pub epp: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
}

pub fn detect_topology() -> CpuTopology {
    let mut infos = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") else {
        return CpuTopology::from_infos(infos);
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(num_str) = name_str.strip_prefix("cpu") else {
            continue;
        };
        let Ok(id) = num_str.parse::<usize>() else {
            continue;
        };

        let base = entry.path();
        if let Ok(online) = fs::read_to_string(base.join("online"))
            && online.trim() == "0"
        {
            continue;
        }

        let capacity = fs::read_to_string(base.join("cpu_capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let max_freq_khz = fs::read_to_string(base.join("cpufreq/cpuinfo_max_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());

        infos.push(CpuInfo {
            id,
            capacity,
            max_freq_khz,
        });
    }

    CpuTopology::from_infos(infos)
}

pub fn read_cpu_runtime_status(topo: &CpuTopology) -> Vec<CpuRuntimeStatus> {
    topo.all_cpus
        .iter()
        .map(|&id| {
            let base = format!("/sys/devices/system/cpu/cpu{id}/cpufreq");
            let cur_freq_khz = fs::read_to_string(format!("{base}/scaling_cur_freq"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let max_freq_khz = fs::read_to_string(format!("{base}/scaling_max_freq"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let epp = fs::read_to_string(format!("{base}/energy_performance_preference"))
                .ok()
                .map(|s| s.trim().to_string());
            CpuRuntimeStatus {
                id,
                cur_freq_khz,
                max_freq_khz,
                epp,
            }
        })
        .collect()
}

pub fn read_no_turbo() -> Option<bool> {
    if let Ok(s) = fs::read_to_string("/sys/devices/system/cpu/intel_pstate/no_turbo") {
        return Some(s.trim() == "1");
    }
    if let Ok(s) = fs::read_to_string("/sys/devices/system/cpu/cpufreq/boost") {
        return Some(s.trim() == "0");
    }
    None
}

/// Read the currently displayed Linux virtual terminal (e.g. `tty2`, `tty10`) from sysfs.
pub fn read_active_vt() -> Option<String> {
    let raw = fs::read_to_string(ACTIVE_VT_PATH).ok()?;
    normalize_vt_name(&raw)
}

/// Parse a `/run/systemd/sessions/<id>` key=value file into VT session metadata.
pub fn parse_systemd_session_file(raw: &str) -> Option<VtSessionInfo> {
    let mut uid: Option<u32> = None;
    let mut tty: Option<String> = None;
    let mut vtnr: Option<String> = None;
    let mut scope: Option<String> = None;
    let mut desktop: Option<String> = None;
    let mut service: Option<String> = None;
    let mut session_type: Option<String> = None;
    let mut leader_pid: Option<i32> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.trim() {
            "UID" => uid = val.parse().ok(),
            "TTY" => tty = normalize_vt_name(val),
            "VTNR" => vtnr = normalize_vt_name(val),
            "SCOPE" => scope = Some(val.to_string()),
            "DESKTOP" => desktop = Some(val.to_string()),
            "SERVICE" => service = Some(val.to_string()),
            "TYPE" => session_type = Some(val.to_string()),
            "LEADER" => leader_pid = val.parse().ok(),
            _ => {}
        }
    }

    let vt = tty.or(vtnr)?;
    Some(VtSessionInfo {
        vt,
        uid,
        scope,
        desktop,
        service,
        session_type,
        leader_pid,
    })
}

/// Enumerate all VT-bound `systemd-logind` sessions from `/run/systemd/sessions`.
pub fn read_vt_sessions() -> Vec<VtSessionInfo> {
    let Ok(entries) = fs::read_dir("/run/systemd/sessions") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        // Skip `.ref` FIFOs and auxiliary files
        if name_str.contains('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(entry.path())
            && let Some(info) = parse_systemd_session_file(&raw)
        {
            out.push(info);
        }
    }
    out
}

pub fn find_vt_session(vt: &str) -> Option<VtSessionInfo> {
    let norm = normalize_vt_name(vt)?;
    read_vt_sessions().into_iter().find(|s| s.vt == norm)
}

/// Pure resolver mapping a socket peer's cgroup + desktop hint + UID to its VT session.
pub fn resolve_peer_vt_from_meta(
    cgroup: &str,
    desktop_hint: Option<&str>,
    peer_uid: u32,
    sessions: &[VtSessionInfo],
) -> Option<String> {
    // 1. Direct match via `session-<id>.scope` in cgroup
    for seg in cgroup.split('/') {
        if seg.starts_with("session-")
            && seg.ends_with(".scope")
            && let Some(sess) = sessions.iter().find(|s| {
                s.scope
                    .as_deref()
                    .is_some_and(|sc| sc.eq_ignore_ascii_case(seg))
            })
        {
            return Some(sess.vt.clone());
        }
    }

    // 2. Match user-service compositor (e.g. `org.gnome.Shell@wayland.service`) by desktop hint
    let user_sessions: Vec<&VtSessionInfo> = sessions
        .iter()
        .filter(|s| s.uid == Some(peer_uid))
        .collect();

    if let Some(hint) = desktop_hint.filter(|h| !h.is_empty()) {
        let hint_low = hint.to_ascii_lowercase();
        if let Some(sess) = user_sessions.iter().find(|s| {
            s.desktop
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(&hint_low))
        }) {
            return Some(sess.vt.clone());
        }
    }

    // 3. Match display-manager graphical session (GDM/SDDM/LightDM often leave DESKTOP empty)
    if let Some(sess) = user_sessions.iter().find(|s| {
        s.is_display_manager()
            && s.session_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("wayland") || t.eq_ignore_ascii_case("x11"))
    }) {
        return Some(sess.vt.clone());
    }

    // 4. Fallback: sole graphical session for this UID
    let graphical: Vec<&VtSessionInfo> = user_sessions
        .into_iter()
        .filter(|s| {
            s.session_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("wayland") || t.eq_ignore_ascii_case("x11"))
        })
        .collect();
    if graphical.len() == 1 {
        return Some(graphical[0].vt.clone());
    }

    None
}

fn read_proc_desktop_hint(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    let mut fallback: Option<String> = None;
    for entry in raw.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(v) = s.strip_prefix("XDG_SESSION_DESKTOP=")
            && !v.trim().is_empty()
        {
            return Some(v.trim().to_string());
        }
        if let Some(v) = s.strip_prefix("XDG_CURRENT_DESKTOP=")
            && !v.trim().is_empty()
        {
            fallback = Some(v.trim().split(':').next().unwrap_or(v.trim()).to_string());
        }
    }
    fallback
}

/// Resolve which Linux VT a local control-socket peer (such as GNOME Shell) belongs to.
pub fn resolve_peer_vt(peer_pid: i32, peer_uid: u32) -> Option<String> {
    if peer_pid <= 2 {
        return None;
    }
    let sessions = read_vt_sessions();
    if sessions.is_empty() {
        return None;
    }
    let cgroup = fs::read_to_string(format!("/proc/{peer_pid}/cgroup"))
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .unwrap_or_default();
    let desktop_hint = read_proc_desktop_hint(peer_pid);
    resolve_peer_vt_from_meta(&cgroup, desktop_hint.as_deref(), peer_uid, &sessions)
}

pub fn read_platform_profile() -> Option<String> {
    let raw = fs::read_to_string(PLATFORM_PROFILE_PATH).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn read_platform_profile_choices() -> Vec<String> {
    fs::read_to_string(PLATFORM_PROFILE_CHOICES_PATH)
        .ok()
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Parse `/proc/acpi/button/lid/*/state` contents into `Some(true)` for closed,
/// `Some(false)` for open, or `None` when unrecognized.
pub fn parse_acpi_lid_state(raw: &str) -> Option<bool> {
    let val = raw
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("state:").map(str::trim))
        .unwrap_or_else(|| raw.trim());
    let lower = val.to_ascii_lowercase();
    if lower.contains("closed") {
        Some(true)
    } else if lower.contains("open") {
        Some(false)
    } else {
        None
    }
}

/// Returns true if any ACPI lid button reports `closed`. Defaults to `false` on
/// desktops or systems without `/proc/acpi/button/lid/*/state`.
pub fn is_lid_closed() -> bool {
    let Ok(entries) = fs::read_dir("/proc/acpi/button/lid") else {
        return false;
    };
    for entry in entries.flatten() {
        let state_path = entry.path().join("state");
        if let Ok(raw) = fs::read_to_string(state_path)
            && parse_acpi_lid_state(&raw) == Some(true)
        {
            return true;
        }
    }
    false
}

/// Write `/sys/firmware/acpi/platform_profile` if supported by the kernel and listed in
/// `platform_profile_choices`. Returns true if the file was modified.
pub fn write_platform_profile(desired: &str) -> bool {
    let path = Path::new(PLATFORM_PROFILE_PATH);
    if !path.exists() {
        return false;
    }
    let choices = read_platform_profile_choices();
    if !choices.is_empty() && !choices.iter().any(|c| c == desired) {
        return false;
    }
    write_sysfs_if_changed(path, desired)
}

fn read_profile_file_with_mtime(path: &str) -> Option<(String, Option<SystemTime>)> {
    let mut file = fs::File::open(path).ok()?;
    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    let mtime = file.metadata().ok().and_then(|m| m.modified().ok());
    Some((content, mtime))
}

/// Resolve the active power profile from TuneD's `/etc/tuned/active_profile` and
/// `tuned-ppd`'s `/etc/tuned/ppd_base_profile`.
///
/// TuneD writes `active_profile` on every actual profile switch (including `HoldProfile`
/// holds, AC/DC switches, and `tuned-adm`), whereas `tuned-ppd` writes `ppd_base_profile`
/// ~10-20 ms before TuneD's worker thread flushes `active_profile` on explicit user changes.
/// Prefer `ppd_base_profile` only when it is strictly newer than `active_profile`; otherwise
/// trust `active_profile` as ground truth so holds and `tuned-ppd` races cannot leave
/// `lapmode` stuck on a stale `ppd_base_profile`.
pub fn resolve_active_profile(
    active: Option<(&str, Option<SystemTime>)>,
    ppd_base: Option<(&str, Option<SystemTime>)>,
) -> (PowerProfile, String) {
    let parsed_active = active.and_then(|(raw, mtime)| {
        let trimmed = raw.trim();
        PowerProfile::parse_any(trimmed).map(|p| (p, trimmed.to_string(), mtime))
    });
    let parsed_ppd = ppd_base.and_then(|(raw, mtime)| {
        let trimmed = raw.trim();
        PowerProfile::parse_any(trimmed).map(|p| (p, trimmed.to_string(), mtime))
    });

    match (parsed_active, parsed_ppd) {
        (Some((ap, araw, am)), Some((pp, praw, pm))) => {
            if let (Some(am), Some(pm)) = (am, pm)
                && pm > am
            {
                (pp, praw)
            } else {
                (ap, araw)
            }
        }
        (Some((ap, araw, _)), None) => (ap, araw),
        (None, Some((pp, praw, _))) => (pp, praw),
        (None, None) => (PowerProfile::Balanced, "balanced (fallback)".to_string()),
    }
}

pub fn read_active_profile() -> (PowerProfile, String) {
    let active = read_profile_file_with_mtime("/etc/tuned/active_profile");
    let ppd = read_profile_file_with_mtime("/etc/tuned/ppd_base_profile");
    resolve_active_profile(
        active.as_ref().map(|(s, m)| (s.as_str(), *m)),
        ppd.as_ref().map(|(s, m)| (s.as_str(), *m)),
    )
}

/// Read `tuned-ppd`'s persisted base profile from `/etc/tuned/ppd_base_profile`.
pub fn read_ppd_base_profile() -> Option<PowerProfile> {
    let raw = fs::read_to_string("/etc/tuned/ppd_base_profile").ok()?;
    PowerProfile::parse_any(raw.trim())
}

pub fn apply_sysfs(desired: &DesiredSysfs) -> usize {
    let mut writes = 0;

    let no_turbo_path = Path::new("/sys/devices/system/cpu/intel_pstate/no_turbo");
    let cpufreq_boost_path = Path::new("/sys/devices/system/cpu/cpufreq/boost");
    if no_turbo_path.exists() {
        let target = if desired.no_turbo { "1" } else { "0" };
        if write_sysfs_if_changed(no_turbo_path, target) {
            writes += 1;
        }
    } else if cpufreq_boost_path.exists() {
        let target = if desired.no_turbo { "0" } else { "1" };
        if write_sysfs_if_changed(cpufreq_boost_path, target) {
            writes += 1;
        }
    }

    for (cpu, epp) in &desired.per_cpu_epp {
        let path_str =
            format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/energy_performance_preference");
        let path = Path::new(&path_str);
        if path.exists() && write_sysfs_if_changed(path, epp) {
            writes += 1;
        }
    }

    for (cpu, cap_khz) in &desired.per_cpu_max_khz {
        let base = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq");
        let max_path_str = format!("{base}/scaling_max_freq");
        let max_path = Path::new(&max_path_str);
        if !max_path.exists() {
            continue;
        }
        let hw_max = fs::read_to_string(format!("{base}/cpuinfo_max_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        let hw_min = fs::read_to_string(format!("{base}/cpuinfo_min_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(400_000);
        let Some(hw_max) = hw_max else {
            continue;
        };
        let target_khz = match cap_khz {
            Some(cap) => (*cap).clamp(hw_min, hw_max),
            None => hw_max,
        };
        if write_sysfs_if_changed(max_path, &target_khz.to_string()) {
            writes += 1;
        }
    }

    writes
}

/// Restore `scaling_max_freq` to hardware `cpuinfo_max_freq` on all CPUs on daemon exit.
pub fn restore_cpu_freq_limits(topo: &CpuTopology) {
    for &cpu in &topo.all_cpus {
        let base = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq");
        if let Ok(hw_max) = fs::read_to_string(format!("{base}/cpuinfo_max_freq")) {
            let trimmed = hw_max.trim();
            if !trimmed.is_empty() {
                let _ =
                    write_sysfs_if_changed(Path::new(&format!("{base}/scaling_max_freq")), trimmed);
            }
        }
    }
}

/// Scan `/sys/class/leds/*kbd_backlight*` and return sorted `(led_name, brightness)` pairs.
pub fn read_kbd_backlights() -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/leds") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.contains("kbd_backlight") {
            continue;
        }
        let path = entry.path().join("brightness");
        if let Ok(raw) = fs::read_to_string(&path)
            && let Ok(val) = raw.trim().parse::<u32>()
        {
            out.push((name, val));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Write keyboard backlight brightness to `/sys/class/leds/<name>/brightness` if changed.
pub fn write_kbd_backlight(name: &str, value: u32) -> bool {
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return false;
    }
    let path = Path::new("/sys/class/leds").join(name).join("brightness");
    path.exists() && write_sysfs_if_changed(&path, &value.to_string())
}

fn write_sysfs_if_changed(path: &Path, desired: &str) -> bool {
    if let Ok(cur) = fs::read_to_string(path)
        && cur.trim() == desired
    {
        return false;
    }
    match fs::write(path, format!("{desired}\n")) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "lapmode: failed to write {}='{}': {e}",
                path.display(),
                desired
            );
            false
        }
    }
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read system uptime in kernel clock ticks (`USER_HZ = 100` ticks/sec on Linux x86_64/arm64)
/// for comparing against `/proc/<pid>/stat` `starttime`.
pub fn read_uptime_ticks() -> Option<u64> {
    let raw = fs::read_to_string("/proc/uptime").ok()?;
    let secs = raw.split_whitespace().next()?.parse::<f64>().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some((secs * 100.0) as u64)
    } else {
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct ThermalSnapshot {
    pub pkg_temp_c: Option<f64>,
    pub skin_temp_c: Option<f64>,
    pub wifi_temp_c: Option<f64>,
    pub fan_rpms: Vec<u32>,
    pub fan_level: Option<String>,
    pub fan1_level: Option<String>,
    pub fan2_level: Option<String>,
    pub dual_fan_available: bool,
    pub fan_control_enabled: bool,
}

/// Read CPU package, chassis skin, and Wi-Fi temperatures without triggering EC fan reads
/// or ACPI EC-backed fallback zones (`acpitz`, `TCPU`) when zero-EC sensors are present.
pub fn read_temps_only() -> ThermalSnapshot {
    let mut snap = ThermalSnapshot::default();
    let mut tcpu_paths: Vec<PathBuf> = Vec::new();
    let mut acpitz_paths: Vec<PathBuf> = Vec::new();

    let read_temp_c = |base: &Path| -> Option<f64> {
        let temp_raw = fs::read_to_string(base.join("temp")).ok()?;
        let milli_c = temp_raw.trim().parse::<i64>().ok()?;
        if milli_c <= 0 || milli_c > 125_000 {
            return None;
        }
        Some(milli_c as f64 / 1000.0)
    };

    if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("thermal_zone") {
                continue;
            }
            let base = entry.path();
            let Ok(ztype) = fs::read_to_string(base.join("type")) else {
                continue;
            };
            let zt = ztype.trim();
            if zt == "x86_pkg_temp" {
                if let Some(c) = read_temp_c(&base) {
                    snap.pkg_temp_c = Some(c);
                }
            } else if zt.starts_with("SEN") || zt.eq_ignore_ascii_case("tskin") {
                if let Some(c) = read_temp_c(&base) {
                    snap.skin_temp_c = Some(snap.skin_temp_c.map_or(c, |prev| prev.max(c)));
                }
            } else if zt.starts_with("iwlwifi") {
                if let Some(c) = read_temp_c(&base) {
                    snap.wifi_temp_c = Some(c);
                }
            } else if zt == "TCPU" || zt == "TCPU_PCI" {
                tcpu_paths.push(base);
            } else if zt == "acpitz" {
                acpitz_paths.push(base);
            }
        }
    }

    // Only touch ACPI EC-backed fallback zones if zero-EC sensors were absent.
    if snap.pkg_temp_c.is_none() {
        for p in &tcpu_paths {
            if let Some(c) = read_temp_c(p) {
                snap.pkg_temp_c = Some(snap.pkg_temp_c.map_or(c, |prev| prev.max(c)));
            }
        }
    }
    if snap.pkg_temp_c.is_none() || snap.skin_temp_c.is_none() {
        let mut acpitz_c: Option<f64> = None;
        for p in &acpitz_paths {
            if let Some(c) = read_temp_c(p) {
                acpitz_c = Some(c);
                break;
            }
        }
        if snap.pkg_temp_c.is_none() {
            snap.pkg_temp_c = acpitz_c;
        }
        if snap.skin_temp_c.is_none() {
            snap.skin_temp_c = acpitz_c;
        }
    }

    snap
}

#[derive(Debug, Clone)]
struct FanTelemetryCacheEntry {
    at: std::time::Instant,
    fan_rpms: Vec<u32>,
    fan_level: Option<String>,
    fan1_level: Option<String>,
    fan2_level: Option<String>,
    dual_fan_available: bool,
    fan_control_enabled: bool,
}

fn fan_telemetry_cache() -> &'static Mutex<Option<FanTelemetryCacheEntry>> {
    static CACHE: OnceLock<Mutex<Option<FanTelemetryCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn invalidate_fan_cache() {
    if let Ok(mut guard) = fan_telemetry_cache().lock() {
        *guard = None;
    }
}

/// Read live CPU package, chassis skin, Wi-Fi temperatures and fan telemetry from sysfs/procfs.
/// EC fan queries are cached briefly (2s) and invalidated on every fan write to avoid EC GPE storms.
pub fn read_thermal_snapshot() -> ThermalSnapshot {
    let mut snap = read_temps_only();

    const FAN_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
    if let Ok(guard) = fan_telemetry_cache().lock()
        && let Some(cached) = guard.as_ref()
        && cached.at.elapsed() < FAN_CACHE_TTL
    {
        snap.fan_rpms = cached.fan_rpms.clone();
        snap.fan_level = cached.fan_level.clone();
        snap.fan1_level = cached.fan1_level.clone();
        snap.fan2_level = cached.fan2_level.clone();
        snap.dual_fan_available = cached.dual_fan_available;
        snap.fan_control_enabled = cached.fan_control_enabled;
        return snap;
    }

    // Fan RPMs from hwmon (prefer thinkpad hwmon; skip acpi_fan before touching its files)
    let mut tp_fans: Vec<(String, u32)> = Vec::new();
    let mut other_fans: Vec<(String, u32)> = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/hwmon") {
        for entry in entries.flatten() {
            let base = entry.path();
            let hw_name = fs::read_to_string(base.join("name"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if hw_name == "acpi_fan" {
                continue;
            }
            if let Ok(files) = fs::read_dir(&base) {
                for f in files.flatten() {
                    let fname = f.file_name();
                    let Some(fn_str) = fname.to_str() else {
                        continue;
                    };
                    if fn_str.starts_with("fan")
                        && fn_str.ends_with("_input")
                        && let Ok(val) = fs::read_to_string(f.path())
                        && let Ok(rpm) = val.trim().parse::<u32>()
                    {
                        if hw_name == "thinkpad" {
                            tp_fans.push((fn_str.to_string(), rpm));
                        } else {
                            other_fans.push((fn_str.to_string(), rpm));
                        }
                    }
                }
            }
        }
    }
    let mut fans = if !tp_fans.is_empty() {
        tp_fans
    } else {
        other_fans
    };
    fans.sort_by(|a, b| a.0.cmp(&b.0));
    snap.fan_rpms = fans
        .into_iter()
        .map(|(_, rpm)| if rpm == 65535 { 0 } else { rpm })
        .collect();

    let dual_base = Path::new("/sys/kernel/lapmode_fan");
    if dual_base.join("fan1").exists() && dual_base.join("fan2").exists() {
        snap.dual_fan_available = true;
        snap.fan_control_enabled = true;
        let raw_f1 = fs::read_to_string(dual_base.join("fan1"))
            .ok()
            .map(|s| s.trim().to_string());
        let raw_f2 = fs::read_to_string(dual_base.join("fan2"))
            .ok()
            .map(|s| s.trim().to_string());
        let (f1, f2) = fan_shadow()
            .lock()
            .map(|mut s| s.resolve(raw_f1.as_deref(), raw_f2.as_deref()))
            .unwrap_or((raw_f1, raw_f2));
        snap.fan1_level = f1;
        snap.fan2_level = f2;
        if let (Some(f1), Some(f2)) = (&snap.fan1_level, &snap.fan2_level) {
            snap.fan_level = Some(if f1 == f2 {
                f1.clone()
            } else {
                format!("{f1}/{f2}")
            });
        }
        if snap.fan_rpms.is_empty() {
            if let Ok(r1) = fs::read_to_string(dual_base.join("fan1_rpm"))
                && let Ok(v1) = r1.trim().parse::<u32>()
            {
                snap.fan_rpms.push(if v1 == 65535 { 0 } else { v1 });
            }
            if let Ok(r2) = fs::read_to_string(dual_base.join("fan2_rpm"))
                && let Ok(v2) = r2.trim().parse::<u32>()
            {
                snap.fan_rpms.push(if v2 == 65535 { 0 } else { v2 });
            }
        }
    } else {
        if let Ok(ibm) = fs::read_to_string("/proc/acpi/ibm/fan") {
            for line in ibm.lines() {
                if let Some(rest) = line.strip_prefix("level:") {
                    let lvl = rest.trim().to_string();
                    snap.fan1_level = Some(lvl.clone());
                    snap.fan2_level = Some(lvl.clone());
                    snap.fan_level = Some(lvl);
                    break;
                }
            }
        }
        snap.fan_control_enabled =
            fs::read_to_string("/sys/module/thinkpad_acpi/parameters/fan_control")
                .map(|s| s.trim().eq_ignore_ascii_case("Y") || s.trim() == "1")
                .unwrap_or(false);
    }

    if let Ok(mut guard) = fan_telemetry_cache().lock() {
        *guard = Some(FanTelemetryCacheEntry {
            at: std::time::Instant::now(),
            fan_rpms: snap.fan_rpms.clone(),
            fan_level: snap.fan_level.clone(),
            fan1_level: snap.fan1_level.clone(),
            fan2_level: snap.fan2_level.clone(),
            dual_fan_available: snap.dual_fan_available,
            fan_control_enabled: snap.fan_control_enabled,
        });
    }

    snap
}

fn validate_fan_level(level: &str) -> Result<String, String> {
    let norm = level.trim().to_ascii_lowercase();
    let valid = norm == "auto" || (norm.len() == 1 && matches!(norm.as_bytes()[0], b'0'..=b'7'));
    if valid {
        Ok(norm)
    } else {
        Err(format!(
            "invalid fan level '{level}' (expected auto or 0..7)"
        ))
    }
}

/// Set ThinkPad EC fan level (`auto` or `0`..`7`). Requires `thinkpad_acpi fan_control=1`.
pub fn set_thinkpad_fan_level(level: &str) -> Result<(), String> {
    let norm = validate_fan_level(level)?;
    let fan_path = Path::new("/proc/acpi/ibm/fan");
    if !fan_path.exists() {
        return Err("fan_not_supported".to_string());
    }
    let ctrl = fs::read_to_string("/sys/module/thinkpad_acpi/parameters/fan_control")
        .map(|s| s.trim().eq_ignore_ascii_case("Y") || s.trim() == "1")
        .unwrap_or(false);
    if !ctrl {
        return Err("fan_control_disabled".to_string());
    }
    let res = fs::write(fan_path, format!("level {norm}\n"))
        .map_err(|e| format!("write /proc/acpi/ibm/fan failed: {e}"));
    if res.is_ok() {
        invalidate_fan_cache();
    }
    res
}

/// Pure per-fan target shadow state for ThinkPad dual-fan ECs whose `0x2F` readback
/// echoes only the last written byte regardless of `0x31` bit 0.
///
/// Automatically resyncs when:
/// - The kernel module already reports distinct `(raw_f1, raw_f2)` values, or
/// - An external writer (BIOS suspend/resume or `thinkpad_acpi`) changes `0x2F` away from
///   `last_written`.
#[derive(Debug, Clone, Default)]
struct FanLevelShadow {
    fan1: Option<String>,
    fan2: Option<String>,
    last_written: Option<String>,
}

impl FanLevelShadow {
    fn record_write(&mut self, fan_idx: u8, level: &str) {
        if self.fan1.is_none() {
            self.fan1 = Some("auto".to_string());
        }
        if self.fan2.is_none() {
            self.fan2 = Some("auto".to_string());
        }
        match fan_idx {
            1 => self.fan1 = Some(level.to_string()),
            2 => self.fan2 = Some(level.to_string()),
            _ => {}
        }
        self.last_written = Some(level.to_string());
    }

    fn resolve(
        &mut self,
        raw_f1: Option<&str>,
        raw_f2: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        let (Some(r1), Some(r2)) = (raw_f1, raw_f2) else {
            return (
                raw_f1.map(str::to_string).or_else(|| self.fan1.clone()),
                raw_f2.map(str::to_string).or_else(|| self.fan2.clone()),
            );
        };
        if r1 != r2 {
            // Kernel module already tracks per-fan state natively.
            self.fan1 = Some(r1.to_string());
            self.fan2 = Some(r2.to_string());
            return (self.fan1.clone(), self.fan2.clone());
        }
        if self.last_written.as_deref() == Some(r1) && self.fan1.is_some() && self.fan2.is_some() {
            // Raw EC readback is echoing our last write; return the latched targets.
            return (self.fan1.clone(), self.fan2.clone());
        }
        // External change (e.g. BIOS resume or thinkpad_acpi reset to auto).
        self.fan1 = Some(r1.to_string());
        self.fan2 = Some(r2.to_string());
        self.last_written = None;
        (self.fan1.clone(), self.fan2.clone())
    }
}

fn fan_shadow() -> &'static Mutex<FanLevelShadow> {
    static SHADOW: OnceLock<Mutex<FanLevelShadow>> = OnceLock::new();
    SHADOW.get_or_init(|| Mutex::new(FanLevelShadow::default()))
}

/// Set Fan 1 and Fan 2 levels independently via `/sys/kernel/lapmode_fan` when loaded,
/// or fall back to single-register `/proc/acpi/ibm/fan` when both levels match.
pub fn set_dual_fan_levels(f1: &str, f2: &str) -> Result<(), String> {
    let n1 = validate_fan_level(f1)?;
    let n2 = validate_fan_level(f2)?;
    let dual_base = Path::new("/sys/kernel/lapmode_fan");
    let p1 = dual_base.join("fan1");
    let p2 = dual_base.join("fan2");
    if p1.exists() && p2.exists() {
        fs::write(&p1, format!("{n1}\n")).map_err(|e| format!("write fan1 failed: {e}"))?;
        if let Ok(mut sh) = fan_shadow().lock() {
            sh.record_write(1, &n1);
        }
        fs::write(&p2, format!("{n2}\n")).map_err(|e| format!("write fan2 failed: {e}"))?;
        if let Ok(mut sh) = fan_shadow().lock() {
            sh.record_write(2, &n2);
        }
        invalidate_fan_cache();
        return Ok(());
    }
    if n1 == n2 {
        return set_thinkpad_fan_level(&n1);
    }
    Err("dual_fan_unavailable".to_string())
}

/// Update only Fan 1 or Fan 2 via `/sys/kernel/lapmode_fan`.
pub fn set_single_fan_level(fan_idx: u8, level: &str) -> Result<(), String> {
    let norm = validate_fan_level(level)?;
    let path = match fan_idx {
        1 => Path::new("/sys/kernel/lapmode_fan/fan1"),
        2 => Path::new("/sys/kernel/lapmode_fan/fan2"),
        _ => return Err("invalid fan index".to_string()),
    };
    if !path.exists() {
        return Err("dual_fan_unavailable".to_string());
    }
    fs::write(path, format!("{norm}\n")).map_err(|e| format!("write fan{fan_idx} failed: {e}"))?;
    if let Ok(mut sh) = fan_shadow().lock() {
        sh.record_write(fan_idx, &norm);
    }
    invalidate_fan_cache();
    Ok(())
}

/// Switch GNOME / `tuned-ppd` active power profile via UPower PowerProfiles D-Bus API.
pub fn set_ppd_profile(profile: PowerProfile) -> Result<(), String> {
    let status = std::process::Command::new("busctl")
        .args([
            "--timeout=5",
            "set-property",
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
            "ActiveProfile",
            "s",
            profile.as_str(),
        ])
        .status()
        .map_err(|e| format!("busctl failed: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("busctl exited with {status}"))
    }
}

#[derive(Debug, Clone, PartialEq)]
enum JsonVal {
    Null,
    Bool(bool),
    Number,
    Str(String),
    Array(Vec<JsonVal>),
    Object(Vec<(String, JsonVal)>),
}

struct JsonCursor<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            src: raw,
            bytes: raw.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_root(raw: &str) -> Option<JsonVal> {
        let mut cur = JsonCursor::new(raw);
        let val = cur.parse_value(0)?;
        cur.skip_ws();
        if cur.pos != cur.bytes.len() {
            return None;
        }
        Some(val)
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonVal> {
        if depth > 32 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => self.parse_string().map(JsonVal::Str),
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b't' => self.consume_lit(b"true").then_some(JsonVal::Bool(true)),
            b'f' => self.consume_lit(b"false").then_some(JsonVal::Bool(false)),
            b'n' => self.consume_lit(b"null").then_some(JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_number().then_some(JsonVal::Number),
            _ => None,
        }
    }

    fn consume_lit(&mut self, lit: &[u8]) -> bool {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_number(&mut self) -> bool {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        self.pos > start
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let s = std::str::from_utf8(slice).ok()?;
        let v = u16::from_str_radix(s, 16).ok()?;
        self.pos += 4;
        Some(v)
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let b = *self.bytes.get(self.pos)?;
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b < 0x20 {
                return None;
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return None;
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(cp)?);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return None;
                        } else {
                            out.push(char::from_u32(code as u32)?);
                        }
                    }
                    _ => return None,
                }
            } else {
                let ch = self.src[self.pos..].chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonVal> {
        if self.peek() != Some(b'[') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonVal::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonVal> {
        if self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonVal::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonVal::Object(entries));
                }
                _ => return None,
            }
        }
    }
}

fn json_obj_get<'a>(entries: &'a [(String, JsonVal)], key: &str) -> Option<&'a JsonVal> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn extract_dbus_string_variant(val: &JsonVal) -> Option<&str> {
    let JsonVal::Object(entries) = val else {
        return None;
    };
    let JsonVal::Str(ty) = json_obj_get(entries, "type")? else {
        return None;
    };
    if ty != "s" {
        return None;
    }
    let JsonVal::Str(data) = json_obj_get(entries, "data")? else {
        return None;
    };
    Some(data.as_str())
}

/// Parse `busctl --json=short get-property ... ActiveProfileHolds` JSON output.
/// Returns `None` on malformed or incomplete hold objects so callers fail closed.
pub fn parse_ppd_holds_json(raw: &str) -> Option<Vec<PpdHold>> {
    if raw.len() > 64 * 1024 {
        return None;
    }
    let JsonVal::Object(root) = JsonCursor::parse_root(raw)? else {
        return None;
    };
    let JsonVal::Str(root_type) = json_obj_get(&root, "type")? else {
        return None;
    };
    if root_type != "aa{sv}" {
        return None;
    }
    let JsonVal::Array(items) = json_obj_get(&root, "data")? else {
        return None;
    };
    let mut holds = Vec::with_capacity(items.len());
    for item in items {
        let JsonVal::Object(entries) = item else {
            return None;
        };
        let app_id = json_obj_get(entries, "ApplicationId")
            .and_then(extract_dbus_string_variant)
            .filter(|s| !s.is_empty())?
            .to_string();
        let profile = json_obj_get(entries, "Profile")
            .and_then(extract_dbus_string_variant)
            .filter(|s| !s.is_empty())?
            .to_string();
        let reason = json_obj_get(entries, "Reason")
            .and_then(extract_dbus_string_variant)
            .unwrap_or("")
            .to_string();
        holds.push(PpdHold {
            app_id,
            profile,
            reason,
        });
    }
    Some(holds)
}

/// Query active PPD profile holds from `tuned-ppd` / `power-profiles-daemon` via `busctl`.
pub fn read_ppd_holds() -> Option<Vec<PpdHold>> {
    let output = std::process::Command::new("busctl")
        .args([
            "--timeout=3",
            "--json=short",
            "get-property",
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
            "ActiveProfileHolds",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?;
    parse_ppd_holds_json(stdout)
}

/// Returns true when mains/AC power is connected (or on a desktop with no battery).
pub fn is_on_ac_power() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    let mut mains_paths: Vec<PathBuf> = Vec::new();
    let mut saw_battery = false;
    let mut bat_non_discharging = false;
    let mut bat_known_status = false;
    for entry in entries.flatten() {
        let base = entry.path();
        let kind = fs::read_to_string(base.join("type"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if kind.eq_ignore_ascii_case("Battery") {
            saw_battery = true;
            let st = fs::read_to_string(base.join("status"))
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if st == "discharging" {
                bat_known_status = true;
            } else if matches!(st.as_str(), "charging" | "full" | "not charging") {
                bat_known_status = true;
                bat_non_discharging = true;
            }
        } else if kind.eq_ignore_ascii_case("Mains") {
            mains_paths.push(base);
        }
    }
    // Prefer kernel-cached Battery status (0 EC GPE interrupts) over Mains/online (+2 EC GPE).
    if saw_battery && bat_known_status {
        return bat_non_discharging;
    }
    for base in mains_paths {
        if fs::read_to_string(base.join("online"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
        {
            return true;
        }
    }
    !saw_battery
}

/// Read primary laptop battery telemetry from `/sys/class/power_supply/BAT*`.
/// Supports both energy-reporting batteries (`energy_now`/`power_now`) and
/// charge-reporting batteries (`charge_now`/`current_now` + `voltage_now`).
pub fn read_battery_sample() -> BatterySample {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return BatterySample::default();
    };
    let mut bat_dirs: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("BAT")))
        .map(|e| e.path())
        .collect();
    bat_dirs.sort();

    let Some(dir) = bat_dirs.into_iter().next() else {
        return BatterySample::default();
    };

    let read_u64 = |name: &str| -> Option<u64> {
        fs::read_to_string(dir.join(name))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
    };

    let status = fs::read_to_string(dir.join("status"))
        .ok()
        .map(|s| BatteryStatus::parse(&s));
    let capacity_pct = read_u64("capacity").unwrap_or(0).min(100) as u8;
    let voltage_uv = read_u64("voltage_now").unwrap_or(0);

    let energy_now_uwh = read_u64("energy_now").unwrap_or_else(|| {
        let charge_uah = read_u64("charge_now").unwrap_or(0);
        (charge_uah as u128 * voltage_uv as u128 / 1_000_000) as u64
    });
    let energy_full_uwh = read_u64("energy_full").unwrap_or_else(|| {
        let charge_uah = read_u64("charge_full").unwrap_or(0);
        (charge_uah as u128 * voltage_uv as u128 / 1_000_000) as u64
    });
    let power_now_uw = read_u64("power_now").unwrap_or_else(|| {
        let current_ua = read_u64("current_now").unwrap_or(0);
        (current_ua as u128 * voltage_uv as u128 / 1_000_000) as u64
    });

    BatterySample {
        present: true,
        status,
        capacity_pct,
        energy_now_uwh,
        energy_full_uwh,
        power_now_uw,
    }
}

const MIN_PLAUSIBLE_CHARGER_MW: u64 = 1_000;
const MAX_PLAUSIBLE_CHARGER_MW: u64 = 300_000;

/// Parse a sysfs integer attribute with an optional case-insensitive trailing unit (e.g. `mV`, `mA`, `mW`).
pub fn parse_sysfs_milli_value(raw: &str, unit: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let num_part = if !unit.is_empty() && trimmed.len() >= unit.len() {
        let split_at = trimmed.len() - unit.len();
        if trimmed.is_char_boundary(split_at) && trimmed[split_at..].eq_ignore_ascii_case(unit) {
            trimmed[..split_at].trim()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    num_part.parse::<u64>().ok()
}

/// Compute negotiated/live USB charger power in milliwatts from `power_supply` microvolt/microamp/microwatt fields.
pub fn parse_usb_psy_power_mw(
    online: bool,
    voltage_now_uv: Option<u64>,
    current_now_ua: Option<u64>,
    power_now_uw: Option<u64>,
) -> Option<u64> {
    if !online {
        return None;
    }
    let mw = match (voltage_now_uv, current_now_ua) {
        (Some(v_uv), Some(i_ua)) if v_uv > 0 && i_ua > 0 => {
            ((v_uv as u128 * i_ua as u128) / 1_000_000_000) as u64
        }
        _ => match power_now_uw {
            Some(p_uw) if p_uw > 0 => p_uw / 1_000,
            _ => return None,
        },
    };
    (MIN_PLAUSIBLE_CHARGER_MW..=MAX_PLAUSIBLE_CHARGER_MW)
        .contains(&mw)
        .then_some(mw)
}

/// Compute a single USB PD Source Capability PDO's power in milliwatts.
pub fn parse_pdo_power_mw(
    voltage_mv: Option<u64>,
    max_current_ma: Option<u64>,
    max_power_mw: Option<u64>,
) -> Option<u64> {
    if let Some(p_mw) = max_power_mw
        && (MIN_PLAUSIBLE_CHARGER_MW..=MAX_PLAUSIBLE_CHARGER_MW).contains(&p_mw)
    {
        return Some(p_mw);
    }
    let (Some(v_mv), Some(i_ma)) = (voltage_mv, max_current_ma) else {
        return None;
    };
    if v_mv == 0 || i_ma == 0 {
        return None;
    }
    let mw = ((v_mv as u128 * i_ma as u128) / 1_000) as u64;
    (MIN_PLAUSIBLE_CHARGER_MW..=MAX_PLAUSIBLE_CHARGER_MW)
        .contains(&mw)
        .then_some(mw)
}

fn read_sysfs_milli(path: &Path, unit: &str) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    parse_sysfs_milli_value(&raw, unit)
}

fn collect_partner_source_caps_dirs(partner_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let link_caps = partner_dir.join("usb_power_delivery/source-capabilities");
    if link_caps.is_dir() {
        dirs.push(link_caps);
        return dirs;
    }

    let Ok(entries) = fs::read_dir(partner_dir) else {
        return dirs;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str
            .strip_prefix("pd")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let caps_dir = entry.path().join("source-capabilities");
        if caps_dir.is_dir() {
            dirs.push(caps_dir);
        }
    }
    dirs.sort();
    dirs
}

fn is_typec_port_sink(port_dir: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(port_dir.join("power_role")) else {
        return true;
    };
    raw.contains("[sink]")
}

/// Map USB Type-C `power_operation_mode` values (at 5V) to milliwatts.
pub fn parse_typec_power_operation_mode_mw(raw: &str) -> Option<u64> {
    match raw.trim() {
        "1.5A" => Some(7_500),
        "3.0A" => Some(15_000),
        _ => None,
    }
}

fn read_typec_partner_charger_max_mw(typec_dir: &Path) -> Option<u64> {
    let mut best_mw: Option<u64> = None;
    let Ok(entries) = fs::read_dir(typec_dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(port_name) = name_str.strip_suffix("-partner") else {
            continue;
        };
        let port_dir = typec_dir.join(port_name);
        if !is_typec_port_sink(&port_dir) {
            continue;
        }
        let mut partner_best_mw: Option<u64> = None;
        for caps_dir in collect_partner_source_caps_dirs(&entry.path()) {
            let Ok(pdos) = fs::read_dir(&caps_dir) else {
                continue;
            };
            for pdo in pdos.flatten() {
                let pbase = pdo.path();
                if !pbase.is_dir() {
                    continue;
                }
                let max_power_mw = read_sysfs_milli(&pbase.join("maximum_power"), "mW");
                let voltage_mv = read_sysfs_milli(&pbase.join("voltage"), "mV")
                    .or_else(|| read_sysfs_milli(&pbase.join("maximum_voltage"), "mV"));
                let max_current_ma = read_sysfs_milli(&pbase.join("maximum_current"), "mA");
                if let Some(mw) = parse_pdo_power_mw(voltage_mv, max_current_ma, max_power_mw) {
                    partner_best_mw = Some(partner_best_mw.map_or(mw, |prev| prev.max(mw)));
                }
            }
        }
        if partner_best_mw.is_none()
            && let Ok(mode) = fs::read_to_string(port_dir.join("power_operation_mode"))
        {
            partner_best_mw = parse_typec_power_operation_mode_mw(&mode);
        }
        if let Some(mw) = partner_best_mw {
            best_mw = Some(best_mw.map_or(mw, |prev| prev.max(mw)));
        }
    }
    best_mw
}

/// Read the connected charger's rated or negotiated wattage in milliwatts without polling the EC.
pub fn read_charger_max_mw(on_ac: bool) -> Option<u64> {
    let mut best_mw: Option<u64> = None;

    // Source 1: Online USB power_supply entries (zero EC GPEs; kernel-cached UCSI/PD contract).
    if let Ok(entries) = fs::read_dir("/sys/class/power_supply") {
        for entry in entries.flatten() {
            let base = entry.path();
            let kind = fs::read_to_string(base.join("type"))
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if !kind.starts_with("usb") {
                continue;
            }
            let online = fs::read_to_string(base.join("online"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            if !online {
                continue;
            }
            let v_uv = read_sysfs_milli(&base.join("voltage_now"), "");
            let i_ua = read_sysfs_milli(&base.join("current_now"), "");
            let p_uw = read_sysfs_milli(&base.join("power_now"), "");
            let mw = parse_usb_psy_power_mw(online, v_uv, i_ua, p_uw).or_else(|| {
                let v_max_uv = read_sysfs_milli(&base.join("voltage_max"), "");
                let i_max_ua = read_sysfs_milli(&base.join("current_max"), "");
                parse_usb_psy_power_mw(online, v_max_uv, i_max_ua, None)
            });
            if let Some(mw) = mw {
                best_mw = Some(best_mw.map_or(mw, |prev| prev.max(mw)));
            }
        }
    }
    if best_mw.is_some() {
        return best_mw;
    }

    // Source 2: USB PD partner source-capabilities PDOs and sink power_operation_mode under /sys/class/typec.
    if let Some(mw) = read_typec_partner_charger_max_mw(Path::new("/sys/class/typec")) {
        return Some(mw);
    }

    // Source 3: Intel DPTF platform power driver adapter_rating_mw (only when on AC so stale values are ignored).
    if on_ac {
        for drv_dir in [
            "/sys/bus/acpi/drivers/dptf_power",
            "/sys/bus/platform/drivers/dptf_power",
        ] {
            let Ok(entries) = fs::read_dir(drv_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let rating_path = entry.path().join("adapter_rating_mw");
                if let Some(mw) = read_sysfs_milli(&rating_path, "mW")
                    && (MIN_PLAUSIBLE_CHARGER_MW..=MAX_PLAUSIBLE_CHARGER_MW).contains(&mw)
                {
                    best_mw = Some(best_mw.map_or(mw, |prev| prev.max(mw)));
                }
            }
        }
    }

    best_mw
}

/// Read Intel/AMD RAPL energy counters from `/sys/class/powercap/intel-rapl:0*`.
pub fn read_rapl_sample() -> RaplSample {
    let mut sample = RaplSample::default();
    let root = Path::new("/sys/class/powercap/intel-rapl:0");
    if !root.exists() {
        return sample;
    }

    let read_u64 = |p: &Path| -> Option<u64> {
        fs::read_to_string(p)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
    };

    sample.package_uj = read_u64(&root.join("energy_uj"));
    sample.package_max_uj = read_u64(&root.join("max_energy_range_uj"));

    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(name) = fs::read_to_string(path.join("name")) else {
                continue;
            };
            let energy = read_u64(&path.join("energy_uj"));
            let max_r = read_u64(&path.join("max_energy_range_uj"));
            match name.trim() {
                "core" => {
                    sample.core_uj = energy;
                    sample.core_max_uj = max_r;
                }
                "uncore" => {
                    sample.uncore_uj = energy;
                    sample.uncore_max_uj = max_r;
                }
                "dram" => {
                    sample.dram_uj = energy;
                    sample.dram_max_uj = max_r;
                }
                _ => {}
            }
        }
    }

    sample
}

/// Read per-CPU cumulative `(total_ticks, idle_ticks)` from `/proc/stat` for real C0 busy%.
pub fn read_per_cpu_stat() -> HashMap<usize, (u64, u64)> {
    let mut out = HashMap::new();
    let Ok(raw) = fs::read_to_string("/proc/stat") else {
        return out;
    };
    for line in raw.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(id_str) = parts.next() else {
            continue;
        };
        let Ok(cpu_id) = id_str.parse::<usize>() else {
            continue;
        };
        let mut total = 0u64;
        let mut idle = 0u64;
        for (idx, tok) in parts.enumerate() {
            let v = tok.parse::<u64>().unwrap_or(0);
            total = total.saturating_add(v);
            if idx == 3 || idx == 4 {
                idle = idle.saturating_add(v);
            }
        }
        out.insert(cpu_id, (total, idle));
    }
    out
}

/// Returns true if an integrated/discrete GPU is actively clocking frames (not in RC6 sleep).
/// Supports Intel `xe`, Intel `i915`, and AMD `amdgpu` sysfs paths.
pub fn is_gpu_active() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("card") || name_str.contains('-') {
            continue;
        }
        let base = entry.path();
        // Intel xe (Core Ultra / Panther Lake / Lunar Lake / Meteor Lake)
        if let Ok(s) = fs::read_to_string(base.join("device/tile0/gt0/freq0/act_freq"))
            && s.trim().parse::<u64>().unwrap_or(0) > 0
        {
            return true;
        }
        // Intel i915
        if let Ok(s) = fs::read_to_string(base.join("gt/gt0/rps_act_freq_mhz"))
            && s.trim().parse::<u64>().unwrap_or(0) > 0
        {
            return true;
        }
        // AMD amdgpu
        if let Ok(s) = fs::read_to_string(base.join("device/gpu_busy_percent"))
            && s.trim().parse::<u64>().unwrap_or(0) > 5
        {
            return true;
        }
    }
    false
}

/// Returns true if any ALSA playback PCM substream is currently `RUNNING`.
pub fn is_audio_playing() -> bool {
    let Ok(cards) = fs::read_dir("/proc/asound") else {
        return false;
    };
    for card in cards.flatten() {
        let cname = card.file_name();
        if !cname.to_str().is_some_and(|s| s.starts_with("card")) {
            continue;
        }
        let Ok(pcms) = fs::read_dir(card.path()) else {
            continue;
        };
        for pcm in pcms.flatten() {
            let pname = pcm.file_name();
            let Some(pstr) = pname.to_str() else {
                continue;
            };
            // Only playback streams (`pcm*p`), not capture (`pcm*c`)
            if !pstr.starts_with("pcm") || !pstr.ends_with('p') {
                continue;
            }
            if let Ok(status) = fs::read_to_string(pcm.path().join("sub0/status"))
                && status.contains("RUNNING")
            {
                return true;
            }
        }
    }
    false
}

/// Scan `/dev/pts/<minor>` devices and return `(minor, atime_secs)` pairs.
pub fn scan_pty_atimes(allowed_minors: Option<&HashSet<u32>>) -> Vec<(u32, i64)> {
    let Ok(entries) = fs::read_dir("/dev/pts") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(minor) = name_str.parse::<u32>() else {
            continue;
        };
        if allowed_minors.is_some_and(|allowed| !allowed.contains(&minor)) {
            continue;
        }
        let Ok(meta) = fs::metadata(entry.path()) else {
            continue;
        };
        out.push((minor, meta.atime()));
    }
    out
}

/// Resolve active terminal PTY minors using recent keyboard input (`atime`) with sticky
/// retention of `previous` while a terminal window stays focused.
pub fn resolve_active_pty_minors(
    previous: &HashSet<u32>,
    eligible: &HashSet<u32>,
) -> HashSet<u32> {
    let Ok(now_dur) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return previous.intersection(eligible).copied().collect();
    };
    let now_sec = now_dur.as_secs() as i64;
    let atimes = scan_pty_atimes(Some(eligible));
    crate::policy::select_active_pty_minors(
        &atimes,
        now_sec,
        crate::policy::ACTIVE_PTY_RECENT_SECS,
        previous,
        eligible,
    )
}

/// Cheap check for terminal changes: stats `/dev/pts` and reads one `stat` file per active PTY.
pub fn terminal_changed(watch: &crate::policy::TerminalWatch) -> bool {
    let now_sec = i64::try_from(unix_now_secs()).unwrap_or(i64::MAX);
    watch.changed(&scan_pty_atimes(None), now_sec, |pid| {
        let stat = parse_proc_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
        Some((stat.tty_nr, stat.tpgid))
    })
}

/// Return `/dev/pts/<minor>` numbers that received keyboard input (`atime`) within `max_age_secs`.
/// Only returns the most recently typed-in PTY (plus any tied within 2 seconds) so background tabs
/// that only emit output (`mtime`) are excluded.
#[allow(dead_code)]
pub fn scan_recently_typed_ptys(
    max_age_secs: u64,
    allowed_minors: Option<&HashSet<u32>>,
) -> HashSet<u32> {
    let Ok(now_dur) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return HashSet::new();
    };
    let now_sec = now_dur.as_secs() as i64;
    let atimes = scan_pty_atimes(allowed_minors);
    let eligible: HashSet<u32> = atimes.iter().map(|&(m, _)| m).collect();
    let empty = HashSet::new();
    crate::policy::select_active_pty_minors(&atimes, now_sec, max_age_secs, &empty, &eligible)
}
/// ticks only read `/proc/<pid>/stat` and skip `readlink(exe)` + `read(cgroup)`.
#[derive(Debug, Default)]
pub struct ProcScanCache {
    entries: HashMap<i32, ProcessSnapshot>,
}

impl ProcScanCache {
    pub fn scan(&mut self, full_refresh: bool) -> Vec<ProcessSnapshot> {
        self.scan_with_recent_floor(full_refresh, None)
    }

    pub fn scan_with_recent_floor(
        &mut self,
        full_refresh: bool,
        recent_starttime_floor: Option<u64>,
    ) -> Vec<ProcessSnapshot> {
        let mut out = Vec::with_capacity(self.entries.len().max(512));
        let Ok(entries) = fs::read_dir("/proc") else {
            return out;
        };

        let mut next_cache: HashMap<i32, ProcessSnapshot> =
            HashMap::with_capacity(self.entries.len().max(512));

        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = name_str.parse::<i32>() else {
                continue;
            };
            let Ok(stat_raw) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(parsed) = parse_proc_stat(&stat_raw) else {
                continue;
            };
            let is_kthread = (parsed.flags & PF_KTHREAD) != 0;
            let force_fresh_meta = full_refresh
                || recent_starttime_floor.is_some_and(|floor| parsed.starttime >= floor);

            let snap = if !force_fresh_meta
                && let Some(prev) = self.entries.get(&pid)
                && prev.starttime == parsed.starttime
                && prev.comm == parsed.comm
                && prev.ppid == parsed.ppid
            {
                let mut reused = prev.clone();
                reused.pgrp = parsed.pgrp;
                reused.tty_nr = parsed.tty_nr;
                reused.tpgid = parsed.tpgid;
                reused.num_threads = parsed.num_threads;
                reused.cpu_ticks = parsed.cpu_ticks;
                reused
            } else {
                let (exe_name, cgroup) = if is_kthread {
                    (None, String::new())
                } else {
                    let exe = fs::read_link(format!("/proc/{pid}/exe"))
                        .ok()
                        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                        .map(|s| s.strip_suffix(" (deleted)").unwrap_or(&s).to_string());
                    let cg = fs::read_to_string(format!("/proc/{pid}/cgroup"))
                        .ok()
                        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
                        .unwrap_or_default();
                    (exe, cg)
                };

                ProcessSnapshot {
                    pid,
                    ppid: parsed.ppid,
                    pgrp: parsed.pgrp,
                    tty_nr: parsed.tty_nr,
                    tpgid: parsed.tpgid,
                    starttime: parsed.starttime,
                    num_threads: parsed.num_threads,
                    cpu_ticks: parsed.cpu_ticks,
                    comm: parsed.comm,
                    exe_name,
                    cgroup,
                    is_kernel_thread: is_kthread,
                }
            };

            next_cache.insert(pid, snap.clone());
            out.push(snap);
        }

        self.entries = next_cache;
        out
    }
}

pub fn scan_processes() -> Vec<ProcessSnapshot> {
    let mut cache = ProcScanCache::default();
    cache.scan(true)
}

/// Parses `/sys/kernel/debug/dri/<N>/clients` rows and returns the set of client TGIDs.
///
/// Each kernel `drm_clients_info` line prints:
/// `<command> <tgid> <dev> <master> <auth> <uid> <magic> [name]`
/// Because `<command>` can contain spaces (e.g. `RDD Process`), this locates the 6-token
/// tuple `(tgid: i32 > 0, dev: u32, master: y|n, auth: y|n, uid: u32, magic: u32)`
/// rather than indexing from the start of the line.
pub fn parse_drm_debugfs_clients(raw: &str) -> HashSet<i32> {
    let mut pids = HashSet::new();
    for line in raw.lines() {
        let tokens: Vec<&str> = line.split_ascii_whitespace().collect();
        if tokens.len() < 7 {
            continue;
        }
        for i in 2..tokens.len().saturating_sub(3) {
            if let Ok(tgid) = tokens[i - 2].parse::<i32>()
                && tgid > 0
                && tokens[i - 1].parse::<u32>().is_ok()
                && matches!(tokens[i], "y" | "n")
                && matches!(tokens[i + 1], "y" | "n")
                && tokens[i + 2].parse::<u32>().is_ok()
                && tokens[i + 3].parse::<u32>().is_ok()
            {
                pids.insert(tgid);
                break;
            }
        }
    }
    pids
}

/// Reads active DRM client TGIDs from `/sys/kernel/debug/dri/*/clients` in O(1).
/// Returns `None` when debugfs is unreadable (non-root CLI or Secure Boot lockdown).
pub fn scan_drm_client_pids_debugfs() -> Option<HashSet<i32>> {
    let entries = fs::read_dir("/sys/kernel/debug/dri").ok()?;
    let mut read_any = false;
    let mut out = HashSet::new();
    for entry in entries.flatten() {
        let clients_path = entry.path().join("clients");
        if let Ok(raw) = fs::read_to_string(&clients_path) {
            read_any = true;
            out.extend(parse_drm_debugfs_clients(&raw));
        }
    }
    read_any.then_some(out)
}

/// Fallback DRM client scan via `/proc/<pid>/fd` for non-container `user.slice` processes.
pub fn scan_drm_client_pids_procfs(procs: &[ProcessSnapshot]) -> HashSet<i32> {
    let mut out = HashSet::new();
    for p in procs {
        if p.is_kernel_thread
            || !p.cgroup.contains("/user.slice/")
            || crate::policy::is_container_cgroup(&p.cgroup)
        {
            continue;
        }
        let Ok(fds) = fs::read_dir(format!("/proc/{}/fd", p.pid)) else {
            continue;
        };
        for fd in fds.flatten() {
            let name = fd.file_name();
            if matches!(name.to_str(), Some("0" | "1" | "2")) {
                continue;
            }
            if let Ok(target) = fs::read_link(fd.path())
                && target.to_str().is_some_and(|s| s.starts_with("/dev/dri/"))
            {
                out.insert(p.pid);
                break;
            }
        }
    }
    out
}

/// Scans active DRM client TGIDs using debugfs when available, falling back to procfs.
pub fn scan_drm_client_pids(procs: &[ProcessSnapshot]) -> HashSet<i32> {
    scan_drm_client_pids_debugfs().unwrap_or_else(|| scan_drm_client_pids_procfs(procs))
}

pub fn list_process_threads(pid: i32) -> Vec<ThreadStat> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return out;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(tid) = name_str.parse::<i32>() else {
            continue;
        };
        if let Ok(stat_raw) = fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat"))
            && let Some(parsed) = parse_proc_stat(&stat_raw)
        {
            out.push(ThreadStat {
                key: ThreadKey {
                    tid,
                    starttime: parsed.starttime,
                },
                nice: parsed.nice,
            });
        }
    }
    out
}

pub fn peer_owns_pid(peer_uid: u32, pid: i32) -> bool {
    if peer_uid == 0 {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    fs::metadata(format!("/proc/{pid}"))
        .map(|m| m.uid() == peer_uid)
        .unwrap_or(false)
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedStat {
    comm: String,
    ppid: i32,
    pgrp: i32,
    tty_nr: i32,
    tpgid: i32,
    flags: u64,
    cpu_ticks: u64,
    nice: i32,
    num_threads: u32,
    starttime: u64,
}

fn parse_proc_stat(raw: &str) -> Option<ParsedStat> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = raw[open + 1..close].to_string();
    let rest = raw.get(close + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() <= 19 {
        return None;
    }
    let ppid = fields[1].parse::<i32>().ok()?;
    let pgrp = fields[2].parse::<i32>().ok()?;
    let tty_nr = fields[4].parse::<i32>().ok()?;
    let tpgid = fields[5].parse::<i32>().ok()?;
    let flags = fields[6].parse::<u64>().ok()?;
    let utime = fields[11].parse::<u64>().unwrap_or(0);
    let stime = fields[12].parse::<u64>().unwrap_or(0);
    let nice = fields[16].parse::<i32>().ok()?;
    let num_threads = fields[17].parse::<u32>().ok()?;
    let starttime = fields[19].parse::<u64>().ok()?;
    Some(ParsedStat {
        comm,
        ppid,
        pgrp,
        tty_nr,
        tpgid,
        flags,
        cpu_ticks: utime.saturating_add(stime),
        nice,
        num_threads,
        starttime,
    })
}

pub fn get_thread_sched_attr(tid: i32) -> Option<SchedAttr> {
    let mut attr = SchedAttr::default();
    let rc = unsafe {
        libc::syscall(
            libc::SYS_sched_getattr,
            tid as libc::pid_t,
            &mut attr as *mut SchedAttr,
            mem::size_of::<SchedAttr>() as u32,
            0u32,
        )
    };
    if rc == 0 { Some(attr) } else { None }
}

pub fn is_normal_policy(policy: u32) -> bool {
    matches!(policy, SCHED_OTHER | SCHED_BATCH | SCHED_IDLE)
}

pub fn get_thread_affinity(tid: i32, all_cpus: &[usize]) -> Option<Vec<usize>> {
    unsafe {
        let mut set: libc::cpu_set_t = mem::zeroed();
        if libc::sched_getaffinity(tid, mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        let mut cpus = Vec::new();
        for &c in all_cpus {
            if libc::CPU_ISSET(c, &set) {
                cpus.push(c);
            }
        }
        Some(cpus)
    }
}

pub fn apply_thread_target(
    tid: i32,
    current_nice: i32,
    target: &ThreadTarget,
    topo: &CpuTopology,
) -> bool {
    let Some(cur_attr) = get_thread_sched_attr(tid) else {
        return false;
    };
    if !is_normal_policy(cur_attr.sched_policy) {
        return false;
    }

    let mut changed = false;

    let desired_cpus = topo.cpus_for_pool(target.cpu_pool);
    unsafe {
        let mut cur_set: libc::cpu_set_t = mem::zeroed();
        let mut desired_set: libc::cpu_set_t = mem::zeroed();
        libc::CPU_ZERO(&mut desired_set);
        for &cpu in desired_cpus {
            libc::CPU_SET(cpu, &mut desired_set);
        }
        let need_affinity =
            if libc::sched_getaffinity(tid, mem::size_of::<libc::cpu_set_t>(), &mut cur_set) == 0 {
                !libc::CPU_EQUAL(&cur_set, &desired_set)
            } else {
                false
            };
        if need_affinity
            && libc::sched_setaffinity(tid, mem::size_of::<libc::cpu_set_t>(), &desired_set) == 0
        {
            changed = true;
        }
    }

    if cur_attr.sched_util_min != target.uclamp_min || cur_attr.sched_util_max != target.uclamp_max
    {
        let mut new_attr = SchedAttr {
            size: mem::size_of::<SchedAttr>() as u32,
            sched_flags: SCHED_FLAG_KEEP_ALL
                | SCHED_FLAG_UTIL_CLAMP_MIN
                | SCHED_FLAG_UTIL_CLAMP_MAX,
            sched_util_min: target.uclamp_min,
            sched_util_max: target.uclamp_max,
            ..Default::default()
        };
        let rc = unsafe {
            libc::syscall(
                libc::SYS_sched_setattr,
                tid as libc::pid_t,
                &mut new_attr as *mut SchedAttr,
                0u32,
            )
        };
        if rc == 0 {
            changed = true;
        }
    }

    if let Some(desired_nice) = target.nice
        && current_nice != desired_nice
    {
        let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, desired_nice) };
        if rc == 0 {
            changed = true;
        }
    }

    changed
}

pub fn bind_control_socket() -> Result<UnixListener, String> {
    fs::create_dir_all(SOCKET_DIR).map_err(|e| format!("create {SOCKET_DIR}: {e}"))?;
    let _ = fs::set_permissions(SOCKET_DIR, fs::Permissions::from_mode(0o755));
    let _ = fs::remove_file(SOCKET_PATH);
    let listener =
        UnixListener::bind(SOCKET_PATH).map_err(|e| format!("bind {SOCKET_PATH}: {e}"))?;
    fs::set_permissions(SOCKET_PATH, fs::Permissions::from_mode(0o666))
        .map_err(|e| format!("chmod {SOCKET_PATH}: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("nonblocking socket: {e}"))?;
    Ok(listener)
}

pub fn get_peer_cred(stream: &UnixStream) -> Option<PeerCred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 {
        Some(PeerCred {
            pid: cred.pid,
            uid: cred.uid,
        })
    } else {
        None
    }
}

pub fn send_control_command(cmd: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(SOCKET_PATH).map_err(|e| {
        format!("cannot connect to {SOCKET_PATH} (is lapmode.service running?): {e}")
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| format!("write error: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read error: {e}"))?;
    Ok(line.trim().to_string())
}

pub fn send_control_command_multiline(cmd: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(SOCKET_PATH).map_err(|e| {
        format!("cannot connect to {SOCKET_PATH} (is lapmode.service running?): {e}")
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| format!("write error: {e}"))?;
    let mut buf = String::new();
    stream
        .read_to_string(&mut buf)
        .map_err(|e| format!("read error: {e}"))?;
    Ok(buf)
}

/// Parse `/proc/bus/input/devices` and return `/dev/input/event<N>` paths for genuine
/// human input devices (keyboards with typing keys, mice, touchpads, TrackPoints, touchscreens),
/// excluding power/sleep/lid buttons, audio jacks, HDMI plugs, PC speakers, and sensors.
pub fn parse_human_input_event_devices(raw: &str) -> Vec<String> {
    // KEY_ENTER (28) and KEY_A (30) sit in the lowest 32-bit/64-bit word of `B: KEY=`.
    const TYPING_KEY_MASK: u64 = (1u64 << 28) | (1u64 << 30);

    let mut out = Vec::new();
    for stanza in raw.split("\n\n") {
        let mut event_name: Option<&str> = None;
        let mut has_mouse = false;
        let mut has_gamepad = false;
        let mut has_kbd = false;
        let mut has_typing_keys = false;

        for line in stanza.lines() {
            if let Some(rest) = line.strip_prefix("H: Handlers=") {
                for tok in rest.split_whitespace() {
                    if tok.starts_with("event")
                        && tok.len() > 5
                        && tok[5..].chars().all(|c| c.is_ascii_digit())
                    {
                        event_name = Some(tok);
                    } else if tok.starts_with("mouse") {
                        has_mouse = true;
                    } else if tok.starts_with("js")
                        && tok.len() > 2
                        && tok[2..].chars().all(|c| c.is_ascii_digit())
                    {
                        has_gamepad = true;
                    } else if tok == "kbd" {
                        has_kbd = true;
                    }
                }
            } else if let Some(rest) = line.strip_prefix("B: KEY=")
                && let Some(last_word) = rest.split_whitespace().last()
                && let Ok(bits) = u64::from_str_radix(last_word, 16)
                && (bits & TYPING_KEY_MASK) != 0
            {
                has_typing_keys = true;
            }
        }

        if let Some(ev) = event_name
            && (has_mouse || has_gamepad || (has_kbd && has_typing_keys))
        {
            out.push(format!("/dev/input/{ev}"));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Parse `/proc/bus/input/devices` and return `/dev/input/event<N>` paths for laptop lid
/// switches (`EV_SW` + `SW_LID`), excluding audio jacks, rfkill switches, and other `EV_SW`
/// devices. Used to wake from quiet idle (`p-sleep`) in <1 ms on lid open (`SW_LID == 0`)
/// without waking on lid close (`SW_LID == 1`).
pub fn parse_lid_switch_event_devices(raw: &str) -> Vec<String> {
    const EV_SW_BIT: u64 = 1u64 << 5;
    const SW_LID_BIT: u64 = 1u64 << 0;

    let mut out = Vec::new();
    for stanza in raw.split("\n\n") {
        let mut event_name: Option<&str> = None;
        let mut has_ev_sw = false;
        let mut has_sw_lid = false;

        for line in stanza.lines() {
            if let Some(rest) = line.strip_prefix("H: Handlers=") {
                for tok in rest.split_whitespace() {
                    if tok.starts_with("event")
                        && tok.len() > 5
                        && tok[5..].chars().all(|c| c.is_ascii_digit())
                    {
                        event_name = Some(tok);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("B: EV=")
                && let Some(last_word) = rest.split_whitespace().last()
                && let Ok(bits) = u64::from_str_radix(last_word, 16)
                && (bits & EV_SW_BIT) != 0
            {
                has_ev_sw = true;
            } else if let Some(rest) = line.strip_prefix("B: SW=")
                && let Some(last_word) = rest.split_whitespace().last()
                && let Ok(bits) = u64::from_str_radix(last_word, 16)
                && (bits & SW_LID_BIT) != 0
            {
                has_sw_lid = true;
            }
        }

        if let Some(ev) = event_name
            && has_ev_sw
            && has_sw_lid
        {
            out.push(format!("/dev/input/{ev}"));
        }
    }
    out.sort();
    out.dedup();
    out
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<RawInputEvent>() == 24);

const EV_SW: u16 = 0x05;
const SW_LID: u16 = 0x00;

/// Returns `true` if a slice of raw Linux `struct input_event` records contains a lid-open
/// event (`EV_SW`, `SW_LID`, `value == 0`). Lid-close (`value == 1`) and `EV_SYN` return `false`.
fn events_contain_lid_open(events: &[RawInputEvent]) -> bool {
    events
        .iter()
        .any(|ev| ev.type_ == EV_SW && ev.code == SW_LID && ev.value == 0)
}

fn sync_evdev_fds(fds: &mut Vec<(String, RawFd)>, desired: Vec<String>) {
    let desired_set: HashSet<&str> = desired.iter().map(|s| s.as_str()).collect();

    // Close removed devices
    fds.retain(|(path, fd)| {
        if desired_set.contains(path.as_str()) {
            true
        } else {
            unsafe {
                libc::close(*fd);
            }
            false
        }
    });

    let existing: HashSet<String> = fds.iter().map(|(p, _)| p.clone()).collect();
    for path in desired {
        if existing.contains(&path) {
            continue;
        }
        if let Ok(cpath) = CString::new(path.as_str()) {
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                // Drain any buffered events on newly opened device
                let mut buf = [0u8; 576];
                while unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) }
                    > 0
                {}
                fds.push((path, fd));
            }
        }
    }
}

/// Event-driven, zero-overhead kernel evdev idle monitor.
///
/// While the user is actively typing or moving the pointer, input FDs are disarmed for a
/// 3-second cooldown so high-rate devices (240 Hz touchpad / 1000 Hz mouse) cause zero wakeups.
/// Once quiet, the FDs are armed in `poll()`: after `idle_timeout` without events, the daemon
/// transitions to `IDLE`; the very next keypress, pointer motion, or lid-open (`SW_LID == 0`)
/// wakes `poll()` in <1 ms.
pub struct InputIdleMonitor {
    fds: Vec<(String, RawFd)>,
    lid_fds: Vec<(String, RawFd)>,
    idle_timeout: Duration,
    last_activity: Instant,
    cooldown_until: Instant,
    armed: bool,
    is_idle: bool,
}

impl InputIdleMonitor {
    const COOLDOWN: Duration = Duration::from_secs(3);

    pub fn new(idle_timeout: Duration) -> Self {
        let now = Instant::now();
        let mut mon = Self {
            fds: Vec::new(),
            lid_fds: Vec::new(),
            idle_timeout,
            last_activity: now,
            cooldown_until: now + Self::COOLDOWN,
            armed: false,
            is_idle: false,
        };
        mon.refresh_devices();
        mon
    }

    pub fn set_idle_timeout(&mut self, idle_timeout: Duration) {
        self.idle_timeout = idle_timeout;
        if idle_timeout.is_zero() {
            self.armed = false;
            self.is_idle = false;
        }
    }

    pub fn device_count(&self) -> usize {
        self.fds.len() + self.lid_fds.len()
    }

    fn has_any_fds(&self) -> bool {
        !self.fds.is_empty() || !self.lid_fds.is_empty()
    }

    pub fn refresh_devices(&mut self) {
        let Ok(raw) = fs::read_to_string("/proc/bus/input/devices") else {
            return;
        };
        let desired_human = parse_human_input_event_devices(&raw);
        let human_set: HashSet<String> = desired_human.iter().cloned().collect();
        let desired_lid: Vec<String> = parse_lid_switch_event_devices(&raw)
            .into_iter()
            .filter(|p| !human_set.contains(p))
            .collect();

        sync_evdev_fds(&mut self.fds, desired_human);
        sync_evdev_fds(&mut self.lid_fds, desired_lid);
    }

    /// Return FDs to include in `poll()` when armed for wakeups.
    pub fn armed_fds(&self) -> Vec<RawFd> {
        if !self.armed || self.idle_timeout.is_zero() || !self.has_any_fds() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.fds.len() + self.lid_fds.len());
        out.extend(self.fds.iter().map(|(_, fd)| *fd));
        out.extend(self.lid_fds.iter().map(|(_, fd)| *fd));
        out
    }

    /// Next timer boundary needed to re-arm after cooldown or declare idle.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.idle_timeout.is_zero() || !self.has_any_fds() {
            return None;
        }
        if !self.armed {
            Some(self.cooldown_until)
        } else if !self.is_idle {
            Some(self.last_activity + self.idle_timeout)
        } else {
            None
        }
    }

    fn drain_fds(&mut self) -> bool {
        let mut any_activity = false;
        let mut buf = [0u8; 576];
        let mut dead = Vec::new();

        for (idx, (_, fd)) in self.fds.iter().enumerate() {
            loop {
                let n =
                    unsafe { libc::read(*fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n > 0 {
                    any_activity = true;
                    continue;
                }
                if n < 0 {
                    let err = std::io::Error::last_os_error().raw_os_error();
                    if err == Some(libc::EINTR) {
                        continue;
                    }
                    if err == Some(libc::ENODEV) || err == Some(libc::EBADF) {
                        dead.push(idx);
                    }
                }
                break;
            }
        }

        for idx in dead.into_iter().rev() {
            let (_, fd) = self.fds.swap_remove(idx);
            unsafe {
                libc::close(fd);
            }
        }

        let mut ev_buf = [RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: 0,
            code: 0,
            value: 0,
        }; 24];
        let ev_size = std::mem::size_of::<RawInputEvent>();
        let mut dead_lid = Vec::new();

        for (idx, (_, fd)) in self.lid_fds.iter().enumerate() {
            loop {
                let n = unsafe {
                    libc::read(
                        *fd,
                        ev_buf.as_mut_ptr() as *mut libc::c_void,
                        ev_buf.len() * ev_size,
                    )
                };
                if n > 0 {
                    let count = (n as usize) / ev_size;
                    if events_contain_lid_open(&ev_buf[..count]) {
                        any_activity = true;
                    }
                    continue;
                }
                if n < 0 {
                    let err = std::io::Error::last_os_error().raw_os_error();
                    if err == Some(libc::EINTR) {
                        continue;
                    }
                    if err == Some(libc::ENODEV) || err == Some(libc::EBADF) {
                        dead_lid.push(idx);
                    }
                }
                break;
            }
        }

        for idx in dead_lid.into_iter().rev() {
            let (_, fd) = self.lid_fds.swap_remove(idx);
            unsafe {
                libc::close(fd);
            }
        }

        any_activity
    }

    /// Advance cooldown / idle state machine. Returns `Some(true)` on Active -> Idle transition.
    pub fn tick(&mut self, now: Instant) -> Option<bool> {
        if self.idle_timeout.is_zero() || !self.has_any_fds() {
            return None;
        }
        if !self.armed && now >= self.cooldown_until {
            if self.drain_fds() {
                self.last_activity = now;
                self.cooldown_until = now + Self::COOLDOWN;
                return None;
            }
            self.armed = true;
        }
        if self.armed
            && !self.is_idle
            && now.duration_since(self.last_activity) >= self.idle_timeout
        {
            // Final non-blocking check to avoid racing a fresh event
            if self.drain_fds() {
                self.last_activity = now;
                self.cooldown_until = now + Self::COOLDOWN;
                self.armed = false;
                return None;
            }
            self.is_idle = true;
            return Some(true);
        }
        None
    }

    /// Called immediately when `poll()` reports readiness on any armed input FD.
    /// Returns `true` if this transitioned the system from Idle -> Active.
    pub fn on_input_ready(&mut self, now: Instant) -> bool {
        if !self.drain_fds() {
            // Device disconnect (POLLHUP/ENODEV) without input bytes
            return false;
        }
        self.last_activity = now;
        self.cooldown_until = now + Self::COOLDOWN;
        self.armed = false;
        if self.is_idle {
            self.is_idle = false;
            true
        } else {
            false
        }
    }

    /// Called when an external compositor signal (e.g. `FOCUS` or `INPUT ACTIVE`) reports activity.
    pub fn note_external_activity(&mut self, now: Instant) {
        let _ = self.drain_fds();
        self.last_activity = now;
        self.cooldown_until = now + Self::COOLDOWN;
        self.armed = false;
        self.is_idle = false;
    }

    /// Called when an external compositor signal explicitly reports `INPUT IDLE`.
    pub fn note_external_idle(&mut self) {
        if self.idle_timeout.is_zero() {
            self.armed = false;
            self.is_idle = false;
            return;
        }
        let _ = self.drain_fds();
        self.armed = true;
        self.is_idle = true;
    }
}

impl Drop for InputIdleMonitor {
    fn drop(&mut self) {
        for (_, fd) in self.fds.drain(..) {
            unsafe {
                libc::close(fd);
            }
        }
        for (_, fd) in self.lid_fds.drain(..) {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

pub struct EventWatcher {
    inotify_fd: RawFd,
    tuned_wd: i32,
    input_wd: i32,
    app_slice_watches: HashMap<i32, PathBuf>,
    signal_fd: RawFd,
    socket_fd: RawFd,
    vt_active_fd: RawFd,
    platform_profile_fd: RawFd,
    mode_key: Option<ModeKeySocket>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeEvent {
    Timeout,
    ProfileFileChanged,
    PlatformProfileChanged,
    ModeKeyPressed,
    AppLaunch,
    InputDevicesChanged,
    InputActivity,
    VtChanged,
    SocketReady,
    ReloadSignal,
    TerminateSignal,
    Ignored,
}

fn discover_user_app_slice_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/fs/cgroup/user.slice") else {
        return dirs;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("user-") else {
            continue;
        };
        let Some(uid) = rest.strip_suffix(".slice") else {
            continue;
        };
        if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let app_slice = entry.path().join(format!("user@{uid}.service/app.slice"));
        if app_slice.is_dir() {
            dirs.push(app_slice);
        }
    }
    dirs
}

fn parse_inotify_name(raw: &[u8]) -> Option<&str> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&raw[..end]).ok()
}

fn open_vt_active_fd() -> RawFd {
    let Ok(cpath) = CString::new(ACTIVE_VT_PATH) else {
        return -1;
    };
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd >= 0 {
        drain_sysfs_poll_fd(fd);
    }
    fd
}

fn open_platform_profile_fd() -> RawFd {
    let Ok(cpath) = CString::new(PLATFORM_PROFILE_PATH) else {
        return -1;
    };
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd >= 0 {
        drain_sysfs_poll_fd(fd);
    }
    fd
}

fn drain_sysfs_poll_fd(fd: RawFd) {
    let mut buf = [0u8; 64];
    unsafe {
        let _ = libc::lseek(fd, 0, libc::SEEK_SET);
        let _ = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
    }
}

impl EventWatcher {
    pub fn new(tuned_dir: &str, input_dir: &str, socket_fd: RawFd) -> Result<Self, String> {
        let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if inotify_fd < 0 {
            return Err("inotify_init1 failed".to_string());
        }

        let tuned_mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;
        let tuned_wd = CString::new(tuned_dir)
            .ok()
            .map(|cstr| unsafe { libc::inotify_add_watch(inotify_fd, cstr.as_ptr(), tuned_mask) })
            .unwrap_or(-1);

        let input_mask = libc::IN_CREATE | libc::IN_DELETE;
        let input_wd = CString::new(input_dir)
            .ok()
            .map(|cstr| unsafe { libc::inotify_add_watch(inotify_fd, cstr.as_ptr(), input_mask) })
            .unwrap_or(-1);

        let signal_fd = unsafe {
            let mut sigset: libc::sigset_t = mem::zeroed();
            libc::sigemptyset(&mut sigset);
            libc::sigaddset(&mut sigset, libc::SIGTERM);
            libc::sigaddset(&mut sigset, libc::SIGINT);
            libc::sigaddset(&mut sigset, libc::SIGHUP);
            if libc::sigprocmask(libc::SIG_BLOCK, &sigset, std::ptr::null_mut()) != 0 {
                libc::close(inotify_fd);
                return Err("sigprocmask failed".to_string());
            }
            let fd = libc::signalfd(-1, &sigset, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                libc::close(inotify_fd);
                return Err("signalfd failed".to_string());
            }
            fd
        };

        let vt_active_fd = open_vt_active_fd();
        let platform_profile_fd = open_platform_profile_fd();

        let mut watcher = Self {
            inotify_fd,
            tuned_wd,
            input_wd,
            app_slice_watches: HashMap::new(),
            signal_fd,
            socket_fd,
            vt_active_fd,
            platform_profile_fd,
            mode_key: ModeKeySocket::open(),
        };
        watcher.refresh_app_slice_watches();
        Ok(watcher)
    }

    /// True when Mode key presses are reported directly instead of inferred from sysfs.
    pub fn has_mode_key_events(&self) -> bool {
        self.mode_key.is_some()
    }

    pub fn drain_platform_profile(&self) {
        if self.platform_profile_fd >= 0 {
            drain_sysfs_poll_fd(self.platform_profile_fd);
        }
    }

    pub fn app_slice_watch_count(&self) -> usize {
        self.app_slice_watches.len()
    }

    pub fn refresh_app_slice_watches(&mut self) -> usize {
        let stale: Vec<i32> = self
            .app_slice_watches
            .iter()
            .filter_map(|(&wd, path)| (!path.is_dir()).then_some(wd))
            .collect();
        for wd in stale {
            self.app_slice_watches.remove(&wd);
            unsafe {
                libc::inotify_rm_watch(self.inotify_fd, wd);
            }
        }

        let mask = libc::IN_CREATE | libc::IN_ONLYDIR;
        for dir in discover_user_app_slice_dirs() {
            if self.app_slice_watches.values().any(|p| p == &dir) {
                continue;
            }
            let Some(path_str) = dir.to_str() else {
                continue;
            };
            let Ok(cstr) = CString::new(path_str) else {
                continue;
            };
            let wd = unsafe { libc::inotify_add_watch(self.inotify_fd, cstr.as_ptr(), mask) };
            if wd >= 0 {
                self.app_slice_watches.insert(wd, dir);
            }
        }
        self.app_slice_watches.len()
    }

    pub fn wait(&mut self, timeout_ms: i32, input_fds: &[RawFd]) -> WakeEvent {
        let mut fds = Vec::with_capacity(4 + input_fds.len());
        fds.push(libc::pollfd {
            fd: self.signal_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        fds.push(libc::pollfd {
            fd: self.socket_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        fds.push(libc::pollfd {
            fd: self.inotify_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let vt_idx = if self.vt_active_fd >= 0 {
            let idx = fds.len();
            fds.push(libc::pollfd {
                fd: self.vt_active_fd,
                events: libc::POLLPRI,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let pp_idx = if self.platform_profile_fd >= 0 {
            let idx = fds.len();
            fds.push(libc::pollfd {
                fd: self.platform_profile_fd,
                events: libc::POLLPRI,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let mode_key_idx = self.mode_key.as_ref().map(|socket| {
            fds.push(libc::pollfd {
                fd: socket.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            fds.len() - 1
        });
        let input_start = fds.len();
        for &ifd in input_fds {
            fds.push(libc::pollfd {
                fd: ifd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc <= 0 {
            return WakeEvent::Timeout;
        }

        if (fds[0].revents & libc::POLLIN) != 0 {
            let mut info: libc::signalfd_siginfo = unsafe { mem::zeroed() };
            let n = unsafe {
                libc::read(
                    self.signal_fd,
                    &mut info as *mut _ as *mut libc::c_void,
                    mem::size_of::<libc::signalfd_siginfo>(),
                )
            };
            if n == mem::size_of::<libc::signalfd_siginfo>() as isize {
                match info.ssi_signo as i32 {
                    libc::SIGHUP => return WakeEvent::ReloadSignal,
                    libc::SIGTERM | libc::SIGINT => return WakeEvent::TerminateSignal,
                    _ => {}
                }
            }
        }

        if (fds[1].revents & libc::POLLIN) != 0 {
            return WakeEvent::SocketReady;
        }

        if let Some(idx) = vt_idx
            && (fds[idx].revents & (libc::POLLPRI | libc::POLLERR)) != 0
        {
            drain_sysfs_poll_fd(self.vt_active_fd);
            return WakeEvent::VtChanged;
        }

        if let (Some(idx), Some(socket)) = (mode_key_idx, &self.mode_key)
            && fds[idx].revents != 0
            && socket.take_mode_key()
        {
            return WakeEvent::ModeKeyPressed;
        }

        if fds[input_start..]
            .iter()
            .any(|p| (p.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0)
        {
            return WakeEvent::InputActivity;
        }

        let mut saw_ignored_inotify = false;
        if (fds[2].revents & libc::POLLIN) != 0 {
            let mut tuned_changed = false;
            let mut app_launch = false;
            let mut input_changed = false;
            let mut buf = [0u8; 4096];
            let hdr_size = mem::size_of::<libc::inotify_event>();
            loop {
                let n = unsafe {
                    libc::read(
                        self.inotify_fd,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n <= 0 {
                    break;
                }
                let mut offset = 0usize;
                let total = n as usize;
                while offset + hdr_size <= total {
                    let ev = unsafe {
                        std::ptr::read_unaligned(
                            buf.as_ptr().add(offset) as *const libc::inotify_event
                        )
                    };
                    if ev.wd == self.tuned_wd && self.tuned_wd >= 0 {
                        tuned_changed = true;
                    } else if ev.wd == self.input_wd && self.input_wd >= 0 {
                        input_changed = true;
                    } else if self.app_slice_watches.contains_key(&ev.wd) {
                        if (ev.mask & libc::IN_IGNORED as u32) != 0 {
                            self.app_slice_watches.remove(&ev.wd);
                        } else if (ev.mask & libc::IN_ISDIR as u32) != 0 && ev.len > 0 {
                            let name_start = offset + hdr_size;
                            let name_end = name_start.saturating_add(ev.len as usize).min(total);
                            if let Some(name) = parse_inotify_name(&buf[name_start..name_end])
                                && crate::policy::is_app_launch_cgroup_dir(name)
                            {
                                app_launch = true;
                            }
                        }
                    }
                    offset = offset
                        .saturating_add(hdr_size)
                        .saturating_add(ev.len as usize);
                }
            }
            if tuned_changed {
                return WakeEvent::ProfileFileChanged;
            }
            if app_launch {
                return WakeEvent::AppLaunch;
            }
            if input_changed {
                return WakeEvent::InputDevicesChanged;
            }
            saw_ignored_inotify = true;
        }

        // Checked after inotify_fd so a simultaneous /etc/tuned/ ProfileFileChanged update
        // records note_ppd_switch() before any ACPI platform_profile POLLPRI is evaluated.
        if let Some(idx) = pp_idx
            && (fds[idx].revents & (libc::POLLPRI | libc::POLLERR)) != 0
        {
            drain_sysfs_poll_fd(self.platform_profile_fd);
            return WakeEvent::PlatformProfileChanged;
        }

        if saw_ignored_inotify || mode_key_idx.is_some_and(|idx| fds[idx].revents != 0) {
            return WakeEvent::Ignored;
        }

        WakeEvent::Timeout
    }
}

impl Drop for EventWatcher {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.inotify_fd);
            libc::close(self.signal_fd);
            if self.vt_active_fd >= 0 {
                libc::close(self.vt_active_fd);
            }
            if self.platform_profile_fd >= 0 {
                libc::close(self.platform_profile_fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sched_attr_matches_kernel_abi_size() {
        assert_eq!(mem::size_of::<SchedAttr>(), 56);
    }

    #[test]
    fn parses_proc_stat_with_spaces_and_parens() {
        let sample = "48160 (Isolated Web Co) S 47984 47984 3028 0 -1 4194304 123 0 0 0 10 2 0 0 20 0 18 0 987654 0 0";
        let parsed = parse_proc_stat(sample).expect("must parse");
        assert_eq!(parsed.comm, "Isolated Web Co");
        assert_eq!(parsed.ppid, 47984);
        assert_eq!(parsed.flags, 4194304);
        assert_eq!(parsed.nice, 0);
        assert_eq!(parsed.num_threads, 18);
        assert_eq!(parsed.starttime, 987654);

        let kthread = "2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0 0 0 0 0 20 0 1 0 12 0 0";
        let kp = parse_proc_stat(kthread).expect("must parse kthread");
        assert_ne!(kp.flags & PF_KTHREAD, 0);

        let neg_nice =
            "3189 (pipewire) S 3028 3189 3189 0 -1 4194304 0 0 0 0 0 0 0 0 9 -11 4 0 555 0 0";
        let np = parse_proc_stat(neg_nice).expect("must parse negative nice");
        assert_eq!(np.nice, -11);
    }

    #[test]
    fn parses_human_input_devices_excluding_buttons_and_jacks() {
        let sample = "\
I: Bus=0019 Vendor=0000 Product=0003 Version=0000
N: Name=\"Sleep Button\"
H: Handlers=kbd event0 
B: EV=3
B: KEY=4000 0 0

I: Bus=0019 Vendor=0000 Product=0005 Version=0000
N: Name=\"Lid Switch\"
H: Handlers=event1 
B: EV=21

I: Bus=0011 Vendor=0001 Product=0001 Version=ab83
N: Name=\"AT Translated Set 2 keyboard\"
H: Handlers=sysrq kbd leds event3 
B: EV=120013
B: KEY=402000007 ff803078f800d001 feffffdfffcfffff fffffffffffffffe

I: Bus=0011 Vendor=0002 Product=000a Version=0000
N: Name=\"TPPS/2 Synaptics TrackPoint\"
H: Handlers=mouse0 event4 
B: EV=7
B: KEY=70000 0 0 0 0
B: REL=3

I: Bus=0018 Vendor=2c2f Product=0035 Version=0100
N: Name=\"SNSL0035:00 2C2F:0035 Touchpad\"
H: Handlers=mouse3 event7 
B: EV=1b
B: KEY=e520 10000 0 0 0 0
B: ABS=2e0800000000003

I: Bus=0019 Vendor=17aa Product=5054 Version=4101
N: Name=\"ThinkPad Extra Buttons\"
H: Handlers=kbd event11 rfkill 
B: EV=33
B: KEY=400000000010040 40000 18040000 f000000000000000 50010000000000 0 101701b02102c04 280051195000 10e000000000000 0

I: Bus=0000 Vendor=0000 Product=0000 Version=0000
N: Name=\"sof-soundwire Jack\"
H: Handlers=event15 
B: EV=21

I: Bus=0006 Vendor=1209 Product=4c4d Version=0001
N: Name=\"virtual keyboard\"
H: Handlers=sysrq kbd leds event19 rfkill 
B: EV=120003
B: KEY=17fffffffffffff ffffffffffffffff ffffffffffffffff fffffffffffffffe
";
        let devs = parse_human_input_event_devices(sample);
        assert_eq!(
            devs,
            vec![
                "/dev/input/event19",
                "/dev/input/event3",
                "/dev/input/event4",
                "/dev/input/event7",
            ]
        );
    }

    #[test]
    fn parses_lid_switch_event_devices_and_ignores_other_switches() {
        let sample = "\
I: Bus=0019 Vendor=0000 Product=0005 Version=0000
N: Name=\"Lid Switch\"
H: Handlers=event1 
B: EV=21
B: SW=1

I: Bus=0019 Vendor=17aa Product=5054 Version=4101
N: Name=\"ThinkPad Extra Buttons\"
H: Handlers=kbd event11 rfkill 
B: EV=33
B: SW=8

I: Bus=0000 Vendor=0000 Product=0000 Version=0000
N: Name=\"sof-soundwire Jack\"
H: Handlers=event16 
B: EV=21
B: SW=d4

I: Bus=0000 Vendor=0000 Product=0000 Version=0000
N: Name=\"sof-soundwire HDMI/DP,pcm=5\"
H: Handlers=event17 
B: EV=21
B: SW=140
";
        assert_eq!(
            parse_lid_switch_event_devices(sample),
            vec!["/dev/input/event1"]
        );
    }

    #[test]
    fn lid_open_event_wakes_while_lid_close_and_syn_do_not() {
        let mk = |type_, code, value| RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let syn = mk(0, 0, 0);
        let lid_close = mk(EV_SW, SW_LID, 1);
        let lid_open = mk(EV_SW, SW_LID, 0);
        let other_sw = mk(EV_SW, 2, 0);

        assert!(!events_contain_lid_open(&[]));
        assert!(!events_contain_lid_open(&[lid_close, syn]));
        assert!(!events_contain_lid_open(&[other_sw, syn]));
        assert!(events_contain_lid_open(&[lid_open, syn]));
        assert!(events_contain_lid_open(&[lid_close, syn, lid_open, syn]));
    }

    #[test]
    fn validates_fan_levels_and_rejects_unsafe_values() {
        assert_eq!(validate_fan_level("auto").unwrap(), "auto");
        assert_eq!(validate_fan_level(" AUTO ").unwrap(), "auto");
        for lvl in ["0", "1", "2", "3", "4", "5", "6", "7"] {
            assert_eq!(validate_fan_level(lvl).unwrap(), lvl);
        }
        for bad in ["", "8", "-1", "disengaged", "full-speed", "0x40", "1; rm"] {
            assert!(validate_fan_level(bad).is_err(), "must reject '{bad}'");
        }
    }

    #[test]
    fn fan_level_shadow_handles_thinkpad_ec_echo_and_external_resets() {
        let mut sh = FanLevelShadow::default();

        // Initial EC state auto/auto
        assert_eq!(
            sh.resolve(Some("auto"), Some("auto")),
            (Some("auto".into()), Some("auto".into()))
        );

        // Set Fan 1 = 0, Fan 2 = 1; raw EC echoes last written ("1", "1")
        sh.record_write(1, "0");
        sh.record_write(2, "1");
        assert_eq!(
            sh.resolve(Some("1"), Some("1")),
            (Some("0".into()), Some("1".into()))
        );

        // Update only Fan 1 -> 2; raw EC echoes ("2", "2"), Fan 2 stays "1"
        sh.record_write(1, "2");
        assert_eq!(
            sh.resolve(Some("2"), Some("2")),
            (Some("2".into()), Some("1".into()))
        );

        // Update only Fan 2 -> 0; raw EC echoes ("0", "0"), Fan 1 stays "2"
        sh.record_write(2, "0");
        assert_eq!(
            sh.resolve(Some("0"), Some("0")),
            (Some("2".into()), Some("0".into()))
        );

        // External BIOS suspend/resume resets EC to ("auto", "auto") != last_written ("0")
        assert_eq!(
            sh.resolve(Some("auto"), Some("auto")),
            (Some("auto".into()), Some("auto".into()))
        );

        // Native kmod shadow reporting distinct ("0", "1") is trusted directly
        assert_eq!(
            sh.resolve(Some("0"), Some("1")),
            (Some("0".into()), Some("1".into()))
        );
    }

    #[test]
    fn parses_systemd_sessions_and_resolves_peer_vt_across_multi_vt_setups() {
        let gdm = parse_systemd_session_file(
            "UID=1000\nTYPE=wayland\nCLASS=user\nSCOPE=session-6.scope\nTTY=tty2\nSERVICE=gdm-password\nVTNR=2\nLEADER=2940\n",
        )
        .expect("gdm session must parse");
        let bareland = parse_systemd_session_file(
            "UID=1000\nTYPE=wayland\nCLASS=user\nSCOPE=session-302.scope\nTTY=tty3\nSERVICE=login\nDESKTOP=bareland\nVTNR=3\nLEADER=28951\n",
        )
        .expect("bareland session must parse");
        let gamescope = parse_systemd_session_file(
            "UID=1000\nTYPE=wayland\nCLASS=user\nSCOPE=session-305.scope\nTTY=tty10\nSERVICE=login\nDESKTOP=gamescope\nVTNR=10\nLEADER=82882\n",
        )
        .expect("gamescope session must parse");
        // Manager session with no TTY/VTNR is ignored
        assert!(
            parse_systemd_session_file("UID=1000\nTYPE=unspecified\nCLASS=manager\n").is_none()
        );

        let sessions = vec![gdm, bareland, gamescope];

        // gnome-shell lives in user@1000.service, not session-6.scope -> resolves to tty2 via GDM
        assert_eq!(
            resolve_peer_vt_from_meta(
                "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@wayland.service",
                Some("gnome"),
                1000,
                &sessions
            )
            .as_deref(),
            Some("tty2")
        );

        // Process directly inside session-302.scope resolves to tty3
        assert_eq!(
            resolve_peer_vt_from_meta(
                "0::/user.slice/user-1000.slice/session-302.scope",
                Some("bareland"),
                1000,
                &sessions
            )
            .as_deref(),
            Some("tty3")
        );
    }

    #[test]
    fn resolves_active_profile_without_getting_stuck_on_stale_ppd_base() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t1 = t0 + Duration::from_millis(15);
        let t2 = t0 + Duration::from_millis(200);

        // Split-brain race (ppd_base_profile stale at power-saver, TuneD applied lapmode-balanced later):
        // must trust newer active_profile and NOT stay stuck in Eco mode.
        assert_eq!(
            resolve_active_profile(
                Some(("lapmode-balanced\n", Some(t2))),
                Some(("power-saver\n", Some(t0))),
            ),
            (PowerProfile::Balanced, "lapmode-balanced".to_string())
        );

        // HoldProfile (e.g. power-saver hold): active_profile updated while ppd_base_profile stays balanced.
        assert_eq!(
            resolve_active_profile(
                Some(("lapmode-powersave\n", Some(t2))),
                Some(("balanced\n", Some(t0))),
            ),
            (PowerProfile::PowerSaver, "lapmode-powersave".to_string())
        );

        // Explicit GNOME / busctl switch: during the ~15ms window after tuned-ppd writes
        // ppd_base_profile and before TuneD's worker thread flushes active_profile,
        // ppd_base_profile is strictly newer and wins immediately.
        assert_eq!(
            resolve_active_profile(
                Some(("lapmode-balanced\n", Some(t0))),
                Some(("performance\n", Some(t1))),
            ),
            (PowerProfile::Performance, "performance".to_string())
        );

        // Once TuneD flushes active_profile, active_profile is newer and reports the TuneD name.
        assert_eq!(
            resolve_active_profile(
                Some(("lapmode-performance\n", Some(t2))),
                Some(("performance\n", Some(t1))),
            ),
            (PowerProfile::Performance, "lapmode-performance".to_string())
        );

        // Equal mtime or missing mtime: tie-break in favor of active_profile.
        assert_eq!(
            resolve_active_profile(
                Some(("lapmode-balanced-battery\n", Some(t1))),
                Some(("power-saver\n", Some(t1))),
            ),
            (
                PowerProfile::Balanced,
                "lapmode-balanced-battery".to_string()
            )
        );
        assert_eq!(
            resolve_active_profile(
                Some(("lapmode-balanced\n", None)),
                Some(("power-saver\n", None)),
            ),
            (PowerProfile::Balanced, "lapmode-balanced".to_string())
        );

        // Transient empty or unrecognized custom active_profile falls back to ppd_base_profile.
        assert_eq!(
            resolve_active_profile(Some(("", Some(t2))), Some(("performance\n", Some(t0)))),
            (PowerProfile::Performance, "performance".to_string())
        );
        assert_eq!(
            resolve_active_profile(
                Some(("virtual-guest\n", Some(t2))),
                Some(("balanced\n", Some(t0))),
            ),
            (PowerProfile::Balanced, "balanced".to_string())
        );

        // Both missing -> balanced fallback.
        assert_eq!(
            resolve_active_profile(None, None),
            (PowerProfile::Balanced, "balanced (fallback)".to_string())
        );
    }

    #[test]
    fn parses_ppd_holds_json_and_fails_closed() {
        assert_eq!(
            parse_ppd_holds_json(r#"{"type":"aa{sv}","data":[]}"#),
            Some(vec![])
        );

        let single = r#"{"type":"aa{sv}","data":[{"Profile":{"type":"s","data":"power-saver"},"Reason":{"type":"s","data":"Low battery level"},"ApplicationId":{"type":"s","data":"org.gnome.SettingsDaemon.Power"}}]}"#;
        assert_eq!(
            parse_ppd_holds_json(single),
            Some(vec![PpdHold {
                app_id: "org.gnome.SettingsDaemon.Power".to_string(),
                profile: "power-saver".to_string(),
                reason: "Low battery level".to_string(),
            }])
        );

        let multi = r#"{
            "type": "aa{sv}",
            "data": [
                {
                    "Extra": {"type": "u", "data": 42},
                    "Reason": {"type": "s", "data": "Battery \"low\" \\ {ok}"},
                    "ApplicationId": {"type": "s", "data": "org.gnome.SettingsDaemon.Power"},
                    "Profile": {"type": "s", "data": "power-saver"}
                },
                {
                    "ApplicationId": {"type": "s", "data": "agentleman"},
                    "Profile": {"type": "s", "data": "power-saver"}
                }
            ]
        }"#;
        assert_eq!(
            parse_ppd_holds_json(multi),
            Some(vec![
                PpdHold {
                    app_id: "org.gnome.SettingsDaemon.Power".to_string(),
                    profile: "power-saver".to_string(),
                    reason: "Battery \"low\" \\ {ok}".to_string(),
                },
                PpdHold {
                    app_id: "agentleman".to_string(),
                    profile: "power-saver".to_string(),
                    reason: String::new(),
                },
            ])
        );

        // Fail closed on malformed, truncated, or schema-invalid payloads.
        assert_eq!(parse_ppd_holds_json(""), None);
        assert_eq!(parse_ppd_holds_json(r#"{"type":"aa{sv}","data":["#), None);
        assert_eq!(parse_ppd_holds_json(r#"{"type":"aa{sv}"}"#), None);
        assert_eq!(parse_ppd_holds_json(r#"{"type":"aa{sv}","data":{}}"#), None);
        assert_eq!(
            parse_ppd_holds_json(
                r#"{"type":"aa{sv}","data":[{"Profile":{"type":"s","data":"power-saver"}}]}"#
            ),
            None
        );
        assert_eq!(
            parse_ppd_holds_json(
                r#"{"type":"aa{sv}","data":[{"ApplicationId":{"type":"s","data":""},"Profile":{"type":"s","data":"power-saver"}}]}"#
            ),
            None
        );
        assert_eq!(
            parse_ppd_holds_json(r#"{"type":"aa{sv}","data":[]} trailing"#),
            None
        );

        // Escapes + UTF-16 surrogate pairs in Reason work, while invalid \u+072 is rejected.
        let escaped = r#"{"type":"aa{sv}","data":[{"ApplicationId":{"type":"s","data":"org.gnome.SettingsDaemon.Power"},"Profile":{"type":"s","data":"power-saver"},"Reason":{"type":"s","data":"Low \u0041 \ud83d\udd0b"}}]}"#;
        assert_eq!(
            parse_ppd_holds_json(escaped),
            Some(vec![PpdHold {
                app_id: "org.gnome.SettingsDaemon.Power".to_string(),
                profile: "power-saver".to_string(),
                reason: "Low A \u{1F50B}".to_string(),
            }])
        );
        assert_eq!(
            parse_ppd_holds_json(
                r#"{"type":"aa{sv}","data":[{"ApplicationId":{"type":"s","data":"Powe\u+072"},"Profile":{"type":"s","data":"power-saver"}}]}"#
            ),
            None
        );

        // Wrong root type, non-object root/items, wrong variant type, depth limit, and >64 KiB cap fail closed.
        assert_eq!(parse_ppd_holds_json(r#"{"type":"as","data":[]}"#), None);
        assert_eq!(parse_ppd_holds_json(r#"[]"#), None);
        assert_eq!(
            parse_ppd_holds_json(r#"{"type":"aa{sv}","data":["bad"]}"#),
            None
        );
        assert_eq!(
            parse_ppd_holds_json(
                r#"{"type":"aa{sv}","data":[{"ApplicationId":{"type":"u","data":1},"Profile":{"type":"s","data":"power-saver"}}]}"#
            ),
            None
        );
        let deep = format!("{}{}", "[".repeat(40), "]".repeat(40));
        assert_eq!(parse_ppd_holds_json(&deep), None);
        let huge = format!(
            r#"{{"type":"aa{{sv}}","data":[{{"ApplicationId":{{"type":"s","data":"a"}},"Profile":{{"type":"s","data":"power-saver"}},"Reason":{{"type":"s","data":"{}"}}}}]}}"#,
            "x".repeat(65 * 1024)
        );
        assert_eq!(parse_ppd_holds_json(&huge), None);
    }

    #[test]
    fn parse_inotify_name_trims_nul_padding() {
        assert_eq!(
            parse_inotify_name(b"dbus-:1.2-org.telegram.desktop@4.service\0\0\0\0"),
            Some("dbus-:1.2-org.telegram.desktop@4.service")
        );
        assert_eq!(
            parse_inotify_name(b"app-flatpak-org.telegram.desktop-1.scope"),
            Some("app-flatpak-org.telegram.desktop-1.scope")
        );
        assert_eq!(parse_inotify_name(b"\0\0\0"), None);
        assert_eq!(parse_inotify_name(b""), None);
        assert_eq!(parse_inotify_name(b"\xff\xfe\0"), None);
    }

    #[test]
    fn parses_drm_debugfs_clients_rows_with_spaces_and_optional_names() {
        let sample = "\
             command   tgid dev master a   uid      magic     name
         gnome-shell   4872   0   y    y  1000          0 <none>
         RDD Process  76592 128   n    n  1000          1
             firefox  76336 128   n    y  1000         42 firefox-main
              broken    abc 128   n    n  1000          2

             bad_tgid     0 128   n    n  1000          3
";
        let pids = parse_drm_debugfs_clients(sample);
        assert_eq!(pids, [4872, 76592, 76336].into_iter().collect());
    }

    #[test]
    fn parses_sysfs_milli_values_with_optional_units() {
        assert_eq!(parse_sysfs_milli_value("20000mV\n", "mV"), Some(20_000));
        assert_eq!(parse_sysfs_milli_value("3250mA", "mA"), Some(3_250));
        assert_eq!(parse_sysfs_milli_value("65000mW", "mW"), Some(65_000));
        assert_eq!(parse_sysfs_milli_value(" 65000 \n", "mW"), Some(65_000));
        assert_eq!(parse_sysfs_milli_value("20000mv", "mV"), Some(20_000));
        assert_eq!(parse_sysfs_milli_value("", "mV"), None);
        assert_eq!(parse_sysfs_milli_value("mV", "mV"), None);
        assert_eq!(parse_sysfs_milli_value("N/A", "mV"), None);
    }

    #[test]
    fn parses_usb_psy_power_mw_and_rejects_zeros_or_outliers() {
        assert_eq!(
            parse_usb_psy_power_mw(true, Some(20_000_000), Some(3_250_000), None),
            Some(65_000)
        );
        assert_eq!(
            parse_usb_psy_power_mw(false, Some(20_000_000), Some(3_250_000), None),
            None
        );
        assert_eq!(
            parse_usb_psy_power_mw(true, Some(0), Some(0), Some(0)),
            None
        );
        assert_eq!(
            parse_usb_psy_power_mw(true, Some(0), Some(0), Some(65_000_000)),
            Some(65_000)
        );
        assert_eq!(
            parse_usb_psy_power_mw(true, None, None, Some(500_000)),
            None
        );
        assert_eq!(
            parse_usb_psy_power_mw(true, None, None, Some(350_000_000)),
            None
        );
    }

    #[test]
    fn parses_pdo_power_mw_for_fixed_and_battery_pdos() {
        assert_eq!(
            parse_pdo_power_mw(Some(20_000), Some(3_250), None),
            Some(65_000)
        );
        assert_eq!(
            parse_pdo_power_mw(Some(20_000), None, Some(65_000)),
            Some(65_000)
        );
        assert_eq!(parse_pdo_power_mw(Some(0), Some(3_250), None), None);
        assert_eq!(parse_pdo_power_mw(Some(20_000), Some(0), None), None);
        assert_eq!(
            parse_pdo_power_mw(Some(50_000), Some(10_000), None),
            None
        );
    }

    #[test]
    fn reads_typec_partner_charger_max_mw_with_pd_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("lapmode-typec-test-{nanos}"));

        // Case 1: standard usb_power_delivery symlink path with 5V/3A and 9V/3A.
        let std_caps = root.join("case1/port0-partner/usb_power_delivery/source-capabilities");
        fs::create_dir_all(std_caps.join("1:fixed_supply")).expect("mkdir");
        fs::create_dir_all(std_caps.join("2:fixed_supply")).expect("mkdir");
        fs::write(std_caps.join("1:fixed_supply/voltage"), "5000mV\n").expect("write");
        fs::write(
            std_caps.join("1:fixed_supply/maximum_current"),
            "3000mA\n",
        )
        .expect("write");
        fs::write(std_caps.join("2:fixed_supply/voltage"), "9000mV\n").expect("write");
        fs::write(
            std_caps.join("2:fixed_supply/maximum_current"),
            "3000mA\n",
        )
        .expect("write");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case1")),
            Some(27_000)
        );

        // Case 2: missing usb_power_delivery symlink; direct pd3/source-capabilities fallback.
        let fb_caps = root.join("case2/port2-partner/pd3/source-capabilities");
        fs::create_dir_all(fb_caps.join("2:fixed_supply")).expect("mkdir");
        fs::write(fb_caps.join("2:fixed_supply/voltage"), "9000mV\n").expect("write");
        fs::write(
            fb_caps.join("2:fixed_supply/maximum_current"),
            "3000mA\n",
        )
        .expect("write");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case2")),
            Some(27_000)
        );

        // Case 3: empty pd3/source-capabilities directory returns None.
        let empty_caps = root.join("case3/port0-partner/pd3/source-capabilities");
        fs::create_dir_all(&empty_caps).expect("mkdir");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case3")),
            None
        );

        // Case 4: [source] sink partner is ignored even when PDOs exist.
        let src_port = root.join("case4/port1");
        let src_caps = root.join("case4/port1-partner/usb_power_delivery/source-capabilities");
        fs::create_dir_all(&src_port).expect("mkdir");
        fs::create_dir_all(src_caps.join("1:fixed_supply")).expect("mkdir");
        fs::write(src_port.join("power_role"), "[source] sink\n").expect("write");
        fs::write(src_caps.join("1:fixed_supply/voltage"), "20000mV\n").expect("write");
        fs::write(
            src_caps.join("1:fixed_supply/maximum_current"),
            "3250mA\n",
        )
        .expect("write");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case4")),
            None
        );

        // Case 5: source [sink] partner with power_operation_mode fallback.
        let sink_port = root.join("case5/port2");
        fs::create_dir_all(&sink_port).expect("mkdir");
        fs::create_dir_all(root.join("case5/port2-partner")).expect("mkdir");
        fs::write(sink_port.join("power_role"), "source [sink]\n").expect("write");
        fs::write(sink_port.join("power_operation_mode"), "1.5A\n").expect("write");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case5")),
            Some(7_500)
        );
        fs::write(sink_port.join("power_operation_mode"), "3.0A\n").expect("write");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case5")),
            Some(15_000)
        );
        fs::write(sink_port.join("power_operation_mode"), "default\n").expect("write");
        assert_eq!(
            read_typec_partner_charger_max_mw(&root.join("case5")),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_typec_power_operation_mode_mw() {
        assert_eq!(parse_typec_power_operation_mode_mw("1.5A\n"), Some(7_500));
        assert_eq!(parse_typec_power_operation_mode_mw(" 3.0A "), Some(15_000));
        assert_eq!(parse_typec_power_operation_mode_mw("default"), None);
        assert_eq!(
            parse_typec_power_operation_mode_mw("usb_power_delivery"),
            None
        );
        assert_eq!(parse_typec_power_operation_mode_mw(""), None);
    }

    #[test]
    fn parses_acpi_lid_state() {
        assert_eq!(parse_acpi_lid_state("state:      closed\n"), Some(true));
        assert_eq!(parse_acpi_lid_state("state:      open\n"), Some(false));
        assert_eq!(parse_acpi_lid_state("state: CLOSED\r\n"), Some(true));
        assert_eq!(parse_acpi_lid_state("Open"), Some(false));
        assert_eq!(parse_acpi_lid_state(""), None);
        assert_eq!(parse_acpi_lid_state("state: unknown\n"), None);
    }
}

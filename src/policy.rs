use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::config::{Config, PowerProfile, VipOverrides, normalize_vt_name};
use crate::topology::{CpuPool, CpuTopology};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessClass {
    Vip,
    Other,
    Exempt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub pid: i32,
    pub ppid: i32,
    pub pgrp: i32,
    pub tty_nr: i32,
    pub tpgid: i32,
    pub starttime: u64,
    pub num_threads: u32,
    pub cpu_ticks: u64,
    pub comm: String,
    pub exe_name: Option<String>,
    pub cgroup: String,
    pub is_kernel_thread: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThreadKey {
    pub tid: i32,
    pub starttime: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadTarget {
    pub cpu_pool: CpuPool,
    pub uclamp_min: u32,
    pub uclamp_max: u32,
    pub nice: Option<i32>,
}

/// Identifies a currently (or recently) focused desktop window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusTarget {
    /// Host PID of the focused window (None if sandboxed/unknown, e.g. Flatpak).
    pub pid: Option<i32>,
    /// Normalized matching tokens (desktop app ID, sandboxed Flatpak ID, wm_class).
    pub tokens: Vec<String>,
}

impl FocusTarget {
    pub fn label(&self) -> String {
        if let Some(first) = self.tokens.first() {
            first.clone()
        } else if let Some(pid) = self.pid {
            format!("pid:{pid}")
        } else {
            "none".to_string()
        }
    }
}

/// Metadata for a `systemd-logind` session bound to a Linux virtual terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VtSessionInfo {
    /// Canonical VT name (e.g. `tty2`, `tty3`, `tty10`).
    pub vt: String,
    pub uid: Option<u32>,
    /// Systemd scope unit (e.g. `session-302.scope`).
    pub scope: Option<String>,
    /// Desktop name from `DESKTOP=` (e.g. `bareland`, `gamescope`, `gnome`).
    pub desktop: Option<String>,
    /// PAM service from `SERVICE=` (e.g. `gdm-password`, `login`).
    pub service: Option<String>,
    /// Session type from `TYPE=` (e.g. `wayland`, `x11`, `tty`).
    pub session_type: Option<String>,
    pub leader_pid: Option<i32>,
}

impl VtSessionInfo {
    pub fn is_display_manager(&self) -> bool {
        self.service.as_deref().is_some_and(|svc| {
            let s = svc.to_ascii_lowercase();
            s.starts_with("gdm") || s.starts_with("sddm") || s.starts_with("lightdm")
        })
    }
}

/// Live runtime state: Focus-Follows-Power window tracking, `lapmode -- <cmd>` PID boosts,
/// scoped/timed Full Send leases, active-VT steering, and optional always-VIP overrides.
#[derive(Debug, Default)]
pub struct RuntimeOverlays {
    /// Persistent always-VIP overrides loaded from `/etc/lapmode/vip-override.toml`.
    pub persisted: VipOverrides,
    /// Ephemeral always-VIP additions for this daemon session only.
    pub session_vip_added: HashSet<String>,
    /// Ephemeral always-VIP removals for this daemon session only.
    pub session_vip_removed: HashSet<String>,
    /// True once a compositor focus bridge has reported at least one focused window.
    pub focus_active: bool,
    /// True when the user has not touched keyboard/mouse/gamepad for `input_idle_ms` (e.g. 10s).
    pub user_input_idle: bool,
    /// True when the user is idle BUT the focused app is doing sustained media/GPU rendering
    /// (generic consumption + GPU/audio heuristic), so it stays on P-cores.
    pub idle_media_keep: bool,
    /// Currently focused window (automatically boosted to P-cores).
    pub current_focus: Option<FocusTarget>,
    /// Previously focused window kept boosted during the short grace period to avoid thrash.
    pub previous_focus: Option<(FocusTarget, Instant)>,
    /// Active `/dev/pts/<minor>` devices that received keyboard input recently (only populated
    /// while a terminal emulator window has focus).
    pub active_pty_minors: HashSet<u32>,
    /// Current system uptime in kernel ticks (100 ticks/s) used for desktop app cold-start boost.
    pub uptime_ticks: Option<u64>,
    /// PIDs registered by `lapmode -- <cmd>` / `lapmode run` (PID + descendants become VIP).
    pub boosted_pids: HashSet<i32>,
    /// PIDs holding a scoped `lapmode --full` / container lease (forces Performance while alive).
    pub full_lease_pids: HashSet<i32>,
    /// Timed Full Send override (`lapmode turbo 5m`).
    pub turbo_until: Option<Instant>,
    /// Live runtime override for background CPU pool (`BG_POOL` command from `lapmode monitor`).
    pub bg_pool_override: Option<CpuPool>,
    /// Live runtime override for LP-E max frequency in MHz (`LPE_MAX` command; `Some(0)` = uncapped).
    pub lpe_max_mhz_override: Option<u64>,
    /// Live runtime override for CPU turbo boost (`TURBO_BOOST on|off` from `lapmode monitor`).
    pub turbo_override: Option<bool>,
    /// Currently active Linux virtual terminal (canonical `tty<N>` from `/sys/class/tty/tty0/active`).
    pub active_vt: Option<String>,
    /// `systemd-logind` session currently bound to `active_vt`, if any.
    pub active_vt_session: Option<VtSessionInfo>,
    /// VTs owned by a per-window compositor focus bridge (e.g. `tty2` for GNOME Shell).
    pub focus_bridge_vts: HashSet<String>,
    /// True while `active_vt` matches `Config::performance_vts`.
    pub vt_performance_active: bool,
}

/// LP-E frequency ceiling (MHz) applied automatically on battery during quiet idle
/// (V/f sweet spot: avoids upper voltage curve without falling off race-to-idle).
pub const IDLE_QUIET_BATTERY_LPE_MAX_MHZ: u64 = 1000;

/// Resolve the effective background CPU pool for a given profile, power state, idle state,
/// and optional manual override.
pub fn resolve_other_cpus(
    profile: PowerProfile,
    on_ac: bool,
    idle_quiet: bool,
    bg_pool_override: Option<CpuPool>,
    cfg: &Config,
) -> CpuPool {
    if profile == PowerProfile::Performance {
        CpuPool::All
    } else if let Some(ov) = bg_pool_override {
        ov
    } else if idle_quiet && !on_ac {
        CpuPool::EffSingle
    } else {
        cfg.profile_settings_for(profile, on_ac).other_cpus
    }
}

/// Resolve the effective LP-E frequency ceiling (MHz, `0` = uncapped) for a given profile,
/// power state, idle state, and optional manual override.
pub fn resolve_lpe_max_mhz(
    profile: PowerProfile,
    on_ac: bool,
    idle_quiet: bool,
    lpe_max_mhz_override: Option<u64>,
    cfg: &Config,
) -> u64 {
    if profile == PowerProfile::Performance {
        0
    } else if let Some(ov) = lpe_max_mhz_override {
        ov
    } else {
        let configured = cfg.profile_settings_for(profile, on_ac).e_core_max_freq_mhz;
        if idle_quiet && !on_ac {
            if configured == 0 {
                IDLE_QUIET_BATTERY_LPE_MAX_MHZ
            } else {
                configured.min(IDLE_QUIET_BATTERY_LPE_MAX_MHZ)
            }
        } else {
            configured
        }
    }
}

fn is_glycin_helper(p: &ProcessSnapshot) -> bool {
    let comm = p.comm.to_ascii_lowercase();
    let exe = p.exe_name.as_deref().map(|s| s.to_ascii_lowercase());
    comm.starts_with("glycin-") || exe.as_deref().is_some_and(|e| e.starts_with("glycin-"))
}

fn is_bwrap(p: &ProcessSnapshot) -> bool {
    p.comm.eq_ignore_ascii_case("bwrap")
        || p.exe_name
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("bwrap"))
}

/// Walk up a `glycin-*` sandboxed image loader/encoder's parent chain across any `bwrap`
/// wrapper processes to find the host process that spawned it (e.g. `gnome-shell` or `shotteri`).
fn glycin_host_ancestor<'a>(
    p: &ProcessSnapshot,
    by_pid: &HashMap<i32, &'a ProcessSnapshot>,
) -> Option<&'a ProcessSnapshot> {
    if !is_glycin_helper(p) {
        return None;
    }
    let mut ppid = p.ppid;
    let mut depth = 0;
    while ppid > 1 && depth < 8 {
        let parent = *by_pid.get(&ppid)?;
        if !is_bwrap(parent) {
            return Some(parent);
        }
        if parent.ppid == ppid {
            return None;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    None
}

/// Returns true if any process currently classified as `ProcessClass::Vip` is NOT a
/// desktop compositor (`cfg.vip_desktop`) or a compositor-owned `glycin-*` image helper
/// - e.g. a running `always_vip` app or explicit boost.
pub fn has_non_desktop_vip(
    procs: &[ProcessSnapshot],
    classes: &HashMap<i32, ProcessClass>,
    cfg: &Config,
) -> bool {
    let vip_desktop_patterns: Vec<String> = cfg
        .vip_desktop
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let by_pid: HashMap<i32, &ProcessSnapshot> = procs.iter().map(|p| (p.pid, p)).collect();
    procs.iter().any(|p| {
        if classes.get(&p.pid) != Some(&ProcessClass::Vip) {
            return false;
        }
        if matches_name(p, &vip_desktop_patterns) {
            return false;
        }
        if let Some(host) = glycin_host_ancestor(p, &by_pid)
            && matches_name(host, &vip_desktop_patterns)
        {
            return false;
        }
        true
    })
}

/// Returns true when the system is in quiet idle ("Balanced Idle" / P-core sleep):
/// hands off keyboard/mouse, no heavy foreground media, no CLI PID boosts, not in Performance,
/// and no non-compositor VIP app (such as an `always_vip` workload) running.
pub fn is_idle_quiet(
    overlays: &RuntimeOverlays,
    effective: PowerProfile,
    procs: &[ProcessSnapshot],
    classes: &HashMap<i32, ProcessClass>,
    cfg: &Config,
) -> bool {
    overlays.user_input_idle
        && !overlays.idle_media_keep
        && overlays.boosted_pids.is_empty()
        && effective != PowerProfile::Performance
        && !has_non_desktop_vip(procs, classes, cfg)
}

impl RuntimeOverlays {
    pub fn is_focus_boost_active(&self) -> bool {
        !self.user_input_idle || self.idle_media_keep
    }

    pub fn effective_other_cpus(
        &self,
        profile: PowerProfile,
        on_ac: bool,
        idle_quiet: bool,
        cfg: &Config,
    ) -> CpuPool {
        resolve_other_cpus(profile, on_ac, idle_quiet, self.bg_pool_override, cfg)
    }

    pub fn effective_lpe_max_mhz(
        &self,
        profile: PowerProfile,
        on_ac: bool,
        idle_quiet: bool,
        cfg: &Config,
    ) -> u64 {
        resolve_lpe_max_mhz(profile, on_ac, idle_quiet, self.lpe_max_mhz_override, cfg)
    }

    pub fn clear_tuning_overrides(&mut self) {
        self.bg_pool_override = None;
        self.lpe_max_mhz_override = None;
        self.turbo_override = None;
    }

    /// Update the currently focused window, moving the prior window into the grace window.
    pub fn set_focus(&mut self, target: FocusTarget, now: Instant, grace: Duration) {
        self.focus_active = true;
        // Switching windows implies active human interaction
        self.user_input_idle = false;
        self.idle_media_keep = false;
        if self.current_focus.as_ref() == Some(&target) {
            return;
        }
        if let Some(prev) = self.current_focus.take() {
            if !grace.is_zero() {
                self.previous_focus = Some((prev, now + grace));
            }
        }
        if target.pid.is_some() || !target.tokens.is_empty() {
            self.current_focus = Some(target);
        }
    }

    pub fn set_input_idle(&mut self, idle: bool) {
        self.user_input_idle = idle;
        if !idle {
            self.idle_media_keep = false;
        }
    }

    pub fn is_bridge_vt(&self, vt: &str) -> bool {
        if self.focus_bridge_vts.contains(vt) {
            return true;
        }
        // Before a compositor focus bridge connects after startup, treat a display-manager
        // graphical session (GDM/SDDM/LightDM) as a bridge VT so GNOME does not accidentally
        // treat its whole session as a raw console VT during the first ~50ms.
        !self.focus_active
            && self
                .active_vt_session
                .as_ref()
                .is_some_and(|s| s.vt == vt && s.is_display_manager())
    }

    /// True when the currently displayed VT does NOT have a per-window compositor focus bridge
    /// (for example `tty3` bareland, `tty4..8` kmscon, `tty9` getty, or `tty10` gamescope).
    /// While active, `lapmode` automatically boosts all processes on that VT to P-cores and
    /// demotes hidden desktop windows on background VTs to LP-E.
    pub fn is_vt_focus_active(&self) -> bool {
        let Some(vt) = self.active_vt.as_deref() else {
            return false;
        };
        !self.is_bridge_vt(vt)
    }

    pub fn register_focus_bridge_vt(&mut self, vt: Option<String>, cfg: &Config) {
        if let Some(norm) = vt.as_deref().and_then(normalize_vt_name) {
            self.focus_bridge_vts.insert(norm);
        }
        self.recompute_vt_performance(cfg);
    }

    fn recompute_vt_performance(&mut self, cfg: &Config) {
        self.vt_performance_active = self.active_vt.as_deref().is_some_and(|v| {
            let is_bridge = self.is_bridge_vt(v);
            cfg.matches_performance_vt(v, is_bridge)
        });
    }

    pub fn focus_label(&self) -> Option<String> {
        if self.is_vt_focus_active()
            && let Some(vt) = self.active_vt.as_deref()
        {
            if let Some(desktop) = self
                .active_vt_session
                .as_ref()
                .and_then(|s| s.desktop.as_deref())
                .filter(|d| !d.is_empty())
            {
                return Some(format!("{vt}:{desktop}"));
            }
            return Some(vt.to_string());
        }
        self.current_focus.as_ref().map(FocusTarget::label)
    }

    /// Always-VIP patterns (excluding ephemeral focus tokens).
    pub fn always_vip_patterns(&self, cfg: &Config) -> Vec<String> {
        let mut set: BTreeSet<String> = cfg
            .always_vip
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        for r in &self.persisted.removed {
            set.remove(r);
        }
        for a in &self.persisted.added {
            set.insert(a.clone());
        }
        for r in &self.session_vip_removed {
            set.remove(r);
        }
        for a in &self.session_vip_added {
            set.insert(a.clone());
        }
        set.into_iter().collect()
    }

    /// Effective VIP pattern set for classification:
    /// - `always_vip` + persisted/session overrides
    /// - When a non-bridge VT is displayed on screen: active-VT processes are boosted directly
    ///   (hidden compositor windows from background VTs are NOT boosted)
    /// - When focus tracking is active on a bridge VT: currently focused window (+ grace-period previous window)
    /// - When focus tracking has NOT connected yet on a bridge VT: `fallback_vip`
    pub fn effective_vip_patterns(&self, cfg: &Config) -> Vec<String> {
        let mut set: BTreeSet<String> = self.always_vip_patterns(cfg).into_iter().collect();

        if self.is_vt_focus_active() {
            return set.into_iter().collect();
        }

        if self.focus_active {
            if self.is_focus_boost_active() {
                if let Some(cur) = &self.current_focus {
                    for t in &cur.tokens {
                        set.insert(t.clone());
                    }
                }
                if let Some((prev, _)) = &self.previous_focus {
                    for t in &prev.tokens {
                        set.insert(t.clone());
                    }
                }
            }
        } else if self.is_focus_boost_active() {
            for f in &cfg.fallback_vip {
                let norm = f.to_ascii_lowercase();
                if !self.persisted.removed.contains(&norm)
                    && !self.session_vip_removed.contains(&norm)
                {
                    set.insert(norm);
                }
            }
        }

        set.into_iter().collect()
    }

    pub fn focused_pids(&self) -> HashSet<i32> {
        let mut pids = HashSet::new();
        if !self.is_focus_boost_active() || self.is_vt_focus_active() {
            return pids;
        }
        if let Some(cur) = &self.current_focus
            && let Some(pid) = cur.pid
            && pid > 2
        {
            pids.insert(pid);
        }
        if let Some((prev, _)) = &self.previous_focus
            && let Some(pid) = prev.pid
            && pid > 2
        {
            pids.insert(pid);
        }
        pids
    }

    pub fn add_session_vip(&mut self, pattern: String) {
        self.session_vip_removed.remove(&pattern);
        self.session_vip_added.insert(pattern);
    }

    pub fn remove_session_vip(&mut self, pattern: String) {
        self.session_vip_added.remove(&pattern);
        self.session_vip_removed.insert(pattern);
    }

    pub fn set_turbo_seconds(&mut self, now: Instant, secs: u64) {
        if secs == 0 {
            self.turbo_until = None;
        } else {
            self.turbo_until = Some(now + Duration::from_secs(secs));
        }
    }

    pub fn turbo_remaining_secs(&self, now: Instant) -> u64 {
        match self.turbo_until {
            Some(until) if until > now => until.duration_since(now).as_secs().max(1),
            _ => 0,
        }
    }

    #[cfg(test)]
    pub fn update_active_vt(&mut self, vt: Option<String>, cfg: &Config) -> bool {
        self.update_active_vt_state(vt, None, cfg)
    }

    pub fn update_active_vt_state(
        &mut self,
        vt: Option<String>,
        session: Option<VtSessionInfo>,
        cfg: &Config,
    ) -> bool {
        let norm = vt.as_deref().and_then(normalize_vt_name);
        let prev_vt = self.active_vt.clone();
        let prev_session = self.active_vt_session.clone();
        let prev_perf = self.vt_performance_active;
        self.active_vt = norm;
        self.active_vt_session = session;
        self.recompute_vt_performance(cfg);
        self.active_vt != prev_vt
            || self.active_vt_session != prev_session
            || self.vt_performance_active != prev_perf
    }

    pub fn is_full_send_active(&self, now: Instant) -> bool {
        self.vt_performance_active
            || !self.full_lease_pids.is_empty()
            || self.turbo_remaining_secs(now) > 0
    }

    pub fn effective_profile(&self, base: PowerProfile, now: Instant) -> PowerProfile {
        if self.is_full_send_active(now) {
            PowerProfile::Performance
        } else {
            base
        }
    }

    /// Next deadline when an ephemeral timer (focus grace or turbo) will expire.
    pub fn next_deadline(&self) -> Option<Instant> {
        match (
            self.turbo_until,
            self.previous_focus.as_ref().map(|(_, t)| *t),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Prune expired timers and dead PIDs.
    pub fn prune(&mut self, now: Instant, live_pids: &HashSet<i32>) {
        if let Some(until) = self.turbo_until
            && now >= until
        {
            self.turbo_until = None;
        }
        if let Some((_, until)) = &self.previous_focus
            && now >= *until
        {
            self.previous_focus = None;
        }
        self.boosted_pids.retain(|pid| live_pids.contains(pid));
        self.full_lease_pids.retain(|pid| live_pids.contains(pid));
    }
}

pub fn tty_pts_minor(tty_nr: i32) -> Option<u32> {
    if tty_nr <= 0 {
        return None;
    }
    let dev = tty_nr as u32;
    let major = (dev >> 8) & 0xfff;
    // Linux Unix98 PTY slave major numbers are 136..=143
    if (136..=143).contains(&major) {
        let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
        Some(minor)
    } else {
        None
    }
}

/// Extract the Linux virtual console number (`1..=63` for `/dev/tty1`..`/dev/tty63`) from
/// `/proc/<pid>/stat` `tty_nr` (major 4, minor 1..=63).
pub fn tty_vt_number(tty_nr: i32) -> Option<u32> {
    if tty_nr <= 0 {
        return None;
    }
    let dev = tty_nr as u32;
    let major = (dev >> 8) & 0xfff;
    let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
    if major == 4 && (1..=63).contains(&minor) {
        Some(minor)
    } else {
        None
    }
}

/// Returns true if process `p` belongs to the currently displayed non-bridge VT
/// (via its `systemd-logind` session scope, `@ttyN.service` unit such as `kmsconvt@tty4.service`
/// or `getty@tty9.service`, session leader PID, or controlling virtual console `tty_nr`).
pub fn process_matches_active_vt(p: &ProcessSnapshot, overlays: &RuntimeOverlays) -> bool {
    if !overlays.is_vt_focus_active() || is_container_cgroup(&p.cgroup) {
        return false;
    }
    let Some(vt) = overlays.active_vt.as_deref() else {
        return false;
    };
    if let Some(sess) = &overlays.active_vt_session {
        if sess
            .leader_pid
            .is_some_and(|lpid| lpid > 2 && p.pid == lpid)
        {
            return true;
        }
        if let Some(scope) = sess.scope.as_deref()
            && !scope.is_empty()
            && cgroup_has_unit(&p.cgroup, scope)
        {
            return true;
        }
    }
    let unit_suffix = format!("@{vt}.service");
    if p.cgroup.split('/').any(|seg| {
        seg.eq_ignore_ascii_case(&unit_suffix) || seg.to_ascii_lowercase().ends_with(&unit_suffix)
    }) {
        return true;
    }
    if let Some(vt_num) = vt.strip_prefix("tty").and_then(|n| n.parse::<u32>().ok())
        && tty_vt_number(p.tty_nr) == Some(vt_num)
    {
        return true;
    }
    false
}

fn cgroup_has_unit(cgroup: &str, unit: &str) -> bool {
    let unit_low = unit.to_ascii_lowercase();
    cgroup
        .split('/')
        .any(|seg| seg.to_ascii_lowercase() == unit_low)
}

/// Generic consumption heuristic: while the user is not touching keyboard/mouse,
/// keep the focused app on P-cores ONLY if it is doing sustained rendering/decoding
/// (>= 25% of a CPU core) AND the GPU or audio playback is active (e.g. 4K video,
/// WebGL animation, or video call). Idle/reading apps (even browsers or terminals)
/// drop to LP-E so P-cores and L3 sleep at 0W.
pub fn should_keep_focused_while_idle(
    focused_cpu_pct: f64,
    gpu_active: bool,
    audio_playing: bool,
) -> bool {
    focused_cpu_pct >= 25.0 && (gpu_active || audio_playing)
}

/// Check if a process belongs to the currently focused window (or active non-bridge VT),
/// used for computing foreground CPU consumption even while demoted on idle.
pub fn process_matches_current_focus(p: &ProcessSnapshot, overlays: &RuntimeOverlays) -> bool {
    if overlays.is_vt_focus_active() {
        return process_matches_active_vt(p, overlays);
    }
    let Some(cur) = &overlays.current_focus else {
        return false;
    };
    if is_isolated_bg_cgroup(&p.cgroup) {
        return false;
    }
    if cur.pid.is_some_and(|pid| pid > 2 && p.pid == pid) {
        return true;
    }
    matches_vip(p, &cur.tokens)
}

pub fn is_focused_terminal(overlays: &RuntimeOverlays) -> bool {
    if overlays.is_vt_focus_active() {
        return false;
    }
    const TERMINAL_TOKENS: &[&str] = &[
        "kukka",
        "dev.kukka.kukka",
        "ghostty",
        "com.mitchellh.ghostty",
        "alacritty",
        "kitty",
        "wezterm",
        "ptyxis",
        "org.gnome.ptyxis",
        "gnome-terminal",
        "org.gnome.terminal",
        "konsole",
        "org.kde.konsole",
        "foot",
        "xfce4-terminal",
        "tilix",
        "terminator",
    ];
    let Some(cur) = &overlays.current_focus else {
        return false;
    };
    cur.tokens
        .iter()
        .any(|t| TERMINAL_TOKENS.iter().any(|term| t == term))
}

fn is_isolated_bg_cgroup(cgroup: &str) -> bool {
    let cg = cgroup.to_ascii_lowercase();
    cg.contains("libpod-")
        || cg.contains("docker-")
        || cg.contains("containerd-")
        || cg.ends_with("/container")
        || cg.contains("-spawn-")
}

fn leaf_cgroup_unit(cgroup: &str) -> &str {
    cgroup.rsplit('/').next().unwrap_or(cgroup)
}

fn is_desktop_app_scope(cgroup: &str) -> bool {
    if is_isolated_bg_cgroup(cgroup) {
        return false;
    }
    let low = cgroup.to_ascii_lowercase();
    if !low.contains("/app.slice/") {
        return false;
    }
    low.split('/')
        .any(|seg| seg.starts_with("app-") && seg.ends_with(".scope"))
}

fn is_fresh_desktop_app_launch(
    p: &ProcessSnapshot,
    by_pid: &HashMap<i32, &ProcessSnapshot>,
    uptime_ticks: u64,
    startup_boost_secs: u64,
) -> bool {
    if startup_boost_secs == 0 || !is_desktop_app_scope(&p.cgroup) {
        return false;
    }
    let threshold_ticks = startup_boost_secs.saturating_mul(100);
    if uptime_ticks.saturating_sub(p.starttime) >= threshold_ticks {
        return false;
    }
    // Reject workers/tabs spawned by an already-running background app in an app scope.
    let mut ppid = p.ppid;
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        let Some(parent) = by_pid.get(&ppid) else {
            break;
        };
        if is_desktop_app_scope(&parent.cgroup)
            && uptime_ticks.saturating_sub(parent.starttime) >= threshold_ticks
        {
            return false;
        }
        if parent.ppid == ppid {
            break;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    true
}

fn is_terminal_emulator(p: &ProcessSnapshot) -> bool {
    const TERMINALS: &[&str] = &[
        "kukka",
        "kukka-host-agent",
        "kukka-host-agen",
        "ghostty",
        "alacritty",
        "kitty",
        "wezterm-gui",
        "ptyxis",
        "gnome-terminal-",
        "gnome-terminal-server",
        "konsole",
        "foot",
        "xfce4-terminal",
        "tilix",
        "terminator",
        "urxvt",
        "xterm",
    ];
    let comm = p.comm.to_ascii_lowercase();
    let exe = p.exe_name.as_deref().map(|s| s.to_ascii_lowercase());
    TERMINALS
        .iter()
        .any(|t| comm == *t || exe.as_deref() == Some(*t))
}

fn is_focused_terminal_helper(p: &ProcessSnapshot, patterns: &[String]) -> bool {
    // Match helper daemons like `kukka-host-agent` when `kukka` is focused.
    let exe = p.exe_name.as_deref().map(|s| s.to_ascii_lowercase());
    let comm = p.comm.to_ascii_lowercase();
    patterns.iter().any(|pat| {
        if pat.len() < 3 || pat.contains('.') {
            return false;
        }
        let prefix = format!("{pat}-");
        exe.as_deref().is_some_and(|e| e.starts_with(&prefix)) || comm.starts_with(&prefix)
    })
}

fn is_container_cgroup(cgroup: &str) -> bool {
    let cg = cgroup.to_ascii_lowercase();
    cg.contains("libpod-")
        || cg.contains("docker-")
        || cg.contains("containerd-")
        || cg.ends_with("/container")
}

fn has_terminal_ancestor(mut ppid: i32, by_pid: &HashMap<i32, &ProcessSnapshot>) -> bool {
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        let Some(parent) = by_pid.get(&ppid) else {
            return false;
        };
        if is_terminal_emulator(parent) {
            return true;
        }
        if parent.ppid == ppid {
            return false;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    false
}

/// Pure, hardware-free classification of all processes in a snapshot.
pub fn classify_processes(
    procs: &[ProcessSnapshot],
    cfg: &Config,
    overlays: &RuntimeOverlays,
) -> HashMap<i32, ProcessClass> {
    let vip_patterns = overlays.effective_vip_patterns(cfg);
    let always_vip_patterns = overlays.always_vip_patterns(cfg);
    let focused_pids = overlays.focused_pids();
    let vip_desktop_patterns: Vec<String> = cfg
        .vip_desktop
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let exempt_patterns: Vec<String> = cfg.exempt.iter().map(|s| s.to_ascii_lowercase()).collect();
    let sys_bg_patterns: Vec<String> = cfg
        .managed_system_bg
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let by_pid: HashMap<i32, &ProcessSnapshot> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut explicit_boost_vip: HashSet<i32> = HashSet::new();
    let mut app_vip: HashSet<i32> = HashSet::new();
    let mut no_inherit_vip: HashSet<i32> = HashSet::new();
    let mut exempt: HashSet<i32> = HashSet::new();

    let terminal_focused = is_focused_terminal(overlays) && overlays.is_focus_boost_active();
    let vt_focus_boost = overlays.is_vt_focus_active() && overlays.is_focus_boost_active();

    for p in procs {
        if p.pid <= 2 || p.ppid == 2 || p.is_kernel_thread {
            exempt.insert(p.pid);
            continue;
        }
        // Explicit `lapmode -- <cmd>` PID boosts take precedence over everything and
        // inherit across different child executables (e.g. make -> cargo -> rustc).
        if overlays.boosted_pids.contains(&p.pid) {
            explicit_boost_vip.insert(p.pid);
            continue;
        }
        if matches_name(p, &exempt_patterns) {
            exempt.insert(p.pid);
            continue;
        }
        if matches_name(p, &vip_desktop_patterns) {
            no_inherit_vip.insert(p.pid);
            continue;
        }

        // Active-VT Focus-Follows-Power: when a non-bridge VT (e.g. bareland on tty3,
        // kmscon on tty4..8, getty on tty9, gamescope/Steam Deck on tty10) is on screen,
        // boost all non-container processes on that VT (and their non-container children)
        // while keeping hidden desktop apps and inactive VTs pinned to LP-E.
        if vt_focus_boost && process_matches_active_vt(p, overlays) {
            explicit_boost_vip.insert(p.pid);
            continue;
        }

        // When a terminal window is focused, boost the foreground process group on the exact
        // PTY where the user is actively typing (e.g. active `agy`, `nvim`, `zsh` pane),
        // while leaving inactive panes (`btop`, `ping`, idle tabs) and containers on LP-E.
        if terminal_focused
            && !is_container_cgroup(&p.cgroup)
            && p.pgrp > 0
            && p.pgrp == p.tpgid
            && tty_pts_minor(p.tty_nr).is_some_and(|m| overlays.active_pty_minors.contains(&m))
        {
            no_inherit_vip.insert(p.pid);
            continue;
        }

        // Boost focused terminal host-helper daemons (e.g. `kukka-host-agent`) without
        // propagating VIP to spawned child shells.
        if terminal_focused
            && !is_isolated_bg_cgroup(&p.cgroup)
            && is_focused_terminal_helper(p, &vip_patterns)
        {
            no_inherit_vip.insert(p.pid);
            continue;
        }

        // Explicit `always_vip` overrides match even inside terminal-spawned scopes
        // (still isolated from containers and still using same-exe inheritance only).
        if !is_container_cgroup(&p.cgroup)
            && !always_vip_patterns.is_empty()
            && matches_vip(p, &always_vip_patterns)
        {
            if is_terminal_emulator(p) {
                no_inherit_vip.insert(p.pid);
            } else {
                app_vip.insert(p.pid);
            }
            continue;
        }

        // Container workloads (libpod/docker), spawned terminal shell scopes (-spawn-), and
        // shells/commands running inside a terminal emulator never receive automatic focus VIP;
        // use `lapmode -- <cmd>` to boost them explicitly.
        if is_isolated_bg_cgroup(&p.cgroup) || has_terminal_ancestor(p.ppid, &by_pid) {
            continue;
        }
        if focused_pids.contains(&p.pid) || matches_vip(p, &vip_patterns) {
            if is_terminal_emulator(p) {
                no_inherit_vip.insert(p.pid);
            } else {
                app_vip.insert(p.pid);
            }
            continue;
        }

        // Cold-start P-core grace (`startup_boost_secs`) for freshly launched desktop apps
        // (`app-*.scope`), so opening an app from a launcher gets 4.5 GHz immediately even
        // before its window maps, without leaking to containers, background services, or old-app workers.
        if overlays.is_focus_boost_active()
            && let Some(uptime_ticks) = overlays.uptime_ticks
            && !matches_name(p, &sys_bg_patterns)
            && is_fresh_desktop_app_launch(p, &by_pid, uptime_ticks, cfg.startup_boost_secs)
        {
            no_inherit_vip.insert(p.pid);
        }
    }

    let mut result = HashMap::with_capacity(procs.len());
    for p in procs {
        if exempt.contains(&p.pid) {
            result.insert(p.pid, ProcessClass::Exempt);
            continue;
        }
        if explicit_boost_vip.contains(&p.pid)
            || app_vip.contains(&p.pid)
            || no_inherit_vip.contains(&p.pid)
        {
            result.insert(p.pid, ProcessClass::Vip);
            continue;
        }
        // 1. Explicit `lapmode -- <cmd>` boosts inherit across any child executable (not containers),
        //    even if an intermediate shell/TUI is also matched by active-PTY `no_inherit_vip`.
        // 2. Focus/app VIP inherits ONLY to descendants sharing the SAME executable (e.g. browser
        //    tabs / renderers), NEVER to external helper binaries or native messaging hosts
        //    (e.g. password-manager browser bridges, speech-dispatcher, crash helpers).
        // 3. Sandboxed `glycin-*` image encoders/decoders (spawned via `bwrap` by GNOME Shell's
        //    `Shell.Screenshot` or GTK4 VIP apps) inherit VIP from their host process so screenshots
        //    and image loads run on P-cores instead of fighting background builds on LP-E, while
        //    background `glycin-*` workers (e.g. `gnome-software.service`) stay on LP-E.
        let allow_inherit = !is_container_cgroup(&p.cgroup);
        let glycin_vip = allow_inherit
            && glycin_host_ancestor(p, &by_pid).is_some_and(|host| {
                explicit_boost_vip.contains(&host.pid)
                    || app_vip.contains(&host.pid)
                    || no_inherit_vip.contains(&host.pid)
            });
        if allow_inherit
            && (glycin_vip
                || has_explicit_boost_ancestor(p.ppid, &by_pid, &explicit_boost_vip, &exempt)
                || has_same_exe_vip_ancestor(p, &by_pid, &app_vip, &no_inherit_vip, &exempt))
        {
            result.insert(p.pid, ProcessClass::Vip);
            continue;
        }
        if is_managed_other(p, &sys_bg_patterns) {
            result.insert(p.pid, ProcessClass::Other);
        } else {
            result.insert(p.pid, ProcessClass::Exempt);
        }
    }

    result
}

fn matches_name(p: &ProcessSnapshot, patterns: &[String]) -> bool {
    let comm = p.comm.to_ascii_lowercase();
    let exe = p.exe_name.as_deref().map(|s| s.to_ascii_lowercase());
    patterns.iter().any(|pat| {
        comm == *pat
            || (pat.len() >= 15 && comm == pat[..15])
            || exe.as_deref() == Some(pat.as_str())
    })
}

fn matches_vip(p: &ProcessSnapshot, patterns: &[String]) -> bool {
    if matches_name(p, patterns) {
        return true;
    }
    // Match only against the leaf cgroup unit (e.g. `app-flatpak-com.slack.Slack-123.scope`),
    // NOT parent slices like `app-dev.kukka.Kukka.slice`, so spawned child scopes never inherit VIP.
    let leaf = leaf_cgroup_unit(&p.cgroup).to_ascii_lowercase();
    patterns
        .iter()
        .any(|pat| !pat.is_empty() && cgroup_contains_token(&leaf, pat))
}

fn cgroup_contains_token(cgroup: &str, pat: &str) -> bool {
    if pat.contains('.') {
        return cgroup.contains(pat);
    }
    for seg in cgroup.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if seg == pat {
            return true;
        }
    }
    false
}

fn has_same_exe_vip_ancestor(
    p: &ProcessSnapshot,
    by_pid: &HashMap<i32, &ProcessSnapshot>,
    app_vip: &HashSet<i32>,
    no_inherit: &HashSet<i32>,
    exempt: &HashSet<i32>,
) -> bool {
    let Some(my_exe) = p.exe_name.as_deref() else {
        return false;
    };
    let mut ppid = p.ppid;
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        if no_inherit.contains(&ppid) || exempt.contains(&ppid) {
            return false;
        }
        let Some(parent) = by_pid.get(&ppid) else {
            return false;
        };
        if app_vip.contains(&ppid) {
            return parent
                .exe_name
                .as_deref()
                .is_some_and(|pe| pe.eq_ignore_ascii_case(my_exe));
        }
        if parent.ppid == ppid {
            return false;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    false
}

fn has_explicit_boost_ancestor(
    mut ppid: i32,
    by_pid: &HashMap<i32, &ProcessSnapshot>,
    explicit_boost_vip: &HashSet<i32>,
    exempt: &HashSet<i32>,
) -> bool {
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        if explicit_boost_vip.contains(&ppid) {
            return true;
        }
        if exempt.contains(&ppid) {
            return false;
        }
        let Some(parent) = by_pid.get(&ppid) else {
            return false;
        };
        if parent.ppid == ppid {
            return false;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    false
}

fn is_managed_other(p: &ProcessSnapshot, sys_bg_patterns: &[String]) -> bool {
    if p.cgroup.contains("/user.slice/") {
        return true;
    }
    let comm = p.comm.to_ascii_lowercase();
    let exe = p.exe_name.as_deref().map(|s| s.to_ascii_lowercase());
    sys_bg_patterns.iter().any(|pat| {
        comm == *pat
            || comm.starts_with(pat)
            || exe
                .as_deref()
                .is_some_and(|e| e == pat || e.starts_with(pat))
    })
}

/// Desired ACPI `/sys/firmware/acpi/platform_profile` override when `lapmode` temporarily
/// escalates to `Performance` (e.g. active `performance_vts`, `lapmode turbo`, or `--full`).
/// Returns `Some("performance")` only while overriding a non-Performance base profile.
pub fn desired_platform_profile_override(
    base: PowerProfile,
    effective: PowerProfile,
) -> Option<&'static str> {
    if effective == PowerProfile::Performance && base != PowerProfile::Performance {
        Some("performance")
    } else {
        None
    }
}

/// Choose the ACPI `platform_profile` value to restore when exiting a temporary `Performance`
/// override. Returns `None` if the base profile itself is now `Performance`.
pub fn resolve_platform_profile_restore(
    base: PowerProfile,
    on_ac: bool,
    saved_profile: &str,
    saved_base: PowerProfile,
    saved_on_ac: bool,
    available_choices: &[String],
) -> Option<String> {
    if base == PowerProfile::Performance {
        return None;
    }
    if base == saved_base && on_ac == saved_on_ac {
        return Some(saved_profile.to_string());
    }
    let candidates: &[&str] = match base {
        PowerProfile::PowerSaver => &["low-power", "quiet", "cool", "balanced"],
        PowerProfile::Balanced if on_ac => &["balanced", "balanced-performance"],
        PowerProfile::Balanced => &["low-power", "quiet", "balanced"],
        PowerProfile::Performance => return None,
    };
    for &cand in candidates {
        if available_choices.iter().any(|c| c == cand) {
            return Some(cand.to_string());
        }
    }
    Some(saved_profile.to_string())
}

#[derive(Debug, Default)]
pub struct PolicyState {
    original_nice: HashMap<ThreadKey, i32>,
    last_applied: HashMap<ThreadKey, ThreadTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredSysfs {
    pub no_turbo: bool,
    pub per_cpu_epp: Vec<(usize, String)>,
    /// Optional per-CPU `scaling_max_freq` ceiling in kHz (`None` = uncapped hardware max).
    pub per_cpu_max_khz: Vec<(usize, Option<u64>)>,
}

impl PolicyState {
    pub fn desired_sysfs(
        profile: PowerProfile,
        on_ac: bool,
        idle_quiet: bool,
        lpe_max_mhz_override: Option<u64>,
        turbo_override: Option<bool>,
        cfg: &Config,
        topo: &CpuTopology,
    ) -> DesiredSysfs {
        let s = cfg.profile_settings_for(profile, on_ac);
        let eff_lpe_mhz =
            resolve_lpe_max_mhz(profile, on_ac, idle_quiet, lpe_max_mhz_override, cfg);
        let want_turbo = turbo_override.unwrap_or(s.turbo);
        let mut per_cpu_epp = Vec::with_capacity(topo.all_cpus.len());
        let mut per_cpu_max_khz = Vec::with_capacity(topo.all_cpus.len());
        for &cpu in &topo.all_cpus {
            let is_eff = topo.is_hybrid && topo.eff_cpus.contains(&cpu);
            let epp = if idle_quiet && profile != PowerProfile::Performance {
                // Nobody touching keyboard/mouse and no active media/CLI boost: let P-cores
                // glide down to 400 MHz and deep C-states immediately instead of holding 1200+ MHz.
                "power".to_string()
            } else if is_eff {
                s.e_core_epp.clone()
            } else {
                s.p_core_epp.clone()
            };
            let max_khz = if is_eff && eff_lpe_mhz > 0 {
                Some(eff_lpe_mhz.saturating_mul(1000))
            } else {
                None
            };
            per_cpu_epp.push((cpu, epp));
            per_cpu_max_khz.push((cpu, max_khz));
        }
        DesiredSysfs {
            no_turbo: !want_turbo || (idle_quiet && profile != PowerProfile::Performance),
            per_cpu_epp,
            per_cpu_max_khz,
        }
    }

    pub fn plan_thread(
        &mut self,
        key: ThreadKey,
        class: ProcessClass,
        current_nice: i32,
        profile: PowerProfile,
        on_ac: bool,
        idle_quiet: bool,
        bg_pool_override: Option<CpuPool>,
        cfg: &Config,
    ) -> Option<ThreadTarget> {
        let s = cfg.profile_settings_for(profile, on_ac);

        if class == ProcessClass::Exempt || profile == PowerProfile::Performance {
            if let Some(orig_nice) = self.original_nice.remove(&key) {
                self.last_applied.remove(&key);
                return Some(ThreadTarget {
                    cpu_pool: CpuPool::All,
                    uclamp_min: 0,
                    uclamp_max: 1024,
                    nice: Some(orig_nice),
                });
            }
            return None;
        }

        // Threads spawned by a boosted VIP app (or surviving a daemon restart) inherit `vip_nice`
        // (-5). Treat that as normal nice 0 so they are ALWAYS cleanly demoted when backgrounded,
        // while still leaving genuine high-priority audio/RT-adjacent threads (<= -10) untouched.
        let recorded_nice = if current_nice == s.vip_nice && s.vip_nice < 0 {
            0
        } else {
            current_nice
        };
        let orig_nice = *self.original_nice.entry(key).or_insert(recorded_nice);
        if class == ProcessClass::Other && orig_nice <= -10 {
            self.original_nice.remove(&key);
            self.last_applied.remove(&key);
            return None;
        }

        let target = match class {
            ProcessClass::Vip => {
                if idle_quiet {
                    // During quiet idle (compositor-only, no active input/media/always-VIP),
                    // park the compositor on the LP-E island (`CpuPool::Eff`) with uclamp_min=0
                    // so P-cores + L3 sleep in deep C10 while avoiding contention with e-1 BG.
                    // Wakes back to P-cores in <1 ms on the very first evdev input event.
                    ThreadTarget {
                        cpu_pool: CpuPool::Eff,
                        uclamp_min: 0,
                        uclamp_max: s.vip_uclamp_max,
                        nice: Some(orig_nice),
                    }
                } else {
                    let desired_nice = orig_nice.min(s.vip_nice);
                    ThreadTarget {
                        cpu_pool: s.vip_cpus,
                        uclamp_min: s.vip_uclamp_min,
                        uclamp_max: s.vip_uclamp_max,
                        nice: Some(desired_nice),
                    }
                }
            }
            ProcessClass::Other => {
                let desired_nice = orig_nice.max(s.other_nice);
                ThreadTarget {
                    cpu_pool: resolve_other_cpus(
                        profile,
                        on_ac,
                        idle_quiet,
                        bg_pool_override,
                        cfg,
                    ),
                    uclamp_min: s.other_uclamp_min,
                    uclamp_max: s.other_uclamp_max,
                    nice: Some(desired_nice),
                }
            }
            ProcessClass::Exempt => unreachable!(),
        };

        if self.last_applied.get(&key) == Some(&target) {
            return None;
        }
        self.last_applied.insert(key, target);
        Some(target)
    }

    pub fn retain_live(&mut self, live: &HashSet<ThreadKey>) {
        self.original_nice.retain(|k, _| live.contains(k));
        self.last_applied.retain(|k, _| live.contains(k));
    }

    pub fn drain_restore_all(&mut self) -> Vec<(ThreadKey, ThreadTarget)> {
        self.last_applied.clear();
        self.original_nice
            .drain()
            .map(|(key, orig_nice)| {
                (
                    key,
                    ThreadTarget {
                        cpu_pool: CpuPool::All,
                        uclamp_min: 0,
                        uclamp_max: 1024,
                        nice: Some(orig_nice),
                    },
                )
            })
            .collect()
    }

    pub fn tracked_count(&self) -> usize {
        self.original_nice.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::CpuInfo;

    fn sample_topo() -> CpuTopology {
        CpuTopology::from_infos(vec![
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
                id: 4,
                capacity: Some(682),
                max_freq_khz: Some(1600000),
            },
            CpuInfo {
                id: 5,
                capacity: Some(682),
                max_freq_khz: Some(1600000),
            },
        ])
    }

    fn mk_proc(
        pid: i32,
        ppid: i32,
        comm: &str,
        exe: Option<&str>,
        cgroup: &str,
    ) -> ProcessSnapshot {
        ProcessSnapshot {
            pid,
            ppid,
            pgrp: pid,
            tty_nr: 0,
            tpgid: -1,
            starttime: pid as u64,
            num_threads: 1,
            cpu_ticks: 0,
            comm: comm.into(),
            exe_name: exe.map(|s| s.into()),
            cgroup: cgroup.into(),
            is_kernel_thread: false,
        }
    }

    #[test]
    fn focus_follows_power_boosts_focused_and_demotes_background_after_grace() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        let t0 = Instant::now();
        let grace = Duration::from_secs(3);

        let procs = vec![
            mk_proc(
                100,
                1,
                "firefox",
                Some("firefox"),
                "0::/user.slice/user-1000.slice/session.slice/xdg-desktop-portal.service",
            ),
            mk_proc(
                101,
                100,
                "Isolated Web Co",
                Some("firefox"),
                "0::/user.slice/user-1000.slice/session.slice/xdg-desktop-portal.service",
            ),
            mk_proc(
                200,
                1,
                "powernote",
                Some("powernote"),
                "0::/user.slice/user-1000.slice/app.slice/app-gnome-powernote.scope",
            ),
        ];

        // Before focus bridge connects: fallback_vip keeps Firefox VIP, Powernote is Other
        let m0 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m0[&100], ProcessClass::Vip);
        assert_eq!(m0[&101], ProcessClass::Vip);
        assert_eq!(m0[&200], ProcessClass::Other);

        // User focuses Firefox -> Firefox is VIP, Powernote is Other
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["firefox".into()],
            },
            t0,
            grace,
        );
        let m1 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m1[&100], ProcessClass::Vip);
        assert_eq!(m1[&101], ProcessClass::Vip);
        assert_eq!(m1[&200], ProcessClass::Other);

        // User Cmd-Tabs to Powernote -> Powernote becomes VIP immediately; Firefox stays VIP during 3s grace
        let t1 = t0 + Duration::from_secs(1);
        ov.set_focus(
            FocusTarget {
                pid: Some(200),
                tokens: vec!["powernote".into()],
            },
            t1,
            grace,
        );
        let m2 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m2[&200], ProcessClass::Vip);
        assert_eq!(m2[&100], ProcessClass::Vip);

        // After 3s grace expires -> background Firefox tabs drop to LP-E (Other)!
        let t2 = t1 + Duration::from_secs(4);
        let live: HashSet<i32> = [100, 101, 200].into_iter().collect();
        ov.prune(t2, &live);
        let m3 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m3[&200], ProcessClass::Vip);
        assert_eq!(m3[&100], ProcessClass::Other);
        assert_eq!(m3[&101], ProcessClass::Other);
    }

    #[test]
    fn lapmode_run_client_pid_overrides_exempt_name() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.boosted_pids.insert(900);

        let procs = vec![
            mk_proc(
                800,
                1,
                "lapmode",
                Some("lapmode"),
                "0::/system.slice/lapmode.service",
            ),
            mk_proc(
                900,
                1,
                "lapmode",
                Some("lapmode"),
                "0::/user.slice/user-1000.slice/term.scope",
            ),
            mk_proc(
                901,
                900,
                "make",
                Some("make"),
                "0::/user.slice/user-1000.slice/term.scope",
            ),
        ];

        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&800], ProcessClass::Exempt);
        assert_eq!(map[&900], ProcessClass::Vip);
        assert_eq!(map[&901], ProcessClass::Vip);
    }

    #[test]
    fn turbo_timer_and_full_lease_override_effective_profile() {
        let mut ov = RuntimeOverlays::default();
        let t0 = Instant::now();
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, t0),
            PowerProfile::Balanced
        );

        ov.set_turbo_seconds(t0, 120);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, t0),
            PowerProfile::Performance
        );

        let t_later = t0 + Duration::from_secs(121);
        ov.prune(t_later, &HashSet::new());
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, t_later),
            PowerProfile::Balanced
        );

        ov.full_lease_pids.insert(888);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, t_later),
            PowerProfile::Performance
        );
        ov.prune(t_later, &HashSet::new());
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, t_later),
            PowerProfile::Balanced
        );
    }

    #[test]
    fn gnome_shell_is_vip_but_does_not_leak_vip_to_launched_apps() {
        let cfg = Config::default();
        let ov = RuntimeOverlays::default();
        let procs = vec![
            mk_proc(
                3225,
                1,
                "gnome-shell",
                Some("gnome-shell"),
                "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@wayland.service",
            ),
            mk_proc(
                544715,
                3225,
                "1password",
                Some("1password"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.onepassword.OnePassword-544715.scope",
            ),
        ];
        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&3225], ProcessClass::Vip);
        assert_eq!(map[&544715], ProcessClass::Other);
    }

    #[test]
    fn focused_terminal_boosts_ui_only_not_spawned_panes_btop_ping_or_containers() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(1267230),
                tokens: vec!["dev.kukka.kukka".into(), "kukka".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );

        ov.active_pty_minors.insert(21);

        // /dev/pts/21 => major 136 (0x88), minor 21 => (136 << 8) | 21 = 34837
        let pts21 = (136 << 8) | 21;
        let pts6 = (136 << 8) | 6;

        let mut active_agy = mk_proc(
            1058637,
            1058542,
            "agy",
            Some("agy"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-active.scope",
        );
        active_agy.tty_nr = pts21;
        active_agy.pgrp = 1058637;
        active_agy.tpgid = 1058637;

        let mut inactive_btop = mk_proc(
            984252,
            372127,
            "btop",
            Some("btop"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-dde8c4cc.scope",
        );
        inactive_btop.tty_nr = pts6;
        inactive_btop.pgrp = 984252;
        inactive_btop.tpgid = 984252;

        let procs = vec![
            mk_proc(
                1267230,
                1,
                "kukka",
                Some("kukka"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-dev.kukka.Kukka-2545999762.scope",
            ),
            mk_proc(
                1267253,
                1,
                "kukka-host-agen",
                Some("kukka-host-agent"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/flatpak-session-helper.service",
            ),
            active_agy,
            inactive_btop,
            mk_proc(
                531007,
                385405,
                "ping",
                Some("ping"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-8426ac4a.scope",
            ),
            mk_proc(
                1294291,
                1294013,
                "podman",
                Some("podman"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-c4b0d759.scope",
            ),
            mk_proc(
                1300271,
                1295557,
                "rustc",
                Some("rustc"),
                "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-357e81d8.scope/container",
            ),
            mk_proc(
                1267999,
                1267230,
                "zsh",
                Some("zsh"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-dev.kukka.Kukka-2545999762.scope",
            ),
        ];

        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&1267230], ProcessClass::Vip); // kukka UI
        assert_eq!(map[&1267253], ProcessClass::Vip); // kukka-host-agent PTY bridge
        assert_eq!(map[&1058637], ProcessClass::Vip); // active typed-in agy pane!
        assert_eq!(map[&984252], ProcessClass::Other); // inactive btop tab -> LP-E
        assert_eq!(map[&531007], ProcessClass::Other); // ping -> LP-E
        assert_eq!(map[&1294291], ProcessClass::Other); // podman -> LP-E
        assert_eq!(map[&1300271], ProcessClass::Other); // container rustc -> LP-E
        assert_eq!(map[&1267999], ProcessClass::Other); // idle child zsh -> LP-E
    }

    #[test]
    fn idle_user_demotes_quiet_focused_app_but_keeps_heavy_media_render() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["firefox".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );

        let procs = vec![
            mk_proc(
                100,
                1,
                "firefox",
                Some("firefox"),
                "0::/user.slice/ff.scope",
            ),
            mk_proc(
                101,
                100,
                "Isolated Web Co",
                Some("firefox"),
                "0::/user.slice/ff.scope",
            ),
        ];

        // Active user -> VIP on P-cores
        let m_active = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m_active[&100], ProcessClass::Vip);
        assert_eq!(m_active[&101], ProcessClass::Vip);

        // User stops touching keyboard/mouse while reading a static page (3% CPU, GPU idle)
        ov.set_input_idle(true);
        ov.idle_media_keep = should_keep_focused_while_idle(3.0, false, false);
        assert!(!ov.idle_media_keep);
        let m_idle_read = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m_idle_read[&100], ProcessClass::Other);
        assert_eq!(m_idle_read[&101], ProcessClass::Other);

        // User idle while watching heavy 4K video (38% CPU + GPU active + audio playing) -> kept on P-cores!
        ov.idle_media_keep = should_keep_focused_while_idle(38.0, true, true);
        assert!(ov.idle_media_keep);
        let m_idle_video = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m_idle_video[&100], ProcessClass::Vip);
        assert_eq!(m_idle_video[&101], ProcessClass::Vip);

        // Hardware-decoded light video (10% CPU) -> LP-E handles it easily!
        assert!(!should_keep_focused_while_idle(10.0, true, true));

        // Background JS spin with no GPU/audio -> demoted to LP-E!
        assert!(!should_keep_focused_while_idle(80.0, false, false));

        // User touches a key -> instant wake back to VIP!
        ov.set_input_idle(false);
        let m_wake = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m_wake[&100], ProcessClass::Vip);
    }

    #[test]
    fn focused_browser_does_not_leak_vip_to_external_native_messaging_helpers() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["firefox".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );

        let procs = vec![
            mk_proc(
                100,
                1,
                "firefox",
                Some("firefox"),
                "0::/user.slice/xdg-desktop-portal.service",
            ),
            // Same-exe tab process -> inherits VIP
            mk_proc(
                101,
                100,
                "Isolated Web Co",
                Some("firefox"),
                "0::/user.slice/xdg-desktop-portal.service",
            ),
            // External native messaging host / helper (different exe!) -> stays BG on LP-E
            mk_proc(
                102,
                100,
                "1Password-Brows",
                Some("1Password-BrowserSupport"),
                "0::/user.slice/xdg-desktop-portal.service",
            ),
            mk_proc(
                103,
                100,
                "crashhelper",
                Some("crashhelper"),
                "0::/user.slice/xdg-desktop-portal.service",
            ),
            mk_proc(
                104,
                100,
                "sd_espeak-ng",
                Some("sd_espeak-ng"),
                "0::/user.slice/xdg-desktop-portal.service",
            ),
        ];

        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&100], ProcessClass::Vip);
        assert_eq!(map[&101], ProcessClass::Vip);
        assert_eq!(map[&102], ProcessClass::Other);
        assert_eq!(map[&103], ProcessClass::Other);
        assert_eq!(map[&104], ProcessClass::Other);
    }

    #[test]
    fn state_machine_transitions_and_restores_cleanly() {
        let cfg = Config::default();
        let mut st = PolicyState::default();
        let vip = ThreadKey {
            tid: 100,
            starttime: 1,
        };
        let other = ThreadKey {
            tid: 400,
            starttime: 2,
        };

        let t_vip = st
            .plan_thread(
                vip,
                ProcessClass::Vip,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_vip.uclamp_min, 768);
        assert_eq!(t_vip.nice, Some(-5));

        let t_other = st
            .plan_thread(
                other,
                ProcessClass::Other,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_other.cpu_pool, CpuPool::EffHalf);
        assert_eq!(t_other.uclamp_max, 256);
        assert_eq!(t_other.nice, Some(15));

        // On AC power in Balanced, background unlocks all LP-E cores (`Eff`) at higher uclamp
        let t_other_ac = st
            .plan_thread(
                other,
                ProcessClass::Other,
                15,
                PowerProfile::Balanced,
                true,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_other_ac.cpu_pool, CpuPool::Eff);
        assert_eq!(t_other_ac.uclamp_max, 512);
        assert_eq!(t_other_ac.nice, Some(10));

        // Live BG pool override moves BG thread immediately without changing profile
        let t_other_1 = st
            .plan_thread(
                other,
                ProcessClass::Other,
                10,
                PowerProfile::Balanced,
                true,
                false,
                Some(CpuPool::EffSingle),
                &cfg,
            )
            .unwrap();
        assert_eq!(t_other_1.cpu_pool, CpuPool::EffSingle);

        let r_vip = st
            .plan_thread(
                vip,
                ProcessClass::Vip,
                -5,
                PowerProfile::Performance,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(r_vip.nice, Some(0));
        let r_other = st
            .plan_thread(
                other,
                ProcessClass::Other,
                15,
                PowerProfile::Performance,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(r_other.cpu_pool, CpuPool::All);
        assert_eq!(r_other.nice, Some(0));
        assert_eq!(st.tracked_count(), 0);
    }

    #[test]
    fn bg_thread_inheriting_vip_nice_is_still_demoted_while_rt_audio_stays_untouched() {
        let cfg = Config::default();
        let mut st = PolicyState::default();
        let leaked_tab = ThreadKey {
            tid: 500,
            starttime: 10,
        };
        let audio_thread = ThreadKey {
            tid: 600,
            starttime: 20,
        };

        // A child thread spawned while its parent had vip_nice = -5 must still demote to LP-E!
        let t_tab = st
            .plan_thread(
                leaked_tab,
                ProcessClass::Other,
                -5,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .expect("previously VIP -5 thread must be demoted when backgrounded");
        assert_eq!(t_tab.cpu_pool, CpuPool::EffHalf);
        assert_eq!(t_tab.uclamp_min, 0);
        assert_eq!(t_tab.uclamp_max, 256);
        assert_eq!(t_tab.nice, Some(15));

        // Genuine high-priority audio thread (nice -11) stays untouched
        assert!(
            st.plan_thread(
                audio_thread,
                ProcessClass::Other,
                -11,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg
            )
            .is_none()
        );
    }

    #[test]
    fn desired_sysfs_and_compositor_uclamp_relax_during_idle_quiet() {
        let cfg = Config::default();
        let topo = sample_topo();
        let sys_bal = PolicyState::desired_sysfs(
            PowerProfile::Balanced,
            false,
            false,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(!sys_bal.no_turbo);
        assert_eq!(
            sys_bal.per_cpu_epp,
            vec![
                (0, "balance_performance".into()),
                (1, "balance_performance".into()),
                (4, "power".into()),
                (5, "power".into()),
            ]
        );
        assert_eq!(
            sys_bal.per_cpu_max_khz,
            vec![
                (0, None),
                (1, None),
                (4, Some(1_600_000)),
                (5, Some(1_600_000)),
            ]
        );

        let sys_bal_ac = PolicyState::desired_sysfs(
            PowerProfile::Balanced,
            true,
            false,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(!sys_bal_ac.no_turbo);
        assert_eq!(
            sys_bal_ac.per_cpu_epp,
            vec![
                (0, "balance_performance".into()),
                (1, "balance_performance".into()),
                (4, "balance_power".into()),
                (5, "balance_power".into()),
            ]
        );
        assert_eq!(
            sys_bal_ac.per_cpu_max_khz,
            vec![
                (0, None),
                (1, None),
                (4, Some(2_400_000)),
                (5, Some(2_400_000)),
            ]
        );

        let sys_override = PolicyState::desired_sysfs(
            PowerProfile::Balanced,
            false,
            false,
            Some(1300),
            Some(false),
            &cfg,
            &topo,
        );
        assert!(sys_override.no_turbo);
        assert_eq!(
            sys_override.per_cpu_max_khz,
            vec![
                (0, None),
                (1, None),
                (4, Some(1_300_000)),
                (5, Some(1_300_000)),
            ]
        );

        let sys_idle = PolicyState::desired_sysfs(
            PowerProfile::Balanced,
            false,
            true,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(sys_idle.no_turbo);
        assert_eq!(
            sys_idle.per_cpu_epp,
            vec![
                (0, "power".into()),
                (1, "power".into()),
                (4, "power".into()),
                (5, "power".into()),
            ]
        );
        assert_eq!(
            sys_idle.per_cpu_max_khz,
            vec![
                (0, None),
                (1, None),
                (4, Some(1_000_000)),
                (5, Some(1_000_000)),
            ]
        );

        // On AC during idle_quiet: turbo off + power EPP, but LP-E keeps AC 2400 MHz cap
        let sys_idle_ac = PolicyState::desired_sysfs(
            PowerProfile::Balanced,
            true,
            true,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(sys_idle_ac.no_turbo);
        assert_eq!(
            sys_idle_ac.per_cpu_max_khz,
            vec![
                (0, None),
                (1, None),
                (4, Some(2_400_000)),
                (5, Some(2_400_000)),
            ]
        );

        // Compositor VIP thread parks on LP-E (`CpuPool::Eff`) with uclamp_min=0 during idle_quiet
        // so P-cores + L3 sleep in C10 without competing with e-1 background threads.
        let mut st = PolicyState::default();
        let comp = ThreadKey {
            tid: 700,
            starttime: 30,
        };
        let bg = ThreadKey {
            tid: 701,
            starttime: 31,
        };
        let t_active = st
            .plan_thread(
                comp,
                ProcessClass::Vip,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_active.cpu_pool, CpuPool::All);
        assert_eq!(t_active.uclamp_min, 768);
        let bg_active = st
            .plan_thread(
                bg,
                ProcessClass::Other,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bg_active.cpu_pool, CpuPool::EffHalf);

        let t_idle = st
            .plan_thread(
                comp,
                ProcessClass::Vip,
                -5,
                PowerProfile::Balanced,
                false,
                true,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_idle.cpu_pool, CpuPool::Eff);
        assert_eq!(t_idle.uclamp_min, 0);
        assert_eq!(t_idle.nice, Some(0));

        // Background drops automatically from e-half -> e-1 on battery during idle_quiet
        let bg_idle = st
            .plan_thread(
                bg,
                ProcessClass::Other,
                15,
                PowerProfile::Balanced,
                false,
                true,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bg_idle.cpu_pool, CpuPool::EffSingle);

        // On AC during idle_quiet, background stays on full LP-E (`CpuPool::Eff`)
        let bg_idle_ac = st
            .plan_thread(
                bg,
                ProcessClass::Other,
                15,
                PowerProfile::Balanced,
                true,
                true,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bg_idle_ac.cpu_pool, CpuPool::Eff);

        // Manual BG pool override takes precedence even during battery idle_quiet
        let bg_idle_override = st
            .plan_thread(
                bg,
                ProcessClass::Other,
                15,
                PowerProfile::Balanced,
                false,
                true,
                Some(CpuPool::Eff),
                &cfg,
            )
            .unwrap();
        assert_eq!(bg_idle_override.cpu_pool, CpuPool::Eff);

        // Wakeup restores compositor to P-cores and background to e-half on battery
        let t_wake = st
            .plan_thread(
                comp,
                ProcessClass::Vip,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_wake.cpu_pool, CpuPool::All);
        assert_eq!(t_wake.uclamp_min, 768);
        assert_eq!(t_wake.nice, Some(-5));
        let bg_wake = st
            .plan_thread(
                bg,
                ProcessClass::Other,
                15,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bg_wake.cpu_pool, CpuPool::EffHalf);

        let sys_eco = PolicyState::desired_sysfs(
            PowerProfile::PowerSaver,
            false,
            false,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(sys_eco.no_turbo);
        assert_eq!(
            sys_eco.per_cpu_max_khz,
            vec![
                (0, None),
                (1, None),
                (4, Some(1_000_000)),
                (5, Some(1_000_000)),
            ]
        );

        let sys_eco_turbo = PolicyState::desired_sysfs(
            PowerProfile::PowerSaver,
            false,
            false,
            None,
            Some(true),
            &cfg,
            &topo,
        );
        assert!(!sys_eco_turbo.no_turbo);

        let sys_perf = PolicyState::desired_sysfs(
            PowerProfile::Performance,
            true,
            false,
            Some(1000),
            None,
            &cfg,
            &topo,
        );
        assert!(!sys_perf.no_turbo);
        assert_eq!(
            sys_perf.per_cpu_max_khz,
            vec![(0, None), (1, None), (4, None), (5, None)]
        );
    }

    #[test]
    fn lapmode_run_boosts_only_that_one_cli_session_and_its_builds_not_sibling_tabs() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["dev.kukka.kukka".into(), "kukka".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );
        ov.active_pty_minors.insert(1);
        // User launched ONLY session #1 with `lapmode -- myagent` (PID 200)
        ov.boosted_pids.insert(200);

        let tty1 = (136 << 8) | 1;
        let tty2 = (136 << 8) | 2;
        let procs = vec![
            ProcessSnapshot {
                pid: 100,
                ppid: 1,
                pgrp: 100,
                tty_nr: 0,
                tpgid: -1,
                starttime: 1,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "kukka".into(),
                exe_name: Some("kukka".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-dev.kukka.Kukka.slice/kukka.scope".into(),
                is_kernel_thread: false,
            },
            // Session #1 wrapped with `lapmode -- myagent` on active pts/1
            ProcessSnapshot {
                pid: 200,
                ppid: 100,
                pgrp: 200,
                tty_nr: tty1,
                tpgid: 201,
                starttime: 2,
                num_threads: 1,
                cpu_ticks: 0,
                comm: "lapmode".into(),
                exe_name: Some("lapmode".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-1.scope".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 201,
                ppid: 200,
                pgrp: 201,
                tty_nr: tty1,
                tpgid: 201,
                starttime: 3,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "myagent".into(),
                exe_name: Some("myagent".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-1.scope".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 202,
                ppid: 201,
                pgrp: 202,
                tty_nr: 0,
                tpgid: -1,
                starttime: 4,
                num_threads: 8,
                cpu_ticks: 0,
                comm: "rustc".into(),
                exe_name: Some("rustc".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-1.scope".into(),
                is_kernel_thread: false,
            },
            // Sibling session #2 (NOT wrapped with `lapmode --`) on inactive pts/2
            ProcessSnapshot {
                pid: 301,
                ppid: 100,
                pgrp: 301,
                tty_nr: tty2,
                tpgid: 301,
                starttime: 5,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "myagent".into(),
                exe_name: Some("myagent".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-2.scope".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 302,
                ppid: 301,
                pgrp: 302,
                tty_nr: 0,
                tpgid: -1,
                starttime: 6,
                num_threads: 8,
                cpu_ticks: 0,
                comm: "rustc".into(),
                exe_name: Some("rustc".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-2.scope".into(),
                is_kernel_thread: false,
            },
        ];

        let classes = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes.get(&200), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&201), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&202), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&301), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&302), Some(&ProcessClass::Other));
    }

    #[test]
    fn cold_start_boosts_fresh_desktop_app_for_10s_not_containers_services_or_old_app_workers() {
        let cfg = Config::default();
        assert_eq!(cfg.startup_boost_secs, 10);
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(10),
                tokens: vec!["dev.kukka.kukka".into(), "kukka".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );
        // System uptime = 1000.0s (100_000 ticks)
        ov.uptime_ticks = Some(100_000);

        let procs = vec![
            // Freshly launched desktop app (age = 3s < 10s) -> must get cold-start VIP!
            ProcessSnapshot {
                pid: 100,
                ppid: 1,
                pgrp: 100,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_700,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "libreoffice".into(),
                exe_name: Some("soffice.bin".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-libreoffice-100.scope".into(),
                is_kernel_thread: false,
            },
            // Fresh child of the freshly launched app (age = 2s < 10s) -> also VIP!
            ProcessSnapshot {
                pid: 101,
                ppid: 100,
                pgrp: 100,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_800,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "oosplash".into(),
                exe_name: Some("oosplash".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-libreoffice-100.scope".into(),
                is_kernel_thread: false,
            },
            // Old background Firefox (age = 500s >= 10s) spawning a fresh tab (age = 2s) -> must stay BG!
            ProcessSnapshot {
                pid: 200,
                ppid: 1,
                pgrp: 200,
                tty_nr: 0,
                tpgid: -1,
                starttime: 50_000,
                num_threads: 8,
                cpu_ticks: 0,
                comm: "firefox".into(),
                exe_name: Some("firefox".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.mozilla.firefox-200.scope".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 201,
                ppid: 200,
                pgrp: 200,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_800,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "Web Content".into(),
                exe_name: Some("firefox".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.mozilla.firefox-200.scope/201".into(),
                is_kernel_thread: false,
            },
            // Fresh rustc inside a Podman container (age = 1s) -> must stay BG!
            ProcessSnapshot {
                pid: 300,
                ppid: 1,
                pgrp: 300,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "rustc".into(),
                exe_name: Some("rustc".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abc.scope/container".into(),
                is_kernel_thread: false,
            },
            // Fresh background service worker (gnome-software.service, age = 1s) -> must stay BG!
            ProcessSnapshot {
                pid: 400,
                ppid: 1,
                pgrp: 400,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "glycin-image-rs".into(),
                exe_name: Some("glycin-image-rs".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/gnome-software.service".into(),
                is_kernel_thread: false,
            },
        ];

        let classes = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes.get(&100), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&101), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&200), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&201), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&300), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&400), Some(&ProcessClass::Other));

        // 11 seconds later -> cold-start window expires and un-focused app drops to BG
        ov.uptime_ticks = Some(101_100);
        let classes_after = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes_after.get(&100), Some(&ProcessClass::Other));
        assert_eq!(classes_after.get(&101), Some(&ProcessClass::Other));
    }

    #[test]
    fn performance_vt_escalates_to_performance_and_reverts_on_switch_away() {
        let mut cfg = Config::default();
        cfg.performance_vts = vec!["tty10".into()];
        let mut ov = RuntimeOverlays::default();
        let now = Instant::now();

        // Normal GNOME session on tty2 -> stays on base profile
        assert!(ov.update_active_vt(Some("tty2".into()), &cfg));
        assert!(!ov.vt_performance_active);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, now),
            PowerProfile::Balanced
        );
        assert_eq!(
            ov.effective_profile(PowerProfile::PowerSaver, now),
            PowerProfile::PowerSaver
        );

        // Switch to VT10 (Steam Deck / gamescope) -> immediate Performance even when input is idle
        ov.set_input_idle(true);
        assert!(ov.update_active_vt(Some("tty10".into()), &cfg));
        assert!(ov.vt_performance_active);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, now),
            PowerProfile::Performance
        );
        assert_eq!(
            ov.effective_profile(PowerProfile::PowerSaver, now),
            PowerProfile::Performance
        );

        let topo = sample_topo();
        let sys_vt10 = PolicyState::desired_sysfs(
            ov.effective_profile(PowerProfile::Balanced, now),
            false,
            false,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(!sys_vt10.no_turbo);
        assert!(
            sys_vt10
                .per_cpu_epp
                .iter()
                .all(|(_, epp)| epp == "performance")
        );
        assert!(
            sys_vt10
                .per_cpu_max_khz
                .iter()
                .all(|(_, max)| max.is_none())
        );

        // Switch back to GNOME on tty2 -> immediately reverts to base profile
        assert!(ov.update_active_vt(Some("tty2".into()), &cfg));
        assert!(!ov.vt_performance_active);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, now),
            PowerProfile::Balanced
        );

        // Wildcard performance_vts = ["*"] escalates any non-bridge VT while keeping GNOME bridge Balanced
        cfg.performance_vts = vec!["*".into()];
        ov.focus_active = true;
        ov.register_focus_bridge_vt(Some("tty2".into()), &cfg);
        assert!(!ov.vt_performance_active);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, now),
            PowerProfile::Balanced
        );

        ov.update_active_vt(Some("tty3".into()), &cfg);
        assert!(ov.vt_performance_active);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, now),
            PowerProfile::Performance
        );

        ov.update_active_vt(Some("tty2".into()), &cfg);
        assert!(!ov.vt_performance_active);
        assert_eq!(
            ov.effective_profile(PowerProfile::Balanced, now),
            PowerProfile::Balanced
        );
    }

    #[test]
    fn active_vt_focus_follows_power_boosts_foreground_vt_and_demotes_hidden_gnome_and_other_vts() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        let now = Instant::now();

        // GNOME focus bridge on tty2 reports Firefox focused
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["firefox".into()],
            },
            now,
            Duration::from_secs(3),
        );
        ov.register_focus_bridge_vt(Some("tty2".into()), &cfg);

        let tty2_sess = VtSessionInfo {
            vt: "tty2".into(),
            uid: Some(1000),
            scope: Some("session-6.scope".into()),
            desktop: None,
            service: Some("gdm-password".into()),
            session_type: Some("wayland".into()),
            leader_pid: Some(2940),
        };
        let tty3_sess = VtSessionInfo {
            vt: "tty3".into(),
            uid: Some(1000),
            scope: Some("session-302.scope".into()),
            desktop: Some("bareland".into()),
            service: Some("login".into()),
            session_type: Some("wayland".into()),
            leader_pid: Some(28951),
        };
        let tty10_sess = VtSessionInfo {
            vt: "tty10".into(),
            uid: Some(1000),
            scope: Some("session-305.scope".into()),
            desktop: Some("gamescope".into()),
            service: Some("login".into()),
            session_type: Some("wayland".into()),
            leader_pid: Some(82882),
        };

        let mut tty9_shell = mk_proc(
            901,
            900,
            "zsh",
            Some("zsh"),
            "0::/user.slice/user-1000.slice/session-900.scope",
        );
        tty9_shell.tty_nr = (4 << 8) | 9; // /dev/tty9

        let procs = vec![
            // GNOME Firefox on tty2
            mk_proc(
                100,
                1,
                "firefox",
                Some("firefox"),
                "0::/user.slice/user-1000.slice/app.slice/app-firefox.scope",
            ),
            // bareland + kukka + zsh + agy on tty3
            mk_proc(
                28951,
                1,
                "bareland",
                Some("bareland"),
                "0::/user.slice/user-1000.slice/session-302.scope",
            ),
            mk_proc(
                29032,
                28951,
                "kukka",
                Some("kukka"),
                "0::/user.slice/user-1000.slice/session-302.scope",
            ),
            mk_proc(
                29059,
                29032,
                "zsh",
                Some("zsh"),
                "0::/user.slice/user-1000.slice/session-302.scope",
            ),
            mk_proc(
                50158,
                29059,
                "agy",
                Some("agy"),
                "0::/user.slice/user-1000.slice/session-302.scope",
            ),
            // Container spawned from tty3 -> stays isolated on LP-E
            mk_proc(
                50999,
                29059,
                "rustc",
                Some("rustc"),
                "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abc.scope/container",
            ),
            // kmscon + logged-in shell on tty4
            mk_proc(
                400,
                1,
                "kmscon",
                Some("kmscon"),
                "0::/system.slice/system-kmsconvt.slice/kmsconvt@tty4.service",
            ),
            mk_proc(
                401,
                400,
                "login",
                Some("login"),
                "0::/system.slice/system-kmsconvt.slice/kmsconvt@tty4.service",
            ),
            mk_proc(
                402,
                401,
                "zsh",
                Some("zsh"),
                "0::/user.slice/user-1000.slice/session-400.scope",
            ),
            // tty9 shell via tty_nr
            tty9_shell,
            // Steam Deck / gamescope on tty10
            mk_proc(
                82882,
                1,
                "gamescope-vt10",
                Some("gamescope-vt10"),
                "0::/user.slice/user-1000.slice/session-305.scope",
            ),
            mk_proc(
                107593,
                82882,
                "gamescope-wl",
                Some("gamescope"),
                "0::/user.slice/user-1000.slice/session-305.scope",
            ),
            mk_proc(
                115046,
                107593,
                "steam",
                Some("steam"),
                "0::/user.slice/user-1000.slice/session-305.scope",
            ),
        ];

        // 1. On tty2 (GNOME): Firefox is VIP; tty3, tty4, tty9, tty10 are all BG/LP-E
        ov.update_active_vt_state(Some("tty2".into()), Some(tty2_sess.clone()), &cfg);
        assert!(!ov.is_vt_focus_active());
        let m2 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m2[&100], ProcessClass::Vip);
        assert_eq!(m2[&28951], ProcessClass::Other);
        assert_eq!(m2[&50158], ProcessClass::Other);
        assert_eq!(m2[&115046], ProcessClass::Other);

        // 2. Switch to tty3 (bareland): tty3 tree gets VIP, hidden GNOME Firefox + tty10 steam drop to LP-E!
        ov.update_active_vt_state(Some("tty3".into()), Some(tty3_sess), &cfg);
        assert!(ov.is_vt_focus_active());
        assert_eq!(ov.focus_label().as_deref(), Some("tty3:bareland"));
        let m3 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m3[&100], ProcessClass::Other);
        assert_eq!(m3[&28951], ProcessClass::Vip);
        assert_eq!(m3[&29032], ProcessClass::Vip);
        assert_eq!(m3[&29059], ProcessClass::Vip);
        assert_eq!(m3[&50158], ProcessClass::Vip);
        assert_eq!(m3[&50999], ProcessClass::Other); // container stays LP-E
        assert_eq!(m3[&115046], ProcessClass::Other);

        // 3. Switch to tty4 (kmscon): kmscon + login + child zsh in session-400.scope all get VIP!
        ov.update_active_vt_state(Some("tty4".into()), None, &cfg);
        assert_eq!(ov.focus_label().as_deref(), Some("tty4"));
        let m4 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m4[&400], ProcessClass::Vip);
        assert_eq!(m4[&401], ProcessClass::Vip);
        assert_eq!(m4[&402], ProcessClass::Vip);
        assert_eq!(m4[&100], ProcessClass::Other);
        assert_eq!(m4[&28951], ProcessClass::Other);

        // 4. Switch to tty9 (raw tty_nr): tty9 shell gets VIP!
        ov.update_active_vt_state(Some("tty9".into()), None, &cfg);
        let m9 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m9[&901], ProcessClass::Vip);
        assert_eq!(m9[&100], ProcessClass::Other);

        // 5. Switch to tty10 (Steam Deck / gamescope): gamescope + steam get VIP; tty2/tty3 drop to LP-E!
        ov.update_active_vt_state(Some("tty10".into()), Some(tty10_sess), &cfg);
        assert_eq!(ov.focus_label().as_deref(), Some("tty10:gamescope"));
        let m10 = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m10[&82882], ProcessClass::Vip);
        assert_eq!(m10[&107593], ProcessClass::Vip);
        assert_eq!(m10[&115046], ProcessClass::Vip);
        assert_eq!(m10[&100], ProcessClass::Other);
        assert_eq!(m10[&28951], ProcessClass::Other);

        // 6. Switch back to tty2 (GNOME): Firefox immediately regains VIP!
        ov.update_active_vt_state(Some("tty2".into()), Some(tty2_sess), &cfg);
        let m2_back = classify_processes(&procs, &cfg, &ov);
        assert_eq!(m2_back[&100], ProcessClass::Vip);
        assert_eq!(m2_back[&115046], ProcessClass::Other);
    }

    #[test]
    fn platform_profile_override_and_restore_handle_ac_and_base_changes() {
        let choices = vec![
            "low-power".to_string(),
            "balanced".to_string(),
            "performance".to_string(),
        ];

        assert_eq!(
            desired_platform_profile_override(PowerProfile::Balanced, PowerProfile::Performance),
            Some("performance")
        );
        assert_eq!(
            desired_platform_profile_override(PowerProfile::Performance, PowerProfile::Performance),
            None
        );
        assert_eq!(
            desired_platform_profile_override(PowerProfile::Balanced, PowerProfile::Balanced),
            None
        );

        // Same base and AC state -> restores exact saved platform profile
        assert_eq!(
            resolve_platform_profile_restore(
                PowerProfile::Balanced,
                false,
                "low-power",
                PowerProfile::Balanced,
                false,
                &choices
            )
            .as_deref(),
            Some("low-power")
        );

        // Plugged into AC while on VT10 -> restores "balanced" instead of stale "low-power"
        assert_eq!(
            resolve_platform_profile_restore(
                PowerProfile::Balanced,
                true,
                "low-power",
                PowerProfile::Balanced,
                false,
                &choices
            )
            .as_deref(),
            Some("balanced")
        );

        // Unplugged AC while on VT10 -> restores "low-power"
        assert_eq!(
            resolve_platform_profile_restore(
                PowerProfile::Balanced,
                false,
                "balanced",
                PowerProfile::Balanced,
                true,
                &choices
            )
            .as_deref(),
            Some("low-power")
        );

        // Base profile itself switched to Performance -> do not revert
        assert_eq!(
            resolve_platform_profile_restore(
                PowerProfile::Performance,
                true,
                "balanced",
                PowerProfile::Balanced,
                true,
                &choices
            ),
            None
        );
    }

    #[test]
    fn idle_quiet_respects_always_vip_and_lower_lpe_cap() {
        let mut cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["firefox".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );
        ov.set_input_idle(true);

        let procs = vec![
            mk_proc(
                10,
                1,
                "gnome-shell",
                Some("gnome-shell"),
                "0::/user.slice/user-1000.slice/session.slice/org.gnome.Shell@wayland.service",
            ),
            mk_proc(
                100,
                1,
                "firefox",
                Some("firefox"),
                "0::/user.slice/user-1000.slice/app.slice/app-firefox.scope",
            ),
            mk_proc(
                200,
                1,
                "obs",
                Some("obs"),
                "0::/user.slice/user-1000.slice/app.slice/app-obs.scope",
            ),
        ];

        // Normal idle: only compositor (gnome-shell) is VIP -> idle_quiet is true
        let classes_normal = classify_processes(&procs, &cfg, &ov);
        assert!(is_idle_quiet(
            &ov,
            PowerProfile::Balanced,
            &procs,
            &classes_normal,
            &cfg
        ));

        // User explicitly pinned `obs` as always_vip -> idle_quiet stays false so obs keeps P-cores
        ov.add_session_vip("obs".into());
        let classes_always = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes_always[&200], ProcessClass::Vip);
        assert!(!is_idle_quiet(
            &ov,
            PowerProfile::Balanced,
            &procs,
            &classes_always,
            &cfg
        ));

        // If configured e_core_max_freq_mhz is already lower than 1000 (e.g. 800), never raise it
        cfg.balanced.e_core_max_freq_mhz = 800;
        assert_eq!(
            resolve_lpe_max_mhz(PowerProfile::Balanced, false, true, None, &cfg),
            800
        );
        // If configured is 0 (uncapped), battery idle_quiet caps to 1000 MHz
        cfg.balanced.e_core_max_freq_mhz = 0;
        assert_eq!(
            resolve_lpe_max_mhz(PowerProfile::Balanced, false, true, None, &cfg),
            IDLE_QUIET_BATTERY_LPE_MAX_MHZ
        );
        // Manual LPE override wins over idle_quiet
        assert_eq!(
            resolve_lpe_max_mhz(PowerProfile::Balanced, false, true, Some(1600), &cfg),
            1600
        );
    }

    #[test]
    fn glycin_helpers_inherit_vip_from_gnome_shell_and_focused_apps_not_bg_services() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(500),
                tokens: vec!["loupe".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );

        let procs = vec![
            // gnome-shell (vip_desktop) -> bwrap -> bwrap -> glycin-image-rs (screenshot encoder)
            mk_proc(
                3531,
                1,
                "gnome-shell",
                Some("gnome-shell"),
                "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service",
            ),
            mk_proc(
                17424,
                3531,
                "bwrap",
                Some("bwrap"),
                "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service",
            ),
            mk_proc(
                17425,
                17424,
                "bwrap",
                Some("bwrap"),
                "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service",
            ),
            mk_proc(
                17426,
                17425,
                "glycin-image-rs",
                Some("glycin-image-rs"),
                "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service",
            ),
            // Focused app (loupe) -> bwrap -> glycin-svg
            mk_proc(
                500,
                1,
                "loupe",
                Some("loupe"),
                "0::/user.slice/user-1000.slice/app.slice/app-loupe.scope",
            ),
            mk_proc(
                501,
                500,
                "bwrap",
                Some("bwrap"),
                "0::/user.slice/user-1000.slice/app.slice/app-loupe.scope",
            ),
            mk_proc(
                502,
                501,
                "glycin-svg",
                Some("glycin-svg"),
                "0::/user.slice/user-1000.slice/app.slice/app-loupe.scope",
            ),
            // Background gnome-software -> bwrap -> glycin-image-rs (must stay BG!)
            mk_proc(
                3950,
                1,
                "gnome-software",
                Some("gnome-software"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/gnome-software.service",
            ),
            mk_proc(
                9465,
                3950,
                "bwrap",
                Some("bwrap"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/gnome-software.service",
            ),
            mk_proc(
                9467,
                9465,
                "glycin-image-rs",
                Some("glycin-image-rs"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/gnome-software.service",
            ),
        ];

        let classes = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes[&17426], ProcessClass::Vip);
        assert_eq!(classes[&502], ProcessClass::Vip);
        assert_eq!(classes[&9467], ProcessClass::Other);

        // During input idle: focused app + its glycin drop to BG, while gnome-shell's glycin
        // remains desktop-VIP AND does NOT block Balanced Idle (idle_quiet = true)!
        ov.set_input_idle(true);
        let classes_idle = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes_idle[&500], ProcessClass::Other);
        assert_eq!(classes_idle[&502], ProcessClass::Other);
        assert_eq!(classes_idle[&17426], ProcessClass::Vip);
        assert!(is_idle_quiet(
            &ov,
            PowerProfile::Balanced,
            &procs,
            &classes_idle,
            &cfg
        ));
    }
}

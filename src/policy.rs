use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::config::{
    Config, PlatformProfileHotkeyMode, PowerProfile, VipOverrides, normalize_vt_name,
};
use crate::topology::{CpuPool, CpuTopology};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessClass {
    Vip,
    /// Unfocused desktop process holding open `/dev/dri/*` DRM file descriptors.
    /// Kept off the `e-1` batch lane and at normal nice (`0`) on LP-E cores to prevent
    /// compositor priority inversion across shared `dma_resv` / `drm_exec` locks.
    BackgroundDrm,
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
    /// App being activated (e.g. notification click or app launch), pre-boosted before its window focuses.
    pub activation_boost: Option<(FocusTarget, Instant)>,
    /// Active `/dev/pts/<minor>` devices that received keyboard input recently (only populated
    /// while a terminal emulator window has focus).
    pub active_pty_minors: HashSet<u32>,
    /// Current system uptime in kernel ticks (100 ticks/s) used for desktop app cold-start boost.
    pub uptime_ticks: Option<u64>,
    /// PIDs registered by `lapmode -- <cmd>` / `lapmode boost` (PID + descendants become VIP).
    pub boosted_pids: HashSet<i32>,
    /// Expiry of timed boosts; PIDs in `boosted_pids` without an entry stay until they exit.
    pub boost_until: HashMap<i32, Instant>,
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
    /// Non-container PIDs currently holding open `/dev/dri/*` DRM file descriptors.
    pub drm_client_pids: HashSet<i32>,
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
        cfg.profile_settings_for(profile, on_ac).other_cpus
    } else if let Some(ov) = bg_pool_override {
        ov
    } else if idle_quiet {
        // Nobody is waiting on the foreground, so let P-cores sleep.
        if on_ac {
            CpuPool::Eff
        } else {
            CpuPool::EffSingle
        }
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
        cfg.profile_settings_for(profile, on_ac).e_core_max_freq_mhz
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

/// Returns true while an ephemeral on-demand biometric/unlock authentication daemon
/// (such as `fprintd`, which auto-exits after ~30 s of inactivity) is running.
///
/// Keeping `is_idle_quiet` false during active authentication prevents `gnome-shell`
/// from staying parked on 1000 MHz LP-E cores when the user unlocks with a fingerprint
/// without touching the keyboard or touchpad while background tasks (`dnf5`, `podman`)
/// saturate the LP-E island.
pub fn has_active_auth_daemon(procs: &[ProcessSnapshot]) -> bool {
    procs.iter().any(|p| {
        p.cgroup.contains("/system.slice/")
            && cgroup_has_unit(&p.cgroup, "fprintd.service")
            && (p.comm.eq_ignore_ascii_case("fprintd")
                || p.exe_name
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case("fprintd")))
    })
}

/// Returns true when the system is in quiet idle ("Balanced Idle" / P-core sleep):
/// hands off keyboard/mouse, no heavy foreground media, no CLI PID boosts, not in Performance,
/// no active on-demand unlock/auth daemon (`fprintd`), and no non-compositor VIP app
/// (such as an `always_vip` workload) running.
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
        && !has_active_auth_daemon(procs)
}

/// Resolve whether an external compositor `INPUT IDLE` / `INPUT ACTIVE` signal
/// should mark the session idle, respecting `input_idle_secs == 0` (disabled).
pub fn resolve_external_input_idle(requested_idle: bool, input_idle_secs: u64) -> bool {
    requested_idle && input_idle_secs > 0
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
        if let Some((act, _)) = &self.activation_boost {
            let same_pid = target.pid.is_some() && target.pid == act.pid;
            let same_token = target.tokens.iter().any(|t| act.tokens.contains(t));
            if same_pid || same_token {
                self.activation_boost = None;
            }
        }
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

    /// Pre-boost an app being activated (for example from a notification click or launcher)
    /// so it gets P-core turbo before its window opens or gains focus.
    pub fn set_activation_boost(&mut self, target: FocusTarget, now: Instant, duration: Duration) {
        if duration.is_zero() || (target.pid.is_none() && target.tokens.is_empty()) {
            return;
        }
        self.user_input_idle = false;
        self.idle_media_keep = false;
        self.activation_boost = Some((target, now + duration));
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
                if let Some((act, _)) = &self.activation_boost {
                    for t in &act.tokens {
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
        if let Some((act, _)) = &self.activation_boost
            && let Some(pid) = act.pid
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

    /// Boost a PID and its descendants for `secs` (`0` = until it exits).
    pub fn boost_pid(&mut self, pid: i32, now: Instant, secs: u64) {
        self.boosted_pids.insert(pid);
        // A duration too long to represent is as good as no limit.
        match now.checked_add(Duration::from_secs(secs)) {
            Some(until) if secs > 0 => self.boost_until.insert(pid, until),
            _ => self.boost_until.remove(&pid),
        };
    }

    pub fn unboost_pid(&mut self, pid: i32) {
        self.boosted_pids.remove(&pid);
        self.boost_until.remove(&pid);
    }

    /// Boosts as sorted `<pid>:<remaining secs>` strings (`0` = until the process exits).
    pub fn boost_entries(&self, now: Instant) -> Vec<String> {
        let mut pids: Vec<i32> = self.boosted_pids.iter().copied().collect();
        pids.sort_unstable();
        pids.into_iter()
            .map(|pid| {
                let secs = self.boost_until.get(&pid).map_or(0, |until| {
                    until.saturating_duration_since(now).as_secs().max(1)
                });
                format!("{pid}:{secs}")
            })
            .collect()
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

    /// Effective profile taking lid and AC state into account.
    /// Suppresses full-send overrides (`vt_performance`, `full_lease_pids`, `turbo_until`)
    /// while the lid is closed on battery (e.g. inside a backpack), while keeping open-lid
    /// and docked AC clamshell behavior unchanged.
    pub fn effective_profile_for(
        &self,
        base: PowerProfile,
        on_ac: bool,
        lid_closed: bool,
        now: Instant,
    ) -> PowerProfile {
        if lid_closed && !on_ac {
            base
        } else {
            self.effective_profile(base, now)
        }
    }

    /// Next deadline when an ephemeral timer (focus grace, activation boost, or turbo) will expire.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.turbo_until,
            self.boost_until.values().min().copied(),
            self.previous_focus.as_ref().map(|(_, t)| *t),
            self.activation_boost.as_ref().map(|(_, t)| *t),
        ]
        .into_iter()
        .flatten()
        .min()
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
        if let Some((_, until)) = &self.activation_boost
            && now >= *until
        {
            self.activation_boost = None;
        }
        let boost_until = &self.boost_until;
        self.boosted_pids.retain(|pid| {
            live_pids.contains(pid) && boost_until.get(pid).is_none_or(|until| now < *until)
        });
        let boosted_pids = &self.boosted_pids;
        self.boost_until.retain(|pid, _| boosted_pids.contains(pid));
        self.full_lease_pids.retain(|pid| live_pids.contains(pid));
        self.drm_client_pids.retain(|pid| live_pids.contains(pid));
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
    if is_container_cgroup(&p.cgroup) {
        return false;
    }
    if is_isolated_bg_cgroup(&p.cgroup) {
        return !is_terminal_emulator(p)
            && (cur.pid.is_some_and(|pid| pid > 2 && p.pid == pid)
                || matches_name(p, &cur.tokens));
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
        "pytty",
        "com.perkelelabs.pytty",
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

pub fn is_app_launch_cgroup_dir(dir_name: &str) -> bool {
    let low = dir_name.to_ascii_lowercase();
    if is_isolated_bg_cgroup(&low) {
        return false;
    }
    (low.starts_with("app-") && low.ends_with(".scope"))
        || (low.starts_with("dbus-") && low.ends_with(".service"))
}

fn desktop_app_unit(cgroup: &str) -> Option<&str> {
    if is_isolated_bg_cgroup(cgroup) {
        return None;
    }
    let mut in_app_slice = false;
    for seg in cgroup.split('/') {
        if in_app_slice {
            if is_app_launch_cgroup_dir(seg) {
                return Some(seg);
            }
        } else if seg.eq_ignore_ascii_case("app.slice") {
            in_app_slice = true;
        }
    }
    None
}

fn is_fresh_desktop_app_launch(
    p: &ProcessSnapshot,
    by_pid: &HashMap<i32, &ProcessSnapshot>,
    uptime_ticks: u64,
    startup_boost_secs: u64,
) -> bool {
    if startup_boost_secs == 0 {
        return false;
    }
    let Some(my_unit) = desktop_app_unit(&p.cgroup) else {
        return false;
    };
    let threshold_ticks = startup_boost_secs.saturating_mul(100);
    if uptime_ticks.saturating_sub(p.starttime) >= threshold_ticks {
        return false;
    }
    // Reject workers/tabs spawned by an already-running background app in the same unit.
    let mut ppid = p.ppid;
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        let Some(parent) = by_pid.get(&ppid) else {
            break;
        };
        if desktop_app_unit(&parent.cgroup).is_some_and(|pu| pu.eq_ignore_ascii_case(my_unit))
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

fn is_flatpak_launcher(p: &ProcessSnapshot) -> bool {
    p.comm.eq_ignore_ascii_case("flatpak")
        || p.exe_name
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("flatpak"))
}

/// Pure two-stage follow-up reconcile schedule after an `app.slice` directory creation,
/// so newly spawned `bwrap`/child processes moved into the unit shortly after `mkdir`
/// get boosted without waiting for `poll_interval_ms`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LaunchSettleSchedule {
    fast_due: Option<Instant>,
    slow_due: Option<Instant>,
}

impl LaunchSettleSchedule {
    pub const FAST_MS: u64 = 120;
    pub const SLOW_MS: u64 = 500;

    pub fn trigger(&mut self, now: Instant) {
        let fast = now + Duration::from_millis(Self::FAST_MS);
        self.fast_due = Some(match self.fast_due {
            Some(existing) => existing.min(fast),
            None => fast,
        });
        self.slow_due = Some(now + Duration::from_millis(Self::SLOW_MS));
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match (self.fast_due, self.slow_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn consume_due(&mut self, now: Instant) -> bool {
        let mut fired = false;
        if self.fast_due.is_some_and(|d| now >= d) {
            self.fast_due = None;
            fired = true;
        }
        if self.slow_due.is_some_and(|d| now >= d) {
            self.slow_due = None;
            fired = true;
        }
        fired
    }

    pub fn clear(&mut self) {
        self.fast_due = None;
        self.slow_due = None;
    }
}

fn is_terminal_emulator(p: &ProcessSnapshot) -> bool {
    const TERMINALS: &[&str] = &[
        "pytty",
        "pytty-host-agent",
        "pytty-host-agen",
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

fn is_terminal_multiplexer(p: &ProcessSnapshot) -> bool {
    const MUXES: &[&str] = &[
        "tmux",
        "tmux: server",
        "screen",
        "zellij",
        "dtach",
        "abduco",
        "tyttyy",
    ];
    let comm = p.comm.to_ascii_lowercase();
    let exe = p.exe_name.as_deref().map(|s| s.to_ascii_lowercase());
    MUXES
        .iter()
        .any(|m| comm == *m || exe.as_deref() == Some(*m))
}

fn is_tyttyy(p: &ProcessSnapshot) -> bool {
    p.comm.eq_ignore_ascii_case("tyttyy")
        || p.exe_name
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("tyttyy"))
}

fn is_tyttyy_holder(p: &ProcessSnapshot) -> bool {
    is_tyttyy(p) && leaf_cgroup_unit(&p.cgroup).starts_with("tyttyy-holder-")
}

/// PyTTY tabs live in `tyttyy __holder` processes that own the PTY and relay its I/O.
/// Returns the holder that `p` is or runs under, if any.
fn tyttyy_holder<'a>(
    p: &'a ProcessSnapshot,
    by_pid: &HashMap<i32, &'a ProcessSnapshot>,
) -> Option<&'a ProcessSnapshot> {
    let mut cur = p;
    for _ in 0..16 {
        if is_tyttyy_holder(cur) {
            return Some(cur);
        }
        cur = by_pid.get(&cur.ppid).copied()?;
    }
    None
}

/// Returns true only if `p` is attached directly to a terminal emulator / multiplexer PTY
/// (not a sub-PTY opened by an agent/CLI inside another PTY, not a container, and not a
/// `system.slice` VT service such as `kmsconvt@tty4.service`).
pub fn is_eligible_terminal_pty(
    p: &ProcessSnapshot,
    by_pid: &HashMap<i32, &ProcessSnapshot>,
) -> bool {
    if tty_pts_minor(p.tty_nr).is_none()
        || is_container_cgroup(&p.cgroup)
        || p.cgroup.contains("/system.slice/")
    {
        return false;
    }
    let mut ppid = p.ppid;
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        let Some(parent) = by_pid.get(&ppid) else {
            return true;
        };
        if parent.tty_nr != p.tty_nr {
            if parent.tty_nr > 0 {
                return false;
            }
            return parent.pid <= 1
                || parent.comm.eq_ignore_ascii_case("systemd")
                || is_terminal_emulator(parent)
                || is_terminal_multiplexer(parent);
        }
        if parent.ppid == ppid {
            return false;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    true
}

pub const ACTIVATION_BOOST_SECS: u64 = 8;
pub const ACTIVE_PTY_RECENT_SECS: u64 = 300;
pub const ACTIVE_PTY_TIE_WINDOW_SECS: i64 = 2;

/// Select active terminal PTY minor numbers from `/dev/pts` `atime` samples.
///
/// Picks the most recently typed eligible PTY (plus ties within `ACTIVE_PTY_TIE_WINDOW_SECS`)
/// within `max_age_secs`. If no eligible PTY was typed recently (for example while the user is
/// reading output in a focused terminal for more than `max_age_secs`), keeps `previous`
/// intersected with `eligible` so an active foreground terminal stays boosted until focus changes
/// or the PTY closes.
pub fn select_active_pty_minors(
    pty_atimes: &[(u32, i64)],
    now_sec: i64,
    max_age_secs: u64,
    previous: &HashSet<u32>,
    eligible: &HashSet<u32>,
) -> HashSet<u32> {
    let max_age = i64::try_from(max_age_secs).unwrap_or(i64::MAX);
    let mut recent: Vec<(u32, i64)> = Vec::new();
    for &(minor, atime) in pty_atimes {
        if eligible.contains(&minor) && now_sec.saturating_sub(atime) <= max_age {
            recent.push((minor, atime));
        }
    }

    if let Some(max_atime) = recent.iter().map(|(_, a)| *a).max() {
        return recent
            .into_iter()
            .filter_map(|(minor, atime)| {
                (max_atime.saturating_sub(atime) <= ACTIVE_PTY_TIE_WINDOW_SECS).then_some(minor)
            })
            .collect();
    }

    previous.intersection(eligible).copied().collect()
}

/// Collect PTY minor numbers belonging to eligible terminal foreground process groups.
pub fn eligible_terminal_pty_minors(procs: &[ProcessSnapshot]) -> HashSet<u32> {
    let by_pid: HashMap<i32, &ProcessSnapshot> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut minors = HashSet::new();
    for p in procs {
        if p.is_kernel_thread || p.pgrp <= 0 || p.pgrp != p.tpgid {
            continue;
        }
        if let Some(minor) = tty_pts_minor(p.tty_nr)
            && is_eligible_terminal_pty(p, &by_pid)
        {
            minors.insert(minor);
        }
    }
    minors
}

/// What the last reconcile knew about terminals. While it still holds, a focused terminal needs
/// no `/proc` scan between regular polls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalWatch {
    /// All PTYs in `/dev/pts`, so that a new or closed tab is noticed.
    pub ptys: HashSet<u32>,
    pub eligible: HashSet<u32>,
    pub active: HashSet<u32>,
    /// One `(pid, tty_nr, tpgid)` per active PTY. The kernel reports the same foreground process
    /// group for every process on a PTY.
    pub foreground: Vec<(i32, i32, i32)>,
}

impl TerminalWatch {
    pub fn new(
        procs: &[ProcessSnapshot],
        ptys: HashSet<u32>,
        eligible: HashSet<u32>,
        active: HashSet<u32>,
    ) -> Self {
        let mut by_minor: HashMap<u32, (i32, i32, i32)> = HashMap::new();
        for p in procs {
            if let Some(minor) = tty_pts_minor(p.tty_nr)
                && active.contains(&minor)
            {
                let entry = by_minor.entry(minor).or_insert((p.pid, p.tty_nr, p.tpgid));
                // The oldest process is usually the shell, which outlives its commands.
                if p.pid < entry.0 {
                    *entry = (p.pid, p.tty_nr, p.tpgid);
                }
            }
        }
        Self {
            ptys,
            eligible,
            active,
            foreground: by_minor.into_values().collect(),
        }
    }

    /// True if a tab was opened, closed, or switched, or another command runs in an active one.
    /// `tty_state` returns the current `(tty_nr, tpgid)` of a process.
    pub fn changed(
        &self,
        pty_atimes: &[(u32, i64)],
        now_sec: i64,
        tty_state: impl Fn(i32) -> Option<(i32, i32)>,
    ) -> bool {
        pty_atimes.len() != self.ptys.len()
            || pty_atimes.iter().any(|(m, _)| !self.ptys.contains(m))
            || select_active_pty_minors(
                pty_atimes,
                now_sec,
                ACTIVE_PTY_RECENT_SECS,
                &self.active,
                &self.eligible,
            ) != self.active
            || self
                .foreground
                .iter()
                .any(|&(pid, tty_nr, tpgid)| tty_state(pid) != Some((tty_nr, tpgid)))
    }
}

fn is_focused_terminal_helper(p: &ProcessSnapshot, patterns: &[String]) -> bool {
    // Match helper daemons like `pytty-host-agent` when `pytty` is focused.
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

pub(crate) fn is_container_cgroup(cgroup: &str) -> bool {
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
    // Holders relaying I/O for the PTY the user is typing in.
    let active_holders: HashSet<i32> = procs
        .iter()
        .filter(|p| {
            terminal_focused
                && tty_pts_minor(p.tty_nr).is_some_and(|m| overlays.active_pty_minors.contains(&m))
        })
        .filter_map(|p| by_pid.get(&p.ppid))
        .filter(|parent| is_tyttyy_holder(parent))
        .map(|parent| parent.pid)
        .collect();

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
            && is_eligible_terminal_pty(p, &by_pid)
        {
            no_inherit_vip.insert(p.pid);
            continue;
        }

        // Boost focused terminal host-helper daemons (e.g. `pytty-host-agent --ptyd` and
        // `--scope-exec` in `*-spawn-*.scope`) without propagating VIP to existing background
        // child shells, while still excluding containers.
        if terminal_focused
            && !is_container_cgroup(&p.cgroup)
            && is_focused_terminal_helper(p, &vip_patterns)
        {
            no_inherit_vip.insert(p.pid);
            continue;
        }

        // `tyttyy serve` creates every new PyTTY tab, and children inherit its CPU affinity, so
        // boosting it starts new shells on P-cores. Holders are boosted only for the active PTY,
        // and a newly opened tab as a whole for `startup_boost_secs`.
        if terminal_focused && !is_container_cgroup(&p.cgroup) {
            let fresh_tab = || {
                tyttyy_holder(p, &by_pid)
                    .zip(overlays.uptime_ticks)
                    .is_some_and(|(holder, now)| {
                        now.saturating_sub(holder.starttime)
                            < cfg.startup_boost_secs.saturating_mul(100)
                    })
            };
            if (is_tyttyy(p) && !is_tyttyy_holder(p))
                || active_holders.contains(&p.pid)
                || fresh_tab()
            {
                no_inherit_vip.insert(p.pid);
                continue;
            }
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

        // Container workloads (libpod/docker) never receive automatic focus VIP;
        // use `lapmode -- <cmd>` to boost them explicitly.
        if is_container_cgroup(&p.cgroup) {
            continue;
        }
        // Spawned terminal shell scopes (-spawn-) and commands running inside a terminal
        // emulator never boost shells/CLI workloads automatically, EXCEPT when the process
        // itself is a focused non-terminal GUI app (e.g. Firefox launched from PyTTY).
        if is_isolated_bg_cgroup(&p.cgroup) || has_terminal_ancestor(p.ppid, &by_pid) {
            if !is_terminal_emulator(p)
                && (focused_pids.contains(&p.pid) || matches_name(p, &vip_patterns))
            {
                app_vip.insert(p.pid);
            }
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
        // (`app-*.scope` and `dbus-*.service`), so opening an app from a launcher gets 4.5 GHz
        // immediately even before its window maps, without leaking to containers, background
        // services, or old-app workers. `flatpak` is allowed here so `flatpak run` inside a fresh
        // launch unit is not throttled before spawning `bwrap` and the app binary.
        if overlays.is_focus_boost_active()
            && let Some(uptime_ticks) = overlays.uptime_ticks
            && (is_flatpak_launcher(p) || !matches_name(p, &sys_bg_patterns))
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
        // 1. Explicit `lapmode -- <cmd>` / `lapmode boost` boosts inherit across any child executable
        //    (containers only when the boosted process itself runs in one), even if an intermediate shell/TUI is also matched by active-PTY `no_inherit_vip`.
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
        let explicit_vip = explicit_boost_ancestor(p.ppid, &by_pid, &explicit_boost_vip, &exempt)
            .is_some_and(|boosted| allow_inherit || is_container_cgroup(&boosted.cgroup));
        if explicit_vip
            || (allow_inherit
                && (glycin_vip
                    || has_same_exe_vip_ancestor(p, &by_pid, &app_vip, &no_inherit_vip, &exempt)))
        {
            result.insert(p.pid, ProcessClass::Vip);
            continue;
        }
        if is_managed_other(p, &sys_bg_patterns) {
            if !is_container_cgroup(&p.cgroup) && overlays.drm_client_pids.contains(&p.pid) {
                result.insert(p.pid, ProcessClass::BackgroundDrm);
            } else {
                result.insert(p.pid, ProcessClass::Other);
            }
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
    // NOT parent slices like `app-com.perkelelabs.PyTTY.slice` or spawned terminal scopes
    // like `pytty-spawn-*.scope`, so spawned child scopes never inherit VIP by scope name.
    let leaf = leaf_cgroup_unit(&p.cgroup).to_ascii_lowercase();
    if leaf.contains("-spawn-") {
        return false;
    }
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

fn explicit_boost_ancestor<'a>(
    mut ppid: i32,
    by_pid: &HashMap<i32, &'a ProcessSnapshot>,
    explicit_boost_vip: &HashSet<i32>,
    exempt: &HashSet<i32>,
) -> Option<&'a ProcessSnapshot> {
    let mut depth = 0;
    while ppid > 1 && depth < 16 {
        let parent = *by_pid.get(&ppid)?;
        if explicit_boost_vip.contains(&ppid) {
            return Some(parent);
        }
        if exempt.contains(&ppid) || parent.ppid == ppid {
            return None;
        }
        ppid = parent.ppid;
        depth += 1;
    }
    None
}

/// Processes selected by a `lapmode boost` target: a PID, or an exact process or executable name.
/// Descendants of another match are left out because they inherit its boost.
pub fn resolve_boost_target<'a>(
    procs: &'a [ProcessSnapshot],
    target: &str,
) -> Vec<&'a ProcessSnapshot> {
    if let Ok(pid) = target.parse::<i32>() {
        return procs
            .iter()
            .filter(|p| p.pid == pid && !p.is_kernel_thread)
            .collect();
    }
    let pattern = [target.to_ascii_lowercase()];
    let matches: Vec<&ProcessSnapshot> = procs
        .iter()
        .filter(|p| !p.is_kernel_thread && matches_name(p, &pattern))
        .collect();
    let pids: HashSet<i32> = matches.iter().map(|p| p.pid).collect();
    let by_pid: HashMap<i32, &ProcessSnapshot> = procs.iter().map(|p| (p.pid, p)).collect();
    matches
        .into_iter()
        .filter(|p| explicit_boost_ancestor(p.ppid, &by_pid, &pids, &HashSet::new()).is_none())
        .collect()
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
    // A saved "performance" is itself a leftover (e.g. from rapid mode key presses): restoring it
    // would keep the firmware in Performance after every temporary override.
    let saved_is_stale =
        power_profile_from_platform_profile(saved_profile) == Some(PowerProfile::Performance);
    if base == saved_base && on_ac == saved_on_ac && !saved_is_stale {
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

pub const PLATFORM_PROFILE_EXPECTED_WINDOW_MS: u64 = 2500;
pub const PLATFORM_PROFILE_INTERNAL_GRACE_MS: u64 = 500;
pub const PLATFORM_PROFILE_AC_GRACE_MS: u64 = 3000;
pub const PLATFORM_PROFILE_HOTKEY_DEBOUNCE_MS: u64 = 400;
pub const PLATFORM_PROFILE_CONFIRM_MS: u64 = 350;
/// Minimum spacing between drift corrections, in case the firmware keeps refusing the value.
pub const PLATFORM_PROFILE_DRIFT_RETRY_SECS: u64 = 30;

/// Expected ACPI `platform_profile` value written by TuneD for `base` on the given AC state.
pub fn expected_platform_profile_for(
    base: PowerProfile,
    on_ac: bool,
    available_choices: &[String],
) -> Option<String> {
    let candidates: &[&str] = match base {
        PowerProfile::Performance => &["performance"],
        PowerProfile::Balanced if on_ac => &["balanced", "balanced-performance"],
        PowerProfile::Balanced => &["low-power", "quiet", "balanced"],
        PowerProfile::PowerSaver => &["low-power", "quiet", "cool", "balanced"],
    };
    for &cand in candidates {
        if available_choices.iter().any(|c| c == cand) {
            return Some(cand.to_string());
        }
    }
    None
}

/// Value to rewrite when `platform_profile` has dropped below what the active profile expects, or
/// is stuck at `performance` while the active profile is not Performance. A drop can cap the CPU
/// package at a fraction of its normal power, and a stuck `performance` keeps the machine hot.
/// TuneD only writes the value on profile switches, so nothing else would ever correct it.
pub fn platform_profile_drift_fix(
    base: PowerProfile,
    effective: PowerProfile,
    on_ac: bool,
    current: &str,
    available_choices: &[String],
) -> Option<String> {
    fn rank(p: PowerProfile) -> u8 {
        match p {
            PowerProfile::PowerSaver => 0,
            PowerProfile::Balanced => 1,
            PowerProfile::Performance => 2,
        }
    }
    if base != effective {
        return None;
    }
    let expected = expected_platform_profile_for(base, on_ac, available_choices)?;
    let cur_rank = rank(power_profile_from_platform_profile(current)?);
    let expected_rank = rank(power_profile_from_platform_profile(&expected)?);
    let stuck_at_performance = cur_rank == rank(PowerProfile::Performance);
    (cur_rank < expected_rank || (stuck_at_performance && expected_rank < cur_rank))
        .then_some(expected)
}

/// Map a kernel ACPI `platform_profile` string to the corresponding `PowerProfile`.
pub fn power_profile_from_platform_profile(pp: &str) -> Option<PowerProfile> {
    match pp.trim().to_ascii_lowercase().as_str() {
        "low-power" | "quiet" | "cool" => Some(PowerProfile::PowerSaver),
        "balanced" | "balanced-performance" => Some(PowerProfile::Balanced),
        "performance" => Some(PowerProfile::Performance),
        _ => None,
    }
}

/// Resolve target `PowerProfile` for a hardware platform_profile hotkey (or `lapmode toggle`).
pub fn resolve_hotkey_target_profile(
    mode: PlatformProfileHotkeyMode,
    current_base: PowerProfile,
    turbo_active: bool,
    new_platform_profile: &str,
) -> Option<PowerProfile> {
    match mode {
        PlatformProfileHotkeyMode::Off => None,
        PlatformProfileHotkeyMode::Toggle => {
            if current_base == PowerProfile::Performance
                || turbo_active
                || current_base == PowerProfile::PowerSaver
            {
                Some(PowerProfile::Balanced)
            } else {
                Some(PowerProfile::Performance)
            }
        }
        PlatformProfileHotkeyMode::Sync => {
            let target = power_profile_from_platform_profile(new_platform_profile)?;
            if target != current_base || turbo_active {
                Some(target)
            } else {
                None
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingHotkey {
    pre_profile: Option<String>,
    observed_profile: String,
    confirm_at: Instant,
}

/// Hardware-free state machine that distinguishes genuine user presses of ThinkPad F8 / ACPI
/// `platform_profile` Mode hotkeys from AC/USB-C PD plug transitions, `lapmode` overrides, and
/// TuneD's own rollback + apply sysfs writes.
#[derive(Debug, Clone)]
pub struct PlatformProfileHotkeyTracker {
    last_profile: Option<String>,
    last_on_ac: bool,
    ac_grace_until: Option<Instant>,
    internal_grace_until: Option<Instant>,
    ppd_switch_until: Option<Instant>,
    expected_profile: Option<String>,
    pending: Option<PendingHotkey>,
    last_key_press: Option<Instant>,
}

impl PlatformProfileHotkeyTracker {
    pub fn new(initial_profile: Option<String>, initial_on_ac: bool) -> Self {
        Self {
            last_profile: initial_profile,
            last_on_ac: initial_on_ac,
            ac_grace_until: None,
            internal_grace_until: None,
            ppd_switch_until: None,
            expected_profile: None,
            pending: None,
            last_key_press: None,
        }
    }

    pub fn last_on_ac(&self) -> bool {
        self.last_on_ac
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|p| p.confirm_at)
    }

    /// True while a hotkey press, AC change, or profile switch may still be settling.
    pub fn is_settling(&self, now: Instant) -> bool {
        self.pending.is_some()
            || [
                self.ac_grace_until,
                self.internal_grace_until,
                self.ppd_switch_until,
            ]
            .into_iter()
            .flatten()
            .any(|until| now < until)
    }

    pub fn note_ac_change(&mut self, on_ac: bool, now: Instant) {
        self.last_on_ac = on_ac;
        self.ac_grace_until = Some(now + Duration::from_millis(PLATFORM_PROFILE_AC_GRACE_MS));
        self.pending = None;
    }

    pub fn note_internal_write(&mut self, written_profile: &str, now: Instant) {
        self.last_profile = Some(written_profile.to_string());
        let grace = now + Duration::from_millis(PLATFORM_PROFILE_INTERNAL_GRACE_MS);
        self.internal_grace_until = Some(
            self.internal_grace_until
                .map_or(grace, |prev| prev.max(grace)),
        );
        self.pending = None;
    }

    pub fn note_ppd_switch(
        &mut self,
        target: PowerProfile,
        on_ac: bool,
        available_choices: &[String],
        now: Instant,
    ) {
        self.expected_profile = expected_platform_profile_for(target, on_ac, available_choices);
        let until = now + Duration::from_millis(PLATFORM_PROFILE_EXPECTED_WINDOW_MS);
        self.ppd_switch_until = Some(self.ppd_switch_until.map_or(until, |prev| prev.max(until)));
        self.pending = None;
    }

    pub fn note_ignored_observation(
        &mut self,
        new_profile: Option<&str>,
        on_ac: bool,
        now: Instant,
    ) {
        if on_ac != self.last_on_ac {
            self.note_ac_change(on_ac, now);
        }
        if let Some(pp) = new_profile.map(str::trim).filter(|s| !s.is_empty()) {
            self.last_profile = Some(pp.to_string());
        }
        self.pending = None;
    }

    /// Resolve a Mode key press reported by the kernel itself. Unlike sysfs changes it needs no
    /// confirmation window, only debouncing. The kernel has already cycled `platform_profile`.
    pub fn on_mode_key(
        &mut self,
        mode: PlatformProfileHotkeyMode,
        current_profile: Option<&str>,
        current_base: PowerProfile,
        turbo_active: bool,
        now: Instant,
    ) -> Option<PowerProfile> {
        self.pending = None;
        let debounce = Duration::from_millis(PLATFORM_PROFILE_HOTKEY_DEBOUNCE_MS);
        if self
            .last_key_press
            .is_some_and(|prev| now.duration_since(prev) < debounce)
        {
            return None;
        }
        self.last_key_press = Some(now);
        resolve_hotkey_target_profile(
            mode,
            current_base,
            turbo_active,
            current_profile.unwrap_or_default(),
        )
    }

    /// Observe a kernel `platform_profile` sysfs change and stage a confirmation deadline
    /// if it looks like a candidate hardware Mode hotkey press. Returns `true` when a
    /// pending hotkey is armed.
    #[allow(clippy::too_many_arguments)]
    pub fn on_platform_profile_event(
        &mut self,
        mode: PlatformProfileHotkeyMode,
        new_profile: Option<&str>,
        on_ac: bool,
        lid_closed: bool,
        current_base: PowerProfile,
        last_known_base: PowerProfile,
        turbo_active: bool,
        now: Instant,
    ) -> bool {
        let trimmed = new_profile.map(str::trim).filter(|s| !s.is_empty());
        if on_ac != self.last_on_ac {
            self.note_ac_change(on_ac, now);
            if let Some(pp) = trimmed {
                self.last_profile = Some(pp.to_string());
            }
            return false;
        }
        if lid_closed {
            self.pending = None;
            if let Some(pp) = trimmed {
                self.last_profile = Some(pp.to_string());
            }
            return false;
        }
        let Some(new_pp) = trimmed else {
            return false;
        };

        if self.ac_grace_until.is_some_and(|until| now < until) {
            self.pending = None;
            self.last_profile = Some(new_pp.to_string());
            return false;
        }

        if self.ppd_switch_until.is_some_and(|until| now < until) {
            self.pending = None;
            self.last_profile = Some(new_pp.to_string());
            if self.expected_profile.as_deref() == Some(new_pp) {
                self.ppd_switch_until = None;
                self.expected_profile = None;
                let post_match = now + Duration::from_millis(350);
                self.internal_grace_until = Some(
                    self.internal_grace_until
                        .map_or(post_match, |prev| prev.max(post_match)),
                );
            }
            return false;
        }
        self.ppd_switch_until = None;
        self.expected_profile = None;

        if self.internal_grace_until.is_some_and(|until| now < until) {
            self.pending = None;
            self.last_profile = Some(new_pp.to_string());
            return false;
        }

        if mode == PlatformProfileHotkeyMode::Off || current_base != last_known_base {
            self.pending = None;
            self.last_profile = Some(new_pp.to_string());
            return false;
        }

        if let Some(pending) = &mut self.pending {
            self.last_profile = Some(new_pp.to_string());
            if pending.pre_profile.as_deref() == Some(new_pp) {
                // TuneD rolled back and re-applied the original profile: cancel pending hotkey.
                self.pending = None;
                let post_rollback = now + Duration::from_millis(350);
                self.internal_grace_until = Some(
                    self.internal_grace_until
                        .map_or(post_rollback, |prev| prev.max(post_rollback)),
                );
                return false;
            }
            pending.observed_profile = new_pp.to_string();
            pending.confirm_at = now + Duration::from_millis(PLATFORM_PROFILE_CONFIRM_MS);
            return true;
        }

        if self.last_profile.as_deref() == Some(new_pp) {
            return false;
        }
        let pre = self.last_profile.clone();
        self.last_profile = Some(new_pp.to_string());

        if resolve_hotkey_target_profile(mode, current_base, turbo_active, new_pp).is_none() {
            return false;
        }
        self.pending = Some(PendingHotkey {
            pre_profile: pre,
            observed_profile: new_pp.to_string(),
            confirm_at: now + Duration::from_millis(PLATFORM_PROFILE_CONFIRM_MS),
        });
        true
    }

    /// Confirm a staged hotkey once its confirmation window has elapsed without being
    /// cancelled by a rollback, lid close, AC change, or PPD switch.
    #[allow(clippy::too_many_arguments)]
    pub fn poll_pending(
        &mut self,
        mode: PlatformProfileHotkeyMode,
        current_profile: Option<&str>,
        on_ac: bool,
        lid_closed: bool,
        current_base: PowerProfile,
        last_known_base: PowerProfile,
        turbo_active: bool,
        now: Instant,
    ) -> Option<(String, PowerProfile)> {
        let confirm_at = self.pending.as_ref()?.confirm_at;
        if now < confirm_at {
            return None;
        }
        let pending = self.pending.take()?;
        if on_ac != self.last_on_ac {
            self.note_ac_change(on_ac, now);
            return None;
        }
        if lid_closed
            || self.ac_grace_until.is_some_and(|until| now < until)
            || self.ppd_switch_until.is_some_and(|until| now < until)
            || self.internal_grace_until.is_some_and(|until| now < until)
            || current_base != last_known_base
        {
            return None;
        }
        let cur_pp = current_profile
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(pending.observed_profile.as_str());
        self.last_profile = Some(cur_pp.to_string());
        if pending.pre_profile.as_deref() == Some(cur_pp) {
            return None;
        }
        let target = resolve_hotkey_target_profile(mode, current_base, turbo_active, cur_pp)?;
        let debounce = now + Duration::from_millis(PLATFORM_PROFILE_HOTKEY_DEBOUNCE_MS);
        self.internal_grace_until = Some(
            self.internal_grace_until
                .map_or(debounce, |prev| prev.max(debounce)),
        );
        Some((cur_pp.to_string(), target))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PpdHold {
    pub app_id: String,
    pub profile: String,
    pub reason: String,
}

/// Returns `true` when `tuned-ppd` has synchronously recorded a `power-saver` or
/// `performance` hold that TuneD has not yet flushed to `/etc/tuned/active_profile`.
pub fn ppd_hold_transition_in_flight(current_base: PowerProfile, holds: &[PpdHold]) -> bool {
    holds.iter().any(|h| {
        (h.profile == PowerProfile::PowerSaver.as_str() && current_base != PowerProfile::PowerSaver)
            || (h.profile == PowerProfile::Performance.as_str()
                && current_base != PowerProfile::Performance)
    })
}

pub const GSD_POWER_APP_ID: &str = "org.gnome.SettingsDaemon.Power";
pub const ORPHANED_HOLD_AC_GRACE_SECS: u64 = 3;
pub const ORPHANED_HOLD_CHECK_COOLDOWN_SECS: u64 = 5;
pub const ORPHANED_HOLD_RESTORE_COOLDOWN_SECS: u64 = 60;
pub const ORPHANED_HOLD_MAX_BACKOFF_SECS: u64 = 160;

/// Return the non-`power-saver` base profile to restore if AC is connected while
/// TuneD's active profile is still `power-saver` and `ppd_base_profile` indicates
/// the user did not manually select `power-saver`.
pub fn orphaned_hold_restore_candidate(
    on_ac: bool,
    active_profile: PowerProfile,
    ppd_base_profile: Option<PowerProfile>,
) -> Option<PowerProfile> {
    if !on_ac || active_profile != PowerProfile::PowerSaver {
        return None;
    }
    ppd_base_profile.filter(|&base| base != PowerProfile::PowerSaver)
}

/// Decide whether to clear an orphaned `org.gnome.SettingsDaemon.Power` low-battery
/// `power-saver` hold on AC. Fails closed unless `holds` is non-empty and every
/// active hold belongs to `org.gnome.SettingsDaemon.Power` for `power-saver`.
pub fn should_clear_orphaned_low_battery_hold(
    on_ac: bool,
    active_profile: PowerProfile,
    ppd_base_profile: Option<PowerProfile>,
    holds: &[PpdHold],
) -> Option<PowerProfile> {
    let target = orphaned_hold_restore_candidate(on_ac, active_profile, ppd_base_profile)?;
    if holds.is_empty() {
        return None;
    }
    let all_gsd_power_saver = holds
        .iter()
        .all(|h| h.app_id == GSD_POWER_APP_ID && h.profile == PowerProfile::PowerSaver.as_str());
    all_gsd_power_saver.then_some(target)
}

/// Debounce and rate-limit D-Bus `ActiveProfileHolds` queries when AC is present
/// during `power-saver` with a non-`power-saver` PPD base profile.
#[derive(Debug, Default)]
pub struct OrphanedHoldTracker {
    candidate_since: Option<Instant>,
    last_query_at: Option<Instant>,
    last_restore_at: Option<Instant>,
    failures: u32,
}

impl OrphanedHoldTracker {
    fn query_cooldown(&self) -> Duration {
        let shift = self.failures.min(5);
        let secs = ORPHANED_HOLD_CHECK_COOLDOWN_SECS
            .saturating_mul(1u64 << shift)
            .min(ORPHANED_HOLD_MAX_BACKOFF_SECS);
        Duration::from_secs(secs)
    }

    /// Return `Some(target)` when the AC grace window has elapsed and the query
    /// cooldown / post-restore hold-off allows inspecting `ActiveProfileHolds`.
    pub fn poll_due(
        &mut self,
        now: Instant,
        on_ac: bool,
        active_profile: PowerProfile,
        ppd_base_profile: Option<PowerProfile>,
    ) -> Option<PowerProfile> {
        let Some(target) = orphaned_hold_restore_candidate(on_ac, active_profile, ppd_base_profile)
        else {
            self.reset();
            return None;
        };

        let since = *self.candidate_since.get_or_insert(now);
        if now.duration_since(since) < Duration::from_secs(ORPHANED_HOLD_AC_GRACE_SECS) {
            return None;
        }
        if self.last_restore_at.is_some_and(|prev| {
            now.duration_since(prev) < Duration::from_secs(ORPHANED_HOLD_RESTORE_COOLDOWN_SECS)
        }) {
            return None;
        }
        let cooldown = self.query_cooldown();
        if self
            .last_query_at
            .is_some_and(|prev| now.duration_since(prev) < cooldown)
        {
            return None;
        }
        self.last_query_at = Some(now);
        Some(target)
    }

    /// Next instant when `poll_due` should be re-evaluated.
    pub fn next_deadline(&self) -> Option<Instant> {
        let since = self.candidate_since?;
        let mut due = since + Duration::from_secs(ORPHANED_HOLD_AC_GRACE_SECS);
        if let Some(prev) = self.last_restore_at {
            due = due.max(prev + Duration::from_secs(ORPHANED_HOLD_RESTORE_COOLDOWN_SECS));
        }
        if let Some(prev) = self.last_query_at {
            due = due.max(prev + self.query_cooldown());
        }
        Some(due)
    }

    /// Record a successful restore and enforce a post-restore hold-off window.
    pub fn note_restore_ok(&mut self, now: Instant) {
        self.last_restore_at = Some(now);
        self.reset();
    }

    /// Record a failed restore attempt so subsequent retries back off exponentially.
    pub fn note_restore_err(&mut self, now: Instant) {
        self.last_query_at = Some(now);
        self.failures = self.failures.saturating_add(1);
    }

    /// Clear active candidate tracking state after leaving candidate conditions.
    pub fn reset(&mut self) {
        self.candidate_since = None;
        self.last_query_at = None;
        self.failures = 0;
    }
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
        let ac_balanced_idle = idle_quiet && on_ac && profile == PowerProfile::Balanced;
        let mut per_cpu_epp = Vec::with_capacity(topo.all_cpus.len());
        let mut per_cpu_max_khz = Vec::with_capacity(topo.all_cpus.len());
        for &cpu in &topo.all_cpus {
            let is_eff = topo.is_hybrid && topo.eff_cpus.contains(&cpu);
            let epp = if idle_quiet && profile != PowerProfile::Performance {
                if is_eff && ac_balanced_idle {
                    // On AC in Balanced Idle, keep LP-E cores responsive for background builds
                    // while P-cores drop to "power" EPP and sleep in C10.
                    s.e_core_epp.clone()
                } else {
                    // Nobody touching keyboard/mouse and no active media/CLI boost: let P-cores
                    // (and battery LP-E) glide down to 400 MHz and deep C-states immediately.
                    "power".to_string()
                }
            } else if is_eff {
                s.e_core_epp.clone()
            } else {
                s.p_core_epp.clone()
            };
            let max_khz = if is_eff && eff_lpe_mhz > 0 {
                Some(eff_lpe_mhz.saturating_mul(1000))
            } else if !is_eff && s.p_core_max_freq_mhz > 0 {
                Some(s.p_core_max_freq_mhz.saturating_mul(1000))
            } else {
                None
            };
            per_cpu_epp.push((cpu, epp));
            per_cpu_max_khz.push((cpu, max_khz));
        }
        DesiredSysfs {
            no_turbo: !want_turbo
                || (idle_quiet && !ac_balanced_idle && profile != PowerProfile::Performance),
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
        let eff_other_cpus = resolve_other_cpus(profile, on_ac, idle_quiet, bg_pool_override, cfg);
        let passthrough = !idle_quiet && s.is_passthrough() && eff_other_cpus == CpuPool::All;

        if class == ProcessClass::Exempt || passthrough {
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

        // Threads spawned by a boosted VIP app, a demoted BG process, or surviving a daemon
        // restart inherit `vip_nice` (-5) or `other_nice` (+5/+10/+15/+19). Normalize any
        // lapmode-managed nice back to 0 so profile transitions (or passthrough Performance)
        // restore default scheduling priority, while leaving custom user nice and RT/audio
        // threads (<= -10) untouched.
        let is_lapmode_managed_nice = (current_nice < 0
            && (current_nice == cfg.power_saver.vip_nice
                || current_nice == cfg.balanced.vip_nice
                || current_nice == cfg.balanced_ac.vip_nice
                || current_nice == cfg.performance.vip_nice))
            || (current_nice > 0
                && (current_nice == cfg.power_saver.other_nice
                    || current_nice == cfg.balanced.other_nice
                    || current_nice == cfg.balanced_ac.other_nice
                    || current_nice == cfg.performance.other_nice
                    || current_nice == 10));
        let recorded_nice = if is_lapmode_managed_nice {
            0
        } else {
            current_nice
        };
        let orig_nice = *self.original_nice.entry(key).or_insert(recorded_nice);
        if matches!(class, ProcessClass::Other | ProcessClass::BackgroundDrm) && orig_nice <= -10 {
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
            ProcessClass::BackgroundDrm => {
                let cpu_pool = if eff_other_cpus == CpuPool::All {
                    CpuPool::All
                } else {
                    CpuPool::Eff
                };
                ThreadTarget {
                    cpu_pool,
                    uclamp_min: 0,
                    uclamp_max: 1024,
                    nice: Some(orig_nice),
                }
            }
            ProcessClass::Other => {
                let desired_nice = orig_nice.max(s.other_nice);
                ThreadTarget {
                    cpu_pool: eff_other_cpus,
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
    fn timed_boost_expires_and_untimed_boost_lasts_until_exit() {
        let mut ov = RuntimeOverlays::default();
        let t0 = Instant::now();
        let live: HashSet<i32> = [10, 20].into();
        ov.boost_pid(20, t0, 0);
        ov.boost_pid(10, t0, 60);
        assert_eq!(ov.boost_entries(t0), ["10:60", "20:0"]);
        assert_eq!(ov.next_deadline(), Some(t0 + Duration::from_secs(60)));

        ov.prune(t0 + Duration::from_secs(59), &live);
        assert_eq!(ov.boosted_pids.len(), 2);
        ov.prune(t0 + Duration::from_secs(60), &live);
        assert_eq!(ov.boost_entries(t0), ["20:0"]);
        assert_eq!(ov.next_deadline(), None);
        ov.prune(t0, &[10].into());
        assert!(ov.boosted_pids.is_empty());

        // Boosting again without a duration removes the limit.
        ov.boost_pid(10, t0, 60);
        ov.boost_pid(10, t0, 0);
        assert_eq!(ov.boost_entries(t0), ["10:0"]);
        ov.boost_pid(10, t0, u64::MAX);
        assert_eq!(ov.boost_entries(t0), ["10:0"]);
        ov.unboost_pid(10);
        assert!(ov.boost_entries(t0).is_empty());
    }

    #[test]
    fn boost_target_matches_pid_or_topmost_processes_by_name() {
        let cg = "0::/user.slice/user-1000.slice/term.scope";
        let procs = vec![
            mk_proc(100, 1, "make", Some("make"), cg),
            mk_proc(101, 100, "sh", Some("bash"), cg),
            mk_proc(102, 101, "make", Some("make"), cg),
            mk_proc(200, 1, "make", Some("make"), cg),
        ];
        let pids = |t: &str| -> Vec<i32> {
            resolve_boost_target(&procs, t).iter().map(|p| p.pid).collect()
        };
        assert_eq!(pids("Make"), [100, 200]);
        assert_eq!(pids("bash"), [101]);
        assert_eq!(pids("102"), [102]);
        assert!(pids("mak").is_empty());
        assert!(pids("999").is_empty());
    }

    #[test]
    fn boost_reaches_container_children_only_from_inside_the_container() {
        let cfg = Config::default();
        let term = "0::/user.slice/user-1000.slice/term.scope";
        let ctr = "0::/user.slice/user-1000.slice/libpod-abc.scope/container";
        let procs = vec![
            mk_proc(100, 1, "podman", Some("podman"), term),
            mk_proc(200, 100, "cargo", Some("cargo"), ctr),
            mk_proc(201, 200, "rustc", Some("rustc"), ctr),
        ];
        let classify = |pid| {
            let mut ov = RuntimeOverlays::default();
            ov.boosted_pids.insert(pid);
            classify_processes(&procs, &cfg, &ov)
        };
        assert_ne!(classify(100)[&201], ProcessClass::Vip);
        assert_eq!(classify(200)[&201], ProcessClass::Vip);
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
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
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
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-active.scope",
        );
        active_agy.tty_nr = pts21;
        active_agy.pgrp = 1058637;
        active_agy.tpgid = 1058637;

        let mut inactive_btop = mk_proc(
            984252,
            372127,
            "btop",
            Some("btop"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-dde8c4cc.scope",
        );
        inactive_btop.tty_nr = pts6;
        inactive_btop.pgrp = 984252;
        inactive_btop.tpgid = 984252;

        let procs = vec![
            mk_proc(
                1267230,
                1,
                "pytty",
                Some("pytty"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-com.perkelelabs.PyTTY-2545999762.scope",
            ),
            mk_proc(
                1267253,
                1,
                "pytty-host-agen",
                Some("pytty-host-agent"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/flatpak-session-helper.service",
            ),
            active_agy,
            inactive_btop,
            mk_proc(
                531007,
                385405,
                "ping",
                Some("ping"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-8426ac4a.scope",
            ),
            mk_proc(
                1294291,
                1294013,
                "podman",
                Some("podman"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-c4b0d759.scope",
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
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-com.perkelelabs.PyTTY-2545999762.scope",
            ),
        ];

        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&1267230], ProcessClass::Vip); // pytty UI
        assert_eq!(map[&1267253], ProcessClass::Vip); // pytty-host-agent PTY bridge
        assert_eq!(map[&1058637], ProcessClass::Vip); // active typed-in agy pane!
        assert_eq!(map[&984252], ProcessClass::Other); // inactive btop tab -> LP-E
        assert_eq!(map[&531007], ProcessClass::Other); // ping -> LP-E
        assert_eq!(map[&1294291], ProcessClass::Other); // podman -> LP-E
        assert_eq!(map[&1300271], ProcessClass::Other); // container rustc -> LP-E
        assert_eq!(map[&1267999], ProcessClass::Other); // idle child zsh -> LP-E
    }

    #[test]
    fn focused_pytty_boosts_tyttyy_server_active_tab_and_fresh_tabs_only() {
        let cfg = Config::default();
        let pts = |minor: i32| (136 << 8) | minor;
        let app = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        let mk = |pid: i32, ppid: i32, name: &str, unit: &str, tty: i32, start: u64| {
            let mut p = mk_proc(pid, ppid, name, Some(name), &format!("{app}/{unit}"));
            p.tty_nr = tty;
            p.pgrp = pid;
            p.tpgid = if tty > 0 { pid } else { -1 };
            p.starttime = start;
            p
        };
        let holder =
            |id: &str| format!("app-com.perkelelabs.Tyttyy.slice/tyttyy-holder-{id}.scope");
        let procs = vec![
            mk(100, 1, "tyttyy", "flatpak-session-helper.service", 0, 10),
            // Active tab.
            mk(200, 1, "tyttyy", &holder("a"), 0, 20),
            mk(201, 200, "zsh", &holder("a"), pts(1), 20),
            // Old inactive tab.
            mk(300, 1, "tyttyy", &holder("b"), 0, 20),
            mk(301, 300, "claude", &holder("b"), pts(2), 20),
            // Tab opened two seconds ago, nothing typed yet.
            mk(400, 100, "tyttyy", &holder("c"), 0, 99_800),
            mk(401, 400, "zsh", &holder("c"), pts(3), 99_801),
            // New process in an old inactive tab is not a new tab.
            mk(302, 301, "rg", &holder("b"), 0, 99_900),
        ];
        assert_eq!(eligible_terminal_pty_minors(&procs), HashSet::from([1, 2, 3]));

        let mut ov = RuntimeOverlays {
            uptime_ticks: Some(100_000),
            ..Default::default()
        };
        ov.active_pty_minors.insert(1);
        ov.set_focus(
            FocusTarget {
                pid: Some(50),
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
            },
            Instant::now(),
            Duration::ZERO,
        );
        let map = classify_processes(&procs, &cfg, &ov);
        for pid in [100, 200, 201, 400, 401] {
            assert_eq!(map[&pid], ProcessClass::Vip, "pid {pid}");
        }
        for pid in [300, 301, 302] {
            assert_eq!(map[&pid], ProcessClass::Other, "pid {pid}");
        }

        ov.set_focus(
            FocusTarget {
                pid: Some(9000),
                tokens: vec!["firefox".into()],
            },
            Instant::now(),
            Duration::ZERO,
        );
        let map = classify_processes(&procs, &cfg, &ov);
        assert!(map.values().all(|c| *c == ProcessClass::Other));
    }

    #[test]
    fn focused_terminal_helper_in_spawn_scope_is_vip_without_inheriting_to_children() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(4836),
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
            },
            Instant::now(),
            Duration::from_secs(0),
        );

        let procs = vec![
            mk_proc(
                4836,
                1,
                "pytty",
                Some("pytty"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-com.perkelelabs.PyTTY-1143919154.scope",
            ),
            mk_proc(
                5341,
                1442,
                "exe",
                Some("pytty-host-agent"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-dbf3c409.scope",
            ),
            mk_proc(
                5446,
                5341,
                "zsh",
                Some("zsh"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-11111111.scope",
            ),
            mk_proc(
                5500,
                5341,
                "podman",
                Some("podman"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-22222222.scope",
            ),
            mk_proc(
                6000,
                5999,
                "pytty-host-agen",
                Some("pytty-host-agent"),
                "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abc.scope/container",
            ),
        ];

        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&4836], ProcessClass::Vip);
        assert_eq!(map[&5341], ProcessClass::Vip);
        assert_eq!(map[&5446], ProcessClass::Other);
        assert_eq!(map[&5500], ProcessClass::Other);
        assert_eq!(map[&6000], ProcessClass::Other);

        // Moving focus away without grace drops pytty-host-agent --ptyd back to Other.
        ov.set_focus(
            FocusTarget {
                pid: Some(9000),
                tokens: vec!["firefox".into()],
            },
            Instant::now(),
            Duration::from_secs(0),
        );
        let unfocused_map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(unfocused_map[&5341], ProcessClass::Other);
    }

    #[test]
    fn focused_gui_app_in_terminal_spawn_scope_is_vip_without_boosting_shells_or_containers() {
        let cfg = Config::default();
        let spawn_scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-82e393d0.scope";
        let procs = vec![
            mk_proc(2722280, 1, "firefox", Some("firefox"), spawn_scope),
            mk_proc(2722725, 2722280, "forkserver", Some("firefox"), spawn_scope),
            mk_proc(
                3371717,
                2722725,
                "Isolated Web Co",
                Some("firefox"),
                spawn_scope,
            ),
            mk_proc(
                5446,
                1,
                "zsh",
                Some("zsh"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-11111111.scope",
            ),
            mk_proc(
                5500,
                5446,
                "podman",
                Some("podman"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-11111111.scope",
            ),
            mk_proc(
                5600,
                5446,
                "btop",
                Some("btop"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-22222222.scope",
            ),
            mk_proc(
                7000,
                1,
                "chrome",
                Some("chrome"),
                "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abc.scope/container",
            ),
        ];

        // 1. Focused by PID and token: Firefox main, forkserver, and content process are VIP.
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(2722280),
                tokens: vec!["org.mozilla.firefox".into(), "firefox".into()],
            },
            Instant::now(),
            Duration::from_secs(0),
        );
        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&2722280], ProcessClass::Vip);
        assert_eq!(map[&2722725], ProcessClass::Vip);
        assert_eq!(map[&3371717], ProcessClass::Vip);
        assert_eq!(map[&5446], ProcessClass::Other);
        assert_eq!(map[&5500], ProcessClass::Other);
        assert_eq!(map[&5600], ProcessClass::Other);
        assert_eq!(map[&7000], ProcessClass::Other);
        assert!(process_matches_current_focus(&procs[0], &ov));
        assert!(process_matches_current_focus(&procs[1], &ov));
        assert!(process_matches_current_focus(&procs[2], &ov));
        assert!(!process_matches_current_focus(&procs[3], &ov));

        // 2. Focused by token only (pid = None): still boosts Firefox tree in -spawn- scope.
        ov.set_focus(
            FocusTarget {
                pid: None,
                tokens: vec!["org.mozilla.firefox".into(), "firefox".into()],
            },
            Instant::now(),
            Duration::from_secs(0),
        );
        let map_token = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map_token[&2722280], ProcessClass::Vip);
        assert_eq!(map_token[&2722725], ProcessClass::Vip);
        assert_eq!(map_token[&3371717], ProcessClass::Vip);
        assert!(process_matches_current_focus(&procs[0], &ov));

        // 3. Switching focus to PyTTY (0s grace) drops Firefox tree back to Other.
        ov.set_focus(
            FocusTarget {
                pid: Some(4836),
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
            },
            Instant::now(),
            Duration::from_secs(0),
        );
        let map_pytty = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map_pytty[&2722280], ProcessClass::Other);
        assert_eq!(map_pytty[&2722725], ProcessClass::Other);
        assert_eq!(map_pytty[&3371717], ProcessClass::Other);
        assert!(!process_matches_current_focus(&procs[0], &ov));

        // 4. Containerized browser never receives automatic focus VIP even when focused.
        ov.set_focus(
            FocusTarget {
                pid: Some(7000),
                tokens: vec!["chrome".into()],
            },
            Instant::now(),
            Duration::from_secs(0),
        );
        let map_chrome = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map_chrome[&7000], ProcessClass::Other);
        assert!(!process_matches_current_focus(&procs[6], &ov));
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
        assert_eq!(t_other.cpu_pool, CpuPool::All);
        assert_eq!(t_other.uclamp_max, 256);
        assert_eq!(t_other.nice, Some(15));

        // On AC power in Balanced, background runs at higher uclamp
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
        assert_eq!(t_other_ac.cpu_pool, CpuPool::All);
        assert_eq!(t_other_ac.uclamp_max, 1024);
        assert_eq!(t_other_ac.nice, Some(5));

        // Live BG pool override moves BG thread immediately without changing profile
        let t_other_1 = st
            .plan_thread(
                other,
                ProcessClass::Other,
                5,
                PowerProfile::Balanced,
                true,
                false,
                Some(CpuPool::EffSingle),
                &cfg,
            )
            .unwrap();
        assert_eq!(t_other_1.cpu_pool, CpuPool::EffSingle);

        // Default Performance keeps VIP on P-cores with interactive priority while
        // unlocking background threads onto all cores at nice +10.
        assert_eq!(
            st.plan_thread(
                vip,
                ProcessClass::Vip,
                -5,
                PowerProfile::Performance,
                false,
                false,
                None,
                &cfg,
            ),
            None
        );
        let p_other = st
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
        assert_eq!(p_other.cpu_pool, CpuPool::All);
        assert_eq!(p_other.uclamp_min, 0);
        assert_eq!(p_other.uclamp_max, 1024);
        assert_eq!(p_other.nice, Some(19));

        // Draining restores both tracked threads to default kernel state
        let restored = st.drain_restore_all();
        assert_eq!(restored.len(), 2);
        for (_, target) in restored {
            assert_eq!(target.cpu_pool, CpuPool::All);
            assert_eq!(target.nice, Some(0));
        }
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

        // A child thread spawned while its parent had vip_nice = -5 must still be demoted!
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
        assert_eq!(t_tab.cpu_pool, CpuPool::All);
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
                (4, "balance_performance".into()),
                (5, "balance_performance".into()),
            ]
        );
        assert_eq!(
            sys_bal_ac.per_cpu_max_khz,
            vec![(0, None), (1, None), (4, None), (5, None)]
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

        // On AC during idle_quiet in balanced: P-cores relax to "power" EPP while LP-E stays
        // uncapped with turbo enabled and balance_performance EPP for background builds.
        let sys_idle_ac =
            PolicyState::desired_sysfs(PowerProfile::Balanced, true, true, None, None, &cfg, &topo);
        assert!(!sys_idle_ac.no_turbo);
        assert_eq!(
            sys_idle_ac.per_cpu_epp,
            vec![
                (0, "power".into()),
                (1, "power".into()),
                (4, "balance_performance".into()),
                (5, "balance_performance".into()),
            ]
        );
        assert_eq!(
            sys_idle_ac.per_cpu_max_khz,
            vec![(0, None), (1, None), (4, None), (5, None)]
        );

        // Explicit turbo_override=false during AC balanced idle_quiet still disables turbo.
        let sys_idle_ac_no_turbo = PolicyState::desired_sysfs(
            PowerProfile::Balanced,
            true,
            true,
            None,
            Some(false),
            &cfg,
            &topo,
        );
        assert!(sys_idle_ac_no_turbo.no_turbo);

        // PowerSaver on AC during idle_quiet still disables turbo and sets all cores to "power".
        let sys_idle_ac_eco = PolicyState::desired_sysfs(
            PowerProfile::PowerSaver,
            true,
            true,
            None,
            None,
            &cfg,
            &topo,
        );
        assert!(sys_idle_ac_eco.no_turbo);
        assert_eq!(
            sys_idle_ac_eco.per_cpu_epp,
            vec![
                (0, "power".into()),
                (1, "power".into()),
                (4, "power".into()),
                (5, "power".into()),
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
        assert_eq!(t_active.cpu_pool, CpuPool::Perf);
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
        assert_eq!(bg_active.cpu_pool, CpuPool::All);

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

        // Background drops automatically to e-1 on battery during idle_quiet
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

        // Wakeup restores compositor to P-cores and background to all cores on battery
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
        assert_eq!(t_wake.cpu_pool, CpuPool::Perf);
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
        assert_eq!(bg_wake.cpu_pool, CpuPool::All);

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
                (4, Some(1_400_000)),
                (5, Some(1_400_000)),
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
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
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
                comm: "pytty".into(),
                exe_name: Some("pytty".into()),
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty.scope".into(),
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
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-1.scope".into(),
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
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-1.scope".into(),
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
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-1.scope".into(),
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
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-2.scope".into(),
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
                cgroup: "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-2.scope".into(),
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
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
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
    fn cold_start_boosts_dbus_activated_flatpak_and_new_app_from_old_launcher() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(10),
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );
        ov.uptime_ticks = Some(100_000);

        let procs = vec![
            // Old petlauncher (age = 500s) launching a fresh LibreOffice app scope (age = 1s)
            ProcessSnapshot {
                pid: 50,
                ppid: 1,
                pgrp: 50,
                tty_nr: 0,
                tpgid: -1,
                starttime: 50_000,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "petlauncher".into(),
                exe_name: Some("petlauncher".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-pet.repo.Petlauncher-50.scope".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 51,
                ppid: 50,
                pgrp: 51,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "libreoffice".into(),
                exe_name: Some("soffice.bin".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-libreoffice-51.scope".into(),
                is_kernel_thread: false,
            },
            // Fresh D-Bus-activated `flatpak run org.telegram.desktop` (age = 1s)
            ProcessSnapshot {
                pid: 100,
                ppid: 1,
                pgrp: 100,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "flatpak".into(),
                exe_name: Some("flatpak".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/dbus-:1.2-org.telegram.desktop@4.service".into(),
                is_kernel_thread: false,
            },
            // Fresh bwrap + Telegram spawned into app-flatpak-*.scope (age = 0.5s)
            ProcessSnapshot {
                pid: 101,
                ppid: 100,
                pgrp: 101,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_950,
                num_threads: 1,
                cpu_ticks: 0,
                comm: "bwrap".into(),
                exe_name: Some("bwrap".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.telegram.desktop-2627.scope".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 102,
                ppid: 101,
                pgrp: 101,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_960,
                num_threads: 16,
                cpu_ticks: 0,
                comm: "Telegram".into(),
                exe_name: Some("Telegram".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.telegram.desktop-2627.scope".into(),
                is_kernel_thread: false,
            },
            // Fresh flatpak launcher inside app-gnome-*.scope (e.g. non-DBusActivatable Flatpak)
            ProcessSnapshot {
                pid: 110,
                ppid: 1,
                pgrp: 110,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_920,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "flatpak".into(),
                exe_name: Some("flatpak".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-com.slack.Slack-110.scope".into(),
                is_kernel_thread: false,
            },
            // Old dbus-*.service spawning a fresh worker in the SAME dbus-*.service -> must stay Other!
            ProcessSnapshot {
                pid: 200,
                ppid: 1,
                pgrp: 200,
                tty_nr: 0,
                tpgid: -1,
                starttime: 50_000,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "nautilus".into(),
                exe_name: Some("nautilus".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/dbus-:1.2-org.gnome.Nautilus@0.service".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 201,
                ppid: 200,
                pgrp: 200,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "glycin-loader".into(),
                exe_name: Some("glycin-loader".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/dbus-:1.2-org.gnome.Nautilus@0.service".into(),
                is_kernel_thread: false,
            },
            // Background flatpak in system.slice, gnome-software.service, and terminal scope -> Other!
            ProcessSnapshot {
                pid: 300,
                ppid: 1,
                pgrp: 300,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "flatpak".into(),
                exe_name: Some("flatpak".into()),
                cgroup: "0::/system.slice/flatpak-update.service".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 301,
                ppid: 1,
                pgrp: 301,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "flatpak".into(),
                exe_name: Some("flatpak".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/gnome-software.service".into(),
                is_kernel_thread: false,
            },
            ProcessSnapshot {
                pid: 302,
                ppid: 1,
                pgrp: 302,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "flatpak".into(),
                exe_name: Some("flatpak".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-302.scope".into(),
                is_kernel_thread: false,
            },
            // Fresh localsearch/tracker-miner inside dbus-*.service -> must stay Other!
            ProcessSnapshot {
                pid: 310,
                ppid: 1,
                pgrp: 310,
                tty_nr: 0,
                tpgid: -1,
                starttime: 99_900,
                num_threads: 2,
                cpu_ticks: 0,
                comm: "localsearch-3".into(),
                exe_name: Some("localsearch".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/dbus-:1.2-org.freedesktop.LocalSearch3@0.service".into(),
                is_kernel_thread: false,
            },
            // flatpak-session-helper (15-char kernel comm) -> Exempt!
            ProcessSnapshot {
                pid: 400,
                ppid: 1,
                pgrp: 400,
                tty_nr: 0,
                tpgid: -1,
                starttime: 50_000,
                num_threads: 4,
                cpu_ticks: 0,
                comm: "flatpak-session".into(),
                exe_name: Some("flatpak-session-helper".into()),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/flatpak-session-helper.service".into(),
                is_kernel_thread: false,
            },
        ];

        let classes = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes.get(&50), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&51), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&100), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&101), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&102), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&110), Some(&ProcessClass::Vip));
        assert_eq!(classes.get(&200), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&201), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&300), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&301), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&302), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&310), Some(&ProcessClass::Other));
        assert_eq!(classes.get(&400), Some(&ProcessClass::Exempt));

        // 11 seconds later -> cold-start boost expires
        ov.uptime_ticks = Some(101_100);
        let classes_after = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes_after.get(&51), Some(&ProcessClass::Other));
        assert_eq!(classes_after.get(&100), Some(&ProcessClass::Other));
        assert_eq!(classes_after.get(&101), Some(&ProcessClass::Other));
        assert_eq!(classes_after.get(&102), Some(&ProcessClass::Other));
        assert_eq!(classes_after.get(&110), Some(&ProcessClass::Other));
    }

    #[test]
    fn is_app_launch_cgroup_dir_filters_scopes_and_dbus_services() {
        assert!(is_app_launch_cgroup_dir(
            "app-flatpak-org.telegram.desktop-123.scope"
        ));
        assert!(is_app_launch_cgroup_dir("app-gnome-firefox-456.scope"));
        assert!(is_app_launch_cgroup_dir(
            "dbus-:1.2-org.telegram.desktop@4.service"
        ));

        assert!(!is_app_launch_cgroup_dir("libpod-abc.scope"));
        assert!(!is_app_launch_cgroup_dir("pytty-spawn-123.scope"));
        assert!(!is_app_launch_cgroup_dir("gnome-software.service"));
        assert!(!is_app_launch_cgroup_dir("flatpak-session-helper.service"));
        assert!(!is_app_launch_cgroup_dir("app-com.perkelelabs.PyTTY.slice"));
        assert!(!is_app_launch_cgroup_dir("dbus.socket"));
    }

    #[test]
    fn launch_settle_schedule_arms_without_starving_and_consumes_due() {
        let t0 = Instant::now();
        let mut sched = LaunchSettleSchedule::default();
        assert_eq!(sched.next_deadline(), None);
        assert!(!sched.consume_due(t0));

        sched.trigger(t0);
        assert_eq!(
            sched.next_deadline(),
            Some(t0 + Duration::from_millis(LaunchSettleSchedule::FAST_MS))
        );

        // Rapid second trigger 60ms later must keep the earlier 120ms fast deadline
        // while extending the 500ms slow settle deadline.
        let t1 = t0 + Duration::from_millis(60);
        sched.trigger(t1);
        assert_eq!(
            sched.next_deadline(),
            Some(t0 + Duration::from_millis(LaunchSettleSchedule::FAST_MS))
        );

        assert!(!sched.consume_due(t1 + Duration::from_millis(10)));
        assert!(sched.consume_due(t0 + Duration::from_millis(LaunchSettleSchedule::FAST_MS)));
        assert_eq!(
            sched.next_deadline(),
            Some(t1 + Duration::from_millis(LaunchSettleSchedule::SLOW_MS))
        );

        assert!(sched.consume_due(t1 + Duration::from_millis(LaunchSettleSchedule::SLOW_MS)));
        assert_eq!(sched.next_deadline(), None);

        sched.trigger(t0);
        sched.clear();
        assert_eq!(sched.next_deadline(), None);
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
            // bareland + pytty + zsh + agy on tty3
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
                "pytty",
                Some("pytty"),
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
    fn platform_profile_drift_corrects_drops_and_stuck_performance() {
        use PowerProfile::*;
        let choices = ["low-power", "balanced", "performance"].map(String::from);
        let fix = |base, effective, on_ac, cur| {
            platform_profile_drift_fix(base, effective, on_ac, cur, &choices)
        };
        assert_eq!(
            fix(Performance, Performance, true, "low-power").as_deref(),
            Some("performance")
        );
        assert_eq!(
            fix(Balanced, Balanced, true, "low-power").as_deref(),
            Some("balanced")
        );
        assert_eq!(fix(Performance, Performance, true, "performance"), None);
        assert_eq!(fix(Balanced, Balanced, false, "low-power"), None);
        assert_eq!(fix(PowerSaver, PowerSaver, true, "balanced"), None);
        assert_eq!(
            fix(Balanced, Balanced, true, "performance").as_deref(),
            Some("balanced")
        );
        assert_eq!(
            fix(Balanced, Balanced, false, "performance").as_deref(),
            Some("low-power")
        );
        assert_eq!(
            fix(PowerSaver, PowerSaver, true, "performance").as_deref(),
            Some("low-power")
        );
        assert_eq!(fix(Balanced, Performance, true, "performance"), None);
        // Temporary overrides have their own save/restore path.
        assert_eq!(fix(Balanced, Performance, true, "low-power"), None);
        assert_eq!(fix(Performance, Performance, true, "custom"), None);
    }

    #[test]
    fn platform_profile_tracker_reports_settling_window() {
        let now = Instant::now();
        let mut t = PlatformProfileHotkeyTracker::new(Some("performance".into()), true);
        assert!(!t.is_settling(now));
        t.note_ac_change(true, now);
        assert!(t.is_settling(now + Duration::from_millis(100)));
        assert!(!t.is_settling(now + Duration::from_millis(PLATFORM_PROFILE_AC_GRACE_MS)));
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

        // Saved value was already stuck at "performance" -> restores what the base expects
        assert_eq!(
            resolve_platform_profile_restore(
                PowerProfile::Balanced,
                true,
                "performance",
                PowerProfile::Balanced,
                true,
                &choices
            )
            .as_deref(),
            Some("balanced")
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

        // Baseline after removing obs VIP: idle_quiet returns to true
        ov.remove_session_vip("obs".into());
        let classes_baseline = classify_processes(&procs, &cfg, &ov);
        assert!(is_idle_quiet(
            &ov,
            PowerProfile::Balanced,
            &procs,
            &classes_baseline,
            &cfg
        ));

        // User-slice process spoofed as `fprintd` must NOT suppress p-sleep
        let mut procs_with_fake_fprintd = procs.clone();
        procs_with_fake_fprintd.push(mk_proc(
            299,
            1000,
            "fprintd",
            Some("fprintd"),
            "0::/user.slice/user-1000.slice/app.slice/app-fake.scope",
        ));
        let classes_fake_fp = classify_processes(&procs_with_fake_fprintd, &cfg, &ov);
        assert!(!has_active_auth_daemon(&procs_with_fake_fprintd));
        assert!(is_idle_quiet(
            &ov,
            PowerProfile::Balanced,
            &procs_with_fake_fprintd,
            &classes_fake_fp,
            &cfg
        ));

        // Real system fprintd.service during fingerprint unlock keeps gnome-shell off LP-E p-sleep
        let mut procs_with_fprintd = procs.clone();
        procs_with_fprintd.push(mk_proc(
            300,
            1,
            "fprintd",
            Some("fprintd"),
            "0::/system.slice/fprintd.service",
        ));
        let classes_fp = classify_processes(&procs_with_fprintd, &cfg, &ov);
        assert!(has_active_auth_daemon(&procs_with_fprintd));
        assert!(!is_idle_quiet(
            &ov,
            PowerProfile::Balanced,
            &procs_with_fprintd,
            &classes_fp,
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

    #[test]
    fn focused_vip_pins_to_perf_cores_in_balanced_and_eco_to_evict_from_lpe() {
        let cfg = Config::default();
        let mut st = PolicyState::default();
        let browser = ThreadKey {
            tid: 9001,
            starttime: 55,
        };

        // Backgrounded browser may use any core so it cannot starve while holding kernel locks
        let bg = st
            .plan_thread(
                browser,
                ProcessClass::Other,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bg.cpu_pool, CpuPool::All);

        // Focusing browser in Balanced (battery) must target `CpuPool::Perf` (P-cores only),
        // forcing immediate kernel migration off throttled LP-E cores instead of widening to All.
        let fg_bat = st
            .plan_thread(
                browser,
                ProcessClass::Vip,
                15,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(fg_bat.cpu_pool, CpuPool::Perf);
        assert_eq!(fg_bat.nice, Some(-5));

        // Same on AC (`balanced-ac`) and Power Saver (`power-saver`)
        assert_eq!(
            cfg.profile_settings_for(PowerProfile::Balanced, true)
                .vip_cpus,
            CpuPool::Perf
        );
        assert_eq!(
            cfg.profile_settings_for(PowerProfile::PowerSaver, false)
                .vip_cpus,
            CpuPool::Perf
        );
        // Default Performance keeps focused VIP on P-cores (unchanged from Balanced)
        // while moving background work to all cores at lower scheduling priority.
        assert_eq!(
            st.plan_thread(
                browser,
                ProcessClass::Vip,
                -5,
                PowerProfile::Performance,
                false,
                false,
                None,
                &cfg,
            ),
            None
        );
        let bg = ThreadKey {
            tid: 9002,
            starttime: 56,
        };
        let bg_perf = st
            .plan_thread(
                bg,
                ProcessClass::Other,
                0,
                PowerProfile::Performance,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bg_perf.cpu_pool, CpuPool::All);
        assert_eq!(bg_perf.nice, Some(19));
    }

    #[test]
    fn orphaned_low_battery_hold_policy() {
        let gsd_hold = PpdHold {
            app_id: GSD_POWER_APP_ID.to_string(),
            profile: "power-saver".to_string(),
            reason: "Low battery level".to_string(),
        };
        let agentleman_hold = PpdHold {
            app_id: "agentleman".to_string(),
            profile: "power-saver".to_string(),
            reason: "Lid closed".to_string(),
        };

        // Clears orphaned gsd-power hold on AC when base profile is balanced or performance.
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced),
                std::slice::from_ref(&gsd_hold),
            ),
            Some(PowerProfile::Balanced)
        );
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Performance),
                std::slice::from_ref(&gsd_hold),
            ),
            Some(PowerProfile::Performance)
        );

        // Does not clear on battery.
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                false,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced),
                std::slice::from_ref(&gsd_hold),
            ),
            None
        );

        // Does not clear when user manually chose power-saver or base profile is unknown.
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::PowerSaver),
                std::slice::from_ref(&gsd_hold),
            ),
            None
        );
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                None,
                std::slice::from_ref(&gsd_hold),
            ),
            None
        );

        // Does not clear when holds is empty.
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced),
                &[],
            ),
            None
        );

        // Does not clear when another app holds power-saver (alone or alongside gsd-power).
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced),
                std::slice::from_ref(&agentleman_hold),
            ),
            None
        );
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced),
                &[gsd_hold.clone(), agentleman_hold],
            ),
            None
        );

        // Does not clear non-power-saver hold.
        let gsd_perf_hold = PpdHold {
            app_id: GSD_POWER_APP_ID.to_string(),
            profile: "performance".to_string(),
            reason: "Other".to_string(),
        };
        assert_eq!(
            should_clear_orphaned_low_battery_hold(
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced),
                &[gsd_perf_hold],
            ),
            None
        );
    }

    #[test]
    fn orphaned_hold_tracker_respects_grace_cooldown_and_reset() {
        let mut tracker = OrphanedHoldTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.next_deadline(), None);

        // Enters candidate state on AC + PowerSaver + Balanced base: waits 3s grace.
        assert_eq!(
            tracker.poll_due(
                t0,
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(
            tracker.next_deadline(),
            Some(t0 + Duration::from_secs(ORPHANED_HOLD_AC_GRACE_SECS))
        );

        // Still within 3s grace.
        assert_eq!(
            tracker.poll_due(
                t0 + Duration::from_secs(2),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );

        // At 3s grace: fires first query and sets 5s cooldown.
        let t3 = t0 + Duration::from_secs(3);
        assert_eq!(
            tracker.poll_due(
                t3,
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            Some(PowerProfile::Balanced)
        );
        assert_eq!(
            tracker.next_deadline(),
            Some(t3 + Duration::from_secs(ORPHANED_HOLD_CHECK_COOLDOWN_SECS))
        );

        // Within 5s cooldown: suppressed.
        assert_eq!(
            tracker.poll_due(
                t3 + Duration::from_secs(4),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );

        // After 5s cooldown: fires again.
        let t8 = t3 + Duration::from_secs(5);
        assert_eq!(
            tracker.poll_due(
                t8,
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            Some(PowerProfile::Balanced)
        );

        // Unplugging resets tracker immediately; replugging restarts 3s grace.
        assert_eq!(
            tracker.poll_due(
                t8 + Duration::from_secs(1),
                false,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(tracker.next_deadline(), None);

        let t10 = t8 + Duration::from_secs(2);
        assert_eq!(
            tracker.poll_due(
                t10,
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(
            tracker.next_deadline(),
            Some(t10 + Duration::from_secs(ORPHANED_HOLD_AC_GRACE_SECS))
        );

        // Profile leaving power-saver also resets.
        assert_eq!(
            tracker.poll_due(
                t10 + Duration::from_secs(3),
                true,
                PowerProfile::Balanced,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(tracker.next_deadline(), None);

        // note_restore_err backs off (5s -> 10s -> 20s).
        let t20 = t10 + Duration::from_secs(10);
        assert_eq!(
            tracker.poll_due(
                t20,
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        let t23 = t20 + Duration::from_secs(3);
        assert_eq!(
            tracker.poll_due(
                t23,
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            Some(PowerProfile::Balanced)
        );
        tracker.note_restore_err(t23);
        assert_eq!(tracker.next_deadline(), Some(t23 + Duration::from_secs(10)));
        assert_eq!(
            tracker.poll_due(
                t23 + Duration::from_secs(9),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(
            tracker.poll_due(
                t23 + Duration::from_secs(10),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            Some(PowerProfile::Balanced)
        );

        // note_restore_ok enforces 60s hold-off even if power-saver returns right away.
        let t33 = t23 + Duration::from_secs(10);
        tracker.note_restore_ok(t33);
        assert_eq!(tracker.next_deadline(), None);
        assert_eq!(
            tracker.poll_due(
                t33 + Duration::from_secs(1),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(
            tracker.next_deadline(),
            Some(t33 + Duration::from_secs(ORPHANED_HOLD_RESTORE_COOLDOWN_SECS))
        );
        assert_eq!(
            tracker.poll_due(
                t33 + Duration::from_secs(59),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            None
        );
        assert_eq!(
            tracker.poll_due(
                t33 + Duration::from_secs(60),
                true,
                PowerProfile::PowerSaver,
                Some(PowerProfile::Balanced)
            ),
            Some(PowerProfile::Balanced)
        );
    }

    #[test]
    fn nested_agent_pty_and_kmscon_are_ineligible_while_direct_terminal_tab_is_eligible() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["com.perkelelabs.pytty".into(), "pytty".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );

        let pts5 = (136 << 8) | 5;
        let pts6 = (136 << 8) | 6;
        let pts17 = (136 << 8) | 17;
        let pts0 = 136 << 8;

        // Direct terminal host agent -> zsh -> nvim on pts/5 (eligible)
        let mut host_agent = mk_proc(
            50,
            1,
            "pytty-host-agen",
            Some("pytty-host-agent"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-a.scope",
        );
        host_agent.tty_nr = 0;

        let mut direct_zsh = mk_proc(
            51,
            50,
            "zsh",
            Some("zsh"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-5.scope",
        );
        direct_zsh.tty_nr = pts5;
        direct_zsh.pgrp = 51;
        direct_zsh.tpgid = 52;

        let mut direct_nvim = mk_proc(
            52,
            51,
            "nvim",
            Some("nvim"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-5.scope",
        );
        direct_nvim.tty_nr = pts5;
        direct_nvim.pgrp = 52;
        direct_nvim.tpgid = 52;

        // Another tab runs agy on pts/6, which spawns bash -> web3 on sub-PTY pts/17 (ineligible!)
        let mut tab_zsh = mk_proc(
            60,
            50,
            "zsh",
            Some("zsh"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-6.scope",
        );
        tab_zsh.tty_nr = pts6;
        tab_zsh.pgrp = 60;
        tab_zsh.tpgid = 61;

        let mut agent = mk_proc(
            61,
            60,
            "agy",
            Some("agy"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-6.scope",
        );
        agent.tty_nr = pts6;
        agent.pgrp = 61;
        agent.tpgid = 61;

        let mut agent_bash = mk_proc(
            62,
            61,
            "bash",
            Some("bash"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-6.scope",
        );
        agent_bash.tty_nr = pts17;
        agent_bash.pgrp = 62;
        agent_bash.tpgid = 63;

        let mut agent_web3 = mk_proc(
            63,
            62,
            "web3",
            Some("web3"),
            "0::/user.slice/user-1000.slice/app.slice/app-com.perkelelabs.PyTTY.slice/pytty-spawn-6.scope",
        );
        agent_web3.tty_nr = pts17;
        agent_web3.pgrp = 63;
        agent_web3.tpgid = 63;

        // System-slice VT service login on pts/0 (ineligible)
        let mut kmscon_login = mk_proc(
            70,
            1,
            "login",
            Some("login"),
            "0::/system.slice/system-kmsconvt.slice/kmsconvt@tty4.service",
        );
        kmscon_login.tty_nr = pts0;
        kmscon_login.pgrp = 70;
        kmscon_login.tpgid = 70;

        let pytty_ui = mk_proc(
            100,
            1,
            "pytty",
            Some("pytty"),
            "0::/user.slice/user-1000.slice/app.slice/app-flatpak-com.perkelelabs.PyTTY-1.scope",
        );

        let procs = vec![
            pytty_ui,
            host_agent,
            direct_zsh,
            direct_nvim,
            tab_zsh,
            agent,
            agent_bash,
            agent_web3,
            kmscon_login,
        ];

        let eligible = eligible_terminal_pty_minors(&procs);
        assert!(eligible.contains(&5));
        assert!(eligible.contains(&6));
        assert!(!eligible.contains(&17));
        assert!(!eligible.contains(&0));

        // Even if pts/17 somehow got into active_pty_minors, classify_processes must NOT boost agent_web3
        ov.active_pty_minors.insert(5);
        ov.active_pty_minors.insert(17);
        let map = classify_processes(&procs, &cfg, &ov);
        assert_eq!(map[&52], ProcessClass::Vip);
        assert_eq!(map[&63], ProcessClass::Other);
    }

    #[test]
    fn inherited_lapmode_other_nice_normalizes_to_zero_on_upgrade() {
        let cfg = Config::default();
        let mut st = PolicyState::default();

        for (tid, inherited) in [(1001, 5), (1002, 10), (1003, 15), (1004, 19)] {
            let key = ThreadKey { tid, starttime: 1 };
            let target = st
                .plan_thread(
                    key,
                    ProcessClass::Other,
                    inherited,
                    PowerProfile::Balanced,
                    true,
                    false,
                    None,
                    &cfg,
                )
                .unwrap();
            assert_eq!(target.nice, Some(5));

            // Switching to default Performance sets background nice to 19
            let perf = st
                .plan_thread(
                    key,
                    ProcessClass::Other,
                    5,
                    PowerProfile::Performance,
                    true,
                    false,
                    None,
                    &cfg,
                )
                .unwrap();
            assert_eq!(perf.nice, Some(19));
        }

        // Non-lapmode custom user nice (e.g. +12) is preserved
        let custom = ThreadKey {
            tid: 1005,
            starttime: 1,
        };
        let t_custom = st
            .plan_thread(
                custom,
                ProcessClass::Other,
                12,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(t_custom.nice, Some(15));
        let r_custom = st
            .plan_thread(
                custom,
                ProcessClass::Other,
                15,
                PowerProfile::Performance,
                false,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(r_custom.nice, Some(19));

        // Restoring tracked threads restores 0 for inherited lapmode nices and +12 for custom
        let restored: HashMap<i32, Option<i32>> = st
            .drain_restore_all()
            .into_iter()
            .map(|(k, t)| (k.tid, t.nice))
            .collect();
        for tid in [1001, 1002, 1003, 1004] {
            assert_eq!(restored.get(&tid).copied(), Some(Some(0)));
        }
        assert_eq!(restored.get(&1005).copied(), Some(Some(12)));

        // Genuine RT/audio nice <= -10 stays untouched
        let rt = ThreadKey {
            tid: 1006,
            starttime: 1,
        };
        assert!(
            st.plan_thread(
                rt,
                ProcessClass::Other,
                -11,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .is_none()
        );
    }

    #[test]
    fn platform_profile_hotkey_toggle_sync_off_and_suppressions() {
        let choices = vec![
            "low-power".to_string(),
            "balanced".to_string(),
            "performance".to_string(),
        ];
        let confirm = Duration::from_millis(PLATFORM_PROFILE_CONFIRM_MS);
        let t0 = Instant::now();

        // 1. Toggle transitions: Balanced -> Performance -> Balanced, PowerSaver -> Balanced, active turbo -> Balanced
        let mut tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        let t1 = t0 + Duration::from_secs(1);
        assert!(tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t1,
        ));
        assert_eq!(tr.next_deadline(), Some(t1 + confirm));
        assert_eq!(
            tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                false,
                false,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                false,
                t1 + Duration::from_millis(PLATFORM_PROFILE_CONFIRM_MS - 1),
            ),
            None
        );
        let t1c = t1 + confirm;
        assert_eq!(
            tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                false,
                false,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                false,
                t1c,
            ),
            Some(("balanced".to_string(), PowerProfile::Performance))
        );
        // Simulate PPD switch to Performance (TuneD rollback + target write)
        tr.note_ppd_switch(PowerProfile::Performance, false, &choices, t1c);
        assert!(!tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("low-power"),
            false,
            false,
            PowerProfile::Performance,
            PowerProfile::Performance,
            false,
            t1c + Duration::from_millis(100),
        ));
        assert!(!tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("performance"),
            false,
            false,
            PowerProfile::Performance,
            PowerProfile::Performance,
            false,
            t1c + Duration::from_millis(200),
        ));
        // After post-match grace (350ms), pressing F8 again toggles Performance -> Balanced
        let t2 = t1c + Duration::from_millis(600);
        assert!(tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Performance,
            PowerProfile::Performance,
            false,
            t2,
        ));
        assert_eq!(
            tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                false,
                false,
                PowerProfile::Performance,
                PowerProfile::Performance,
                false,
                t2 + confirm,
            ),
            Some(("balanced".to_string(), PowerProfile::Balanced))
        );
        // PowerSaver -> Balanced
        let t3 = t2 + Duration::from_secs(1);
        assert!(tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("low-power"),
            false,
            false,
            PowerProfile::PowerSaver,
            PowerProfile::PowerSaver,
            false,
            t3,
        ));
        assert_eq!(
            tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("low-power"),
                false,
                false,
                PowerProfile::PowerSaver,
                PowerProfile::PowerSaver,
                false,
                t3 + confirm,
            ),
            Some(("low-power".to_string(), PowerProfile::Balanced))
        );
        // Active turbo -> Balanced
        let t4 = t3 + Duration::from_secs(1);
        assert!(tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            true,
            t4,
        ));
        assert_eq!(
            tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                false,
                false,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                true,
                t4 + confirm,
            ),
            Some(("balanced".to_string(), PowerProfile::Balanced))
        );

        // 2. Sync mode mirrors low-power / balanced / performance
        let mut sync_tr = PlatformProfileHotkeyTracker::new(Some("balanced".into()), true);
        let s1 = t0 + Duration::from_secs(1);
        assert!(sync_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Sync,
            Some("performance"),
            true,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            s1,
        ));
        assert_eq!(
            sync_tr.poll_pending(
                PlatformProfileHotkeyMode::Sync,
                Some("performance"),
                true,
                false,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                false,
                s1 + confirm,
            ),
            Some(("performance".to_string(), PowerProfile::Performance))
        );
        let s2 = t0 + Duration::from_secs(2);
        assert!(sync_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Sync,
            Some("low-power"),
            true,
            false,
            PowerProfile::Performance,
            PowerProfile::Performance,
            false,
            s2,
        ));
        assert_eq!(
            sync_tr.poll_pending(
                PlatformProfileHotkeyMode::Sync,
                Some("low-power"),
                true,
                false,
                PowerProfile::Performance,
                PowerProfile::Performance,
                false,
                s2 + confirm,
            ),
            Some(("low-power".to_string(), PowerProfile::PowerSaver))
        );
        let s3 = t0 + Duration::from_secs(3);
        assert!(sync_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Sync,
            Some("balanced"),
            true,
            false,
            PowerProfile::PowerSaver,
            PowerProfile::PowerSaver,
            false,
            s3,
        ));
        assert_eq!(
            sync_tr.poll_pending(
                PlatformProfileHotkeyMode::Sync,
                Some("balanced"),
                true,
                false,
                PowerProfile::PowerSaver,
                PowerProfile::PowerSaver,
                false,
                s3 + confirm,
            ),
            Some(("balanced".to_string(), PowerProfile::Balanced))
        );

        // 3. Off mode never arms pending hotkey
        let mut off_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        assert!(!off_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Off,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_secs(1),
        ));
        assert_eq!(off_tr.next_deadline(), None);

        // 4. AC plug/unplug transition + 3s grace suppresses hotkey
        let mut ac_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        assert!(!ac_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            true,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_secs(1),
        ));
        assert!(!ac_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("performance"),
            true,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_secs(2),
        ));
        let ac5 = t0 + Duration::from_secs(5);
        assert!(ac_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            true,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            ac5,
        ));
        assert_eq!(
            ac_tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                true,
                false,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                false,
                ac5 + confirm,
            ),
            Some(("balanced".to_string(), PowerProfile::Performance))
        );

        // 5. Internal write grace suppresses lapmode's own write
        let mut int_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        int_tr.note_internal_write("performance", t0 + Duration::from_secs(1));
        assert!(!int_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("low-power"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_millis(1200),
        ));

        // 6. Unchanged value (spurious DYTC notify) is ignored
        let mut dup_tr = PlatformProfileHotkeyTracker::new(Some("balanced".into()), true);
        assert!(!dup_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            true,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_secs(1),
        ));

        // 7. External base profile change (current_base != last_known_base) is ignored
        let mut ext_tr = PlatformProfileHotkeyTracker::new(Some("balanced".into()), true);
        assert!(!ext_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("performance"),
            true,
            false,
            PowerProfile::Performance,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_secs(1),
        ));

        // 8. Double-fire within confirmation / debounce window triggers only once
        let mut deb_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        let d1 = t0 + Duration::from_secs(1);
        assert!(deb_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            d1,
        ));
        let d2 = t0 + Duration::from_millis(1200);
        assert!(deb_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("performance"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            d2,
        ));
        assert_eq!(deb_tr.next_deadline(), Some(d2 + confirm));
        assert_eq!(
            deb_tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("performance"),
                false,
                false,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                false,
                d2 + confirm,
            ),
            Some(("performance".to_string(), PowerProfile::Performance))
        );
        // Immediate follow-up within 400ms debounce is suppressed
        assert!(!deb_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            d2 + confirm + Duration::from_millis(100),
        ));
    }

    #[test]
    fn mode_key_press_switches_immediately_and_debounces() {
        use PlatformProfileHotkeyMode::{Off, Sync, Toggle};
        use PowerProfile::{Balanced, Performance, PowerSaver};
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut tr = PlatformProfileHotkeyTracker::new(Some("performance".into()), false);

        // Works even right after an AC change, when sysfs changes are not trusted.
        tr.note_ac_change(true, t0);
        let pp = Some("low-power");
        assert_eq!(
            tr.on_mode_key(Toggle, pp, Balanced, false, t0),
            Some(Performance)
        );
        assert_eq!(
            tr.on_mode_key(Toggle, pp, Performance, false, ms(100)),
            None
        );
        assert_eq!(
            tr.on_mode_key(Toggle, pp, Performance, false, ms(500)),
            Some(Balanced)
        );
        assert_eq!(
            tr.on_mode_key(Sync, pp, Balanced, false, ms(1000)),
            Some(PowerSaver)
        );
        assert_eq!(tr.on_mode_key(Off, pp, Balanced, false, ms(2000)), None);
    }

    #[test]
    fn platform_profile_hotkey_suppresses_closed_lid_and_tuned_rollbacks() {
        let choices = vec![
            "low-power".to_string(),
            "balanced".to_string(),
            "performance".to_string(),
        ];
        let confirm = Duration::from_millis(PLATFORM_PROFILE_CONFIRM_MS);
        let t0 = Instant::now();

        // 1. Lid closed immediately suppresses event and never arms deadline.
        let mut lid_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        assert!(!lid_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            true,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            t0 + Duration::from_secs(1),
        ));
        assert_eq!(lid_tr.next_deadline(), None);

        // 2. Lid closing during confirmation window cancels an already-pending hotkey.
        let mut close_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        let c1 = t0 + Duration::from_secs(1);
        assert!(close_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            c1,
        ));
        assert_eq!(
            close_tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                false,
                true,
                PowerProfile::Balanced,
                PowerProfile::Balanced,
                false,
                c1 + confirm,
            ),
            None
        );

        // 3. TuneD HoldProfile("power-saver") rollback race (low-power -> balanced -> low-power
        //    and/or note_ppd_switch when active_profile updates) never triggers a hotkey.
        let mut hold_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        let h1 = t0 + Duration::from_secs(1);
        assert!(hold_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            h1,
        ));
        assert!(!hold_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("low-power"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            h1 + Duration::from_millis(100),
        ));
        assert_eq!(hold_tr.next_deadline(), None);

        let mut hold_switch_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        assert!(hold_switch_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::Balanced,
            PowerProfile::Balanced,
            false,
            h1,
        ));
        hold_switch_tr.note_ppd_switch(
            PowerProfile::PowerSaver,
            false,
            &choices,
            h1 + Duration::from_millis(86),
        );
        assert_eq!(hold_switch_tr.next_deadline(), None);
        assert_eq!(
            hold_switch_tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("balanced"),
                false,
                false,
                PowerProfile::PowerSaver,
                PowerProfile::PowerSaver,
                false,
                h1 + confirm,
            ),
            None
        );

        // 4. TuneD ReleaseProfile rollback race with lid open (low-power -> balanced -> low-power
        //    detected at poll_pending time) does not trigger a hotkey.
        let mut rel_tr = PlatformProfileHotkeyTracker::new(Some("low-power".into()), false);
        let r1 = t0 + Duration::from_secs(1);
        assert!(rel_tr.on_platform_profile_event(
            PlatformProfileHotkeyMode::Toggle,
            Some("balanced"),
            false,
            false,
            PowerProfile::PowerSaver,
            PowerProfile::PowerSaver,
            false,
            r1,
        ));
        assert_eq!(
            rel_tr.poll_pending(
                PlatformProfileHotkeyMode::Toggle,
                Some("low-power"),
                false,
                false,
                PowerProfile::PowerSaver,
                PowerProfile::PowerSaver,
                false,
                r1 + confirm,
            ),
            None
        );
    }

    #[test]
    fn detects_in_flight_ppd_hold_transitions() {
        let ps_hold = vec![PpdHold {
            app_id: "agentleman".into(),
            profile: "power-saver".into(),
            reason: "lid closed".into(),
        }];
        let perf_hold = vec![PpdHold {
            app_id: "game".into(),
            profile: "performance".into(),
            reason: "playing".into(),
        }];
        let bal_hold = vec![PpdHold {
            app_id: "app".into(),
            profile: "balanced".into(),
            reason: "normal".into(),
        }];

        assert!(ppd_hold_transition_in_flight(
            PowerProfile::Balanced,
            &ps_hold
        ));
        assert!(!ppd_hold_transition_in_flight(
            PowerProfile::PowerSaver,
            &ps_hold
        ));
        assert!(ppd_hold_transition_in_flight(
            PowerProfile::Balanced,
            &perf_hold
        ));
        assert!(!ppd_hold_transition_in_flight(
            PowerProfile::Performance,
            &perf_hold
        ));
        assert!(!ppd_hold_transition_in_flight(
            PowerProfile::Balanced,
            &bal_hold
        ));
        assert!(!ppd_hold_transition_in_flight(PowerProfile::Balanced, &[]));
    }

    #[test]
    fn effective_profile_for_suppresses_full_send_when_lid_closed_on_battery() {
        let now = Instant::now();
        let mut ov = RuntimeOverlays::default();
        ov.full_lease_pids.insert(1234);
        ov.set_turbo_seconds(now, 300);
        ov.vt_performance_active = true;

        // Closed on battery (backpack): keep base profile (power-saver or balanced).
        assert_eq!(
            ov.effective_profile_for(PowerProfile::PowerSaver, false, true, now),
            PowerProfile::PowerSaver
        );
        assert_eq!(
            ov.effective_profile_for(PowerProfile::Balanced, false, true, now),
            PowerProfile::Balanced
        );

        // Closed on AC (docked clamshell) or open on battery/AC: full-send overrides apply.
        assert_eq!(
            ov.effective_profile_for(PowerProfile::PowerSaver, true, true, now),
            PowerProfile::Performance
        );
        assert_eq!(
            ov.effective_profile_for(PowerProfile::Balanced, false, false, now),
            PowerProfile::Performance
        );
        assert_eq!(
            ov.effective_profile_for(PowerProfile::Balanced, true, false, now),
            PowerProfile::Performance
        );
    }

    #[test]
    fn resolve_external_input_idle_respects_disabled_timeout() {
        assert!(!resolve_external_input_idle(true, 0));
        assert!(!resolve_external_input_idle(false, 0));
        assert!(resolve_external_input_idle(true, 10));
        assert!(!resolve_external_input_idle(false, 10));
    }

    #[test]
    fn desktop_portal_and_flatpak_ipc_helpers_are_exempt() {
        let cfg = Config::default();
        let ov = RuntimeOverlays::default();
        let mk_helper = |pid: i32, comm: &str, exe: Option<&str>| ProcessSnapshot {
            pid,
            ppid: 1,
            pgrp: pid,
            tty_nr: 0,
            tpgid: -1,
            starttime: 50_000,
            num_threads: 1,
            cpu_ticks: 0,
            comm: comm.into(),
            exe_name: exe.map(str::to_string),
            cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/helper.service"
                .into(),
            is_kernel_thread: false,
        };

        let procs = vec![
            mk_helper(101, "xdg-permission-", Some("xdg-permission-store")),
            mk_helper(102, "at-spi-bus-laun", Some("at-spi-bus-launcher")),
            mk_helper(103, "at-spi2-registr", Some("at-spi2-registryd")),
            mk_helper(104, "p11-kit-server", Some("p11-kit-server")),
            mk_helper(105, "p11-kit-remote", Some("p11-kit-remote")),
            mk_helper(106, "dconf-service", Some("dconf-service")),
            mk_helper(107, "gvfsd", Some("gvfsd")),
            mk_helper(108, "gvfsd-fuse", Some("gvfsd-fuse")),
            mk_helper(109, "oo7-daemon", Some("oo7-daemon")),
            mk_helper(110, "oo7-portal", Some("oo7-portal")),
            mk_helper(111, "ibus-portal", Some("ibus-portal")),
            mk_helper(112, "fusermount3", None),
        ];

        let classes = classify_processes(&procs, &cfg, &ov);
        for p in &procs {
            assert_eq!(
                classes.get(&p.pid),
                Some(&ProcessClass::Exempt),
                "expected {} ({:?}) to be Exempt",
                p.comm,
                p.exe_name
            );
        }
    }

    #[test]
    fn passthrough_performance_profile_restores_all_threads() {
        let mut cfg = Config::default();
        cfg.performance.vip_cpus = CpuPool::All;
        cfg.performance.vip_uclamp_min = 0;
        cfg.performance.vip_uclamp_max = 1024;
        cfg.performance.vip_nice = 0;
        cfg.performance.other_cpus = CpuPool::All;
        cfg.performance.other_uclamp_min = 0;
        cfg.performance.other_uclamp_max = 1024;
        cfg.performance.other_nice = 0;
        assert!(cfg.performance.is_passthrough());

        let mut st = PolicyState::default();
        let vip = ThreadKey {
            tid: 9101,
            starttime: 10,
        };
        let other = ThreadKey {
            tid: 9102,
            starttime: 11,
        };

        assert!(
            st.plan_thread(
                vip,
                ProcessClass::Vip,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .is_some()
        );
        assert!(
            st.plan_thread(
                other,
                ProcessClass::Other,
                0,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            )
            .is_some()
        );
        assert_eq!(st.tracked_count(), 2);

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
        assert_eq!(r_vip.cpu_pool, CpuPool::All);
        assert_eq!(r_vip.uclamp_min, 0);
        assert_eq!(r_vip.uclamp_max, 1024);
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
        assert_eq!(r_other.uclamp_min, 0);
        assert_eq!(r_other.uclamp_max, 1024);
        assert_eq!(r_other.nice, Some(0));
        assert_eq!(st.tracked_count(), 0);
    }

    #[test]
    fn performance_mode_normalizes_inherited_nice_and_preserves_rt_audio() {
        let cfg = Config::default();
        let mut st = PolicyState::default();
        let inherited_bg = ThreadKey {
            tid: 9201,
            starttime: 20,
        };
        let inherited_vip = ThreadKey {
            tid: 9202,
            starttime: 21,
        };
        let rt_audio = ThreadKey {
            tid: 9203,
            starttime: 22,
        };

        // Inherited +19 from performance.other_nice must normalize orig_nice to 0,
        // so switching to Balanced on AC (other_nice=5) lowers nice to 5.
        let p_bg = st
            .plan_thread(
                inherited_bg,
                ProcessClass::Other,
                19,
                PowerProfile::Performance,
                true,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(p_bg.nice, Some(19));

        let bal_ac_bg = st
            .plan_thread(
                inherited_bg,
                ProcessClass::Other,
                19,
                PowerProfile::Balanced,
                true,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(bal_ac_bg.nice, Some(5));

        // Inherited -5 from performance.vip_nice must normalize orig_nice to 0.
        let p_vip = st
            .plan_thread(
                inherited_vip,
                ProcessClass::Vip,
                -5,
                PowerProfile::Performance,
                true,
                false,
                None,
                &cfg,
            )
            .unwrap();
        assert_eq!(p_vip.nice, Some(-5));

        // RT/audio threads (<= -10) classified as Other stay untouched even in Performance.
        assert_eq!(
            st.plan_thread(
                rt_audio,
                ProcessClass::Other,
                -15,
                PowerProfile::Performance,
                true,
                false,
                None,
                &cfg,
            ),
            None
        );

        let restored = st.drain_restore_all();
        assert_eq!(restored.len(), 2);
        for (_, target) in restored {
            assert_eq!(target.nice, Some(0));
        }
    }

    #[test]
    fn desired_sysfs_applies_p_core_max_freq_mhz() {
        let mut cfg = Config::default();
        cfg.power_saver.p_core_max_freq_mhz = 1600;
        let topo = sample_topo();
        let sys = PolicyState::desired_sysfs(
            PowerProfile::PowerSaver,
            false,
            false,
            None,
            None,
            &cfg,
            &topo,
        );
        assert_eq!(
            sys.per_cpu_max_khz,
            vec![
                (0, Some(1_600_000)),
                (1, Some(1_600_000)),
                (4, Some(1_400_000)),
                (5, Some(1_400_000)),
            ]
        );
    }

    #[test]
    fn kbd_backlight_eco_tracker_saves_respects_manual_and_restores() {
        let mut tr = KbdBacklightEcoTracker::default();
        assert!(!tr.is_active());

        // Steady false -> false is a no-op.
        assert!(
            tr.reconcile(false, &[("tpacpi::kbd_backlight".into(), 2)])
                .is_empty()
        );
        assert!(!tr.is_active());

        // Enter Eco: non-zero brightness is saved and zeroed; already-zero LEDs are left alone.
        let enter = tr.reconcile(
            true,
            &[
                ("tpacpi::kbd_backlight".into(), 2),
                ("other::kbd_backlight".into(), 0),
            ],
        );
        assert!(tr.is_active());
        assert_eq!(enter, vec![("tpacpi::kbd_backlight".into(), 0)]);

        // Steady Eco: edge-triggered no-op so manual Fn+Space edits are respected.
        assert!(
            tr.reconcile(true, &[("tpacpi::kbd_backlight".into(), 1)])
                .is_empty()
        );

        // Exit Eco while user manually set brightness to 1: do not clobber manual level.
        assert!(
            tr.reconcile(
                false,
                &[
                    ("tpacpi::kbd_backlight".into(), 1),
                    ("other::kbd_backlight".into(), 0),
                ],
            )
            .is_empty()
        );
        assert!(!tr.is_active());

        // Re-enter Eco with brightness=1, then exit while still 0 -> restores to 1.
        let enter2 = tr.reconcile(true, &[("tpacpi::kbd_backlight".into(), 1)]);
        assert_eq!(enter2, vec![("tpacpi::kbd_backlight".into(), 0)]);
        let exit2 = tr.reconcile(false, &[("tpacpi::kbd_backlight".into(), 0)]);
        assert_eq!(exit2, vec![("tpacpi::kbd_backlight".into(), 1)]);
        assert!(!tr.is_active());

        // Enter Eco when already 0 -> no write, exit restores nothing.
        assert!(
            tr.reconcile(true, &[("tpacpi::kbd_backlight".into(), 0)])
                .is_empty()
        );
        assert!(tr.is_active());
        assert!(
            tr.reconcile(false, &[("tpacpi::kbd_backlight".into(), 0)])
                .is_empty()
        );

        // Shutdown restores active Eco backlight if still at 0.
        assert_eq!(
            tr.reconcile(true, &[("tpacpi::kbd_backlight".into(), 2)]),
            vec![("tpacpi::kbd_backlight".into(), 0)]
        );
        assert_eq!(
            tr.restore_on_shutdown(&[("tpacpi::kbd_backlight".into(), 0)]),
            vec![("tpacpi::kbd_backlight".into(), 2)]
        );
        assert!(!tr.is_active());
    }

    #[test]
    fn classifies_background_drm_clients_without_promoting_non_drm_or_containers() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays {
            focus_active: true,
            ..Default::default()
        };
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["pytty".into(), "com.perkelelabs.pytty".into()],
            },
            Instant::now(),
            Duration::from_secs(3),
        );
        ov.drm_client_pids.extend([100, 200, 300, 400, 500]);

        let procs = vec![
            mk_proc(
                100,
                1,
                "pytty",
                Some("pytty"),
                "0::/user.slice/user-1000.slice/app.slice/app-flatpak-com.perkelelabs.PyTTY-1.scope",
            ),
            mk_proc(
                200,
                1,
                "firefox",
                Some("firefox"),
                "0::/user.slice/user-1000.slice/app.slice/app-firefox.scope",
            ),
            mk_proc(
                201,
                200,
                "Isolated Web Co",
                Some("firefox"),
                "0::/user.slice/user-1000.slice/app.slice/app-firefox.scope",
            ),
            mk_proc(
                300,
                1,
                "gnome-shell",
                Some("gnome-shell"),
                "0::/user.slice/user-1000.slice/session.slice/org.gnome.Shell@user.service",
            ),
            mk_proc(
                400,
                1,
                "pipewire",
                Some("pipewire"),
                "0::/user.slice/user-1000.slice/session.slice/pipewire.service",
            ),
            mk_proc(
                500,
                1,
                "chrome",
                Some("chrome"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/libpod-1234.scope",
            ),
            mk_proc(
                600,
                1,
                "rustc",
                Some("rustc"),
                "0::/user.slice/user-1000.slice/app.slice/app-cargo.scope",
            ),
        ];

        let classes = classify_processes(&procs, &cfg, &ov);
        assert_eq!(classes[&100], ProcessClass::Vip);
        assert_eq!(classes[&200], ProcessClass::BackgroundDrm);
        assert_eq!(classes[&201], ProcessClass::Other);
        assert_eq!(classes[&300], ProcessClass::Vip);
        assert_eq!(classes[&400], ProcessClass::Exempt);
        assert_eq!(classes[&500], ProcessClass::Other);
        assert_eq!(classes[&600], ProcessClass::Other);
    }

    #[test]
    fn plan_thread_keeps_background_drm_off_e1_and_batch_nice_while_keeping_idle_quiet() {
        let cfg = Config::default();
        let mut policy = PolicyState::default();

        // In power-saver, BackgroundDrm uses all cores with normal nice 0 and full uclamp,
        // normalizing previously applied lapmode batch nice (19) back to 0.
        let key_eco = ThreadKey {
            tid: 200,
            starttime: 10,
        };
        assert_eq!(
            policy.plan_thread(
                key_eco,
                ProcessClass::BackgroundDrm,
                19,
                PowerProfile::PowerSaver,
                false,
                false,
                None,
                &cfg,
            ),
            Some(ThreadTarget {
                cpu_pool: CpuPool::All,
                uclamp_min: 0,
                uclamp_max: 1024,
                nice: Some(0),
            })
        );

        // In balanced on battery, BackgroundDrm also gets CpuPool::All and nice 0 (not 15).
        let key_bal = ThreadKey {
            tid: 201,
            starttime: 11,
        };
        assert_eq!(
            policy.plan_thread(
                key_bal,
                ProcessClass::BackgroundDrm,
                15,
                PowerProfile::Balanced,
                false,
                false,
                None,
                &cfg,
            ),
            Some(ThreadTarget {
                cpu_pool: CpuPool::All,
                uclamp_min: 0,
                uclamp_max: 1024,
                nice: Some(0),
            })
        );

        // In performance mode (where other_cpus == All), BackgroundDrm uses CpuPool::All.
        let key_perf = ThreadKey {
            tid: 202,
            starttime: 12,
        };
        assert_eq!(
            policy.plan_thread(
                key_perf,
                ProcessClass::BackgroundDrm,
                0,
                PowerProfile::Performance,
                true,
                false,
                None,
                &cfg,
            ),
            Some(ThreadTarget {
                cpu_pool: CpuPool::All,
                uclamp_min: 0,
                uclamp_max: 1024,
                nice: Some(0),
            })
        );

        // During idle_quiet, BackgroundDrm stays on CpuPool::Eff with uclamp_min=0 (P-cores sleep)
        // and does not block is_idle_quiet.
        let key_idle = ThreadKey {
            tid: 203,
            starttime: 13,
        };
        assert_eq!(
            policy.plan_thread(
                key_idle,
                ProcessClass::BackgroundDrm,
                0,
                PowerProfile::Balanced,
                false,
                true,
                None,
                &cfg,
            ),
            Some(ThreadTarget {
                cpu_pool: CpuPool::Eff,
                uclamp_min: 0,
                uclamp_max: 1024,
                nice: Some(0),
            })
        );
        let ov_idle = RuntimeOverlays {
            focus_active: true,
            user_input_idle: true,
            ..Default::default()
        };
        let idle_procs = vec![mk_proc(
            300,
            1,
            "gnome-shell",
            Some("gnome-shell"),
            "0::/user.slice/user-1000.slice/session.slice/org.gnome.Shell@user.service",
        )];
        let mut idle_classes = HashMap::new();
        idle_classes.insert(300, ProcessClass::Vip);
        idle_classes.insert(203, ProcessClass::BackgroundDrm);
        assert!(is_idle_quiet(
            &ov_idle,
            PowerProfile::Balanced,
            &idle_procs,
            &idle_classes,
            &cfg
        ));

        // RT/low-nice threads (<= -10) remain untouched.
        let key_rt = ThreadKey {
            tid: 204,
            starttime: 14,
        };
        assert_eq!(
            policy.plan_thread(
                key_rt,
                ProcessClass::BackgroundDrm,
                -15,
                PowerProfile::PowerSaver,
                false,
                false,
                None,
                &cfg,
            ),
            None
        );
    }

    #[test]
    fn runtime_overlays_prune_drops_dead_drm_client_pids() {
        let mut ov = RuntimeOverlays::default();
        ov.drm_client_pids.extend([10, 20, 30]);
        let live: HashSet<i32> = [10, 30].into_iter().collect();
        ov.prune(Instant::now(), &live);
        assert_eq!(ov.drm_client_pids, [10, 30].into_iter().collect());
    }

    #[test]
    fn terminal_watch_notices_tab_and_command_changes_only() {
        let now = 10_000;
        let pts = |minor: i32| (136 << 8) | minor;
        let on_pty = |pid, minor, tpgid| {
            let mut p = mk_proc(pid, 1, "zsh", Some("zsh"), "/user.slice/x");
            p.tty_nr = pts(minor);
            p.tpgid = tpgid;
            p
        };
        let procs = [on_pty(300, 1, 300), on_pty(100, 1, 300), on_pty(200, 2, 200)];
        let set = |m: &[u32]| m.iter().copied().collect::<HashSet<u32>>();
        let watch = TerminalWatch::new(&procs, set(&[1, 2, 9]), set(&[1, 2]), set(&[1]));
        assert_eq!(watch.foreground, vec![(100, pts(1), 300)]);

        let same = |pid: i32| (pid == 100).then_some((pts(1), 300));
        let atimes = [(1, now - 5), (2, now - 60), (9, now)];
        assert!(!watch.changed(&atimes, now, same));
        // More typing in the same tab, or none for a long time, changes nothing.
        assert!(!watch.changed(&[(1, now), (2, now - 60), (9, now)], now, same));
        assert!(!watch.changed(&atimes, now + 100_000, same));

        // Typing moved to the other tab.
        assert!(watch.changed(&[(1, now - 60), (2, now), (9, now)], now, same));
        // A tab was opened, closed, or replaced.
        assert!(watch.changed(&[atimes[0], atimes[1], atimes[2], (10, now)], now, same));
        assert!(watch.changed(&atimes[..2], now, same));
        assert!(watch.changed(&[atimes[0], atimes[1], (10, now)], now, same));
        // Another command came to the foreground, the shell exited, or its PID was reused.
        assert!(watch.changed(&atimes, now, |_| Some((pts(1), 100))));
        assert!(watch.changed(&atimes, now, |_| None));
        assert!(watch.changed(&atimes, now, |_| Some((0, -1))));
    }

    #[test]
    fn select_active_pty_minors_picks_latest_and_stays_sticky_past_timeout() {
        let now = 10_000;
        let eligible: HashSet<u32> = [11, 12, 13].into_iter().collect();
        let prev = HashSet::new();

        // Picks only the most recently typed eligible PTY (ignores older tabs and ineligible sub-PTYs).
        let atimes = vec![(11, now - 80), (12, now - 13), (13, now - 250), (99, now - 1)];
        let picked = select_active_pty_minors(&atimes, now, ACTIVE_PTY_RECENT_SECS, &prev, &eligible);
        assert_eq!(picked, [12].into_iter().collect());

        // Stays active after 13s, 60s, and 299s without typing.
        for age in [13, 60, 299] {
            let atimes = vec![(11, now - 400), (12, now - age)];
            let active =
                select_active_pty_minors(&atimes, now, ACTIVE_PTY_RECENT_SECS, &prev, &eligible);
            assert_eq!(active, [12].into_iter().collect(), "failed at age={age}");
        }

        // Switches immediately when another eligible tab receives newer input.
        let switched = select_active_pty_minors(
            &[(11, now - 2), (12, now - 60)],
            now,
            ACTIVE_PTY_RECENT_SECS,
            &[12].into_iter().collect(),
            &eligible,
        );
        assert_eq!(switched, [11].into_iter().collect());

        // Retains previous active PTY past max_age_secs while focused, dropping exited PTYs not in eligible.
        let stale_atimes = vec![(11, now - 900), (12, now - 600)];
        let prev_with_exited: HashSet<u32> = [12, 42].into_iter().collect();
        let retained = select_active_pty_minors(
            &stale_atimes,
            now,
            ACTIVE_PTY_RECENT_SECS,
            &prev_with_exited,
            &eligible,
        );
        assert_eq!(retained, [12].into_iter().collect());

        // Without previous selection and only stale PTYs, returns empty.
        let empty = select_active_pty_minors(
            &stale_atimes,
            now,
            ACTIVE_PTY_RECENT_SECS,
            &HashSet::new(),
            &eligible,
        );
        assert!(empty.is_empty());
    }

    #[test]
    fn activation_boost_promotes_background_app_expires_and_clears_on_focus() {
        let cfg = Config::default();
        let mut ov = RuntimeOverlays::default();
        let t0 = Instant::now();
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["org.mozilla.firefox".into(), "firefox".into()],
            },
            t0,
            Duration::from_secs(3),
        );

        let slack = mk_proc(
            200,
            1,
            "slack",
            Some("slack"),
            "0::/user.slice/user-1000.slice/app.slice/app-flatpak-com.slack.Slack-123.scope",
        );
        let firefox = mk_proc(
            100,
            1,
            "firefox",
            Some("firefox"),
            "0::/user.slice/user-1000.slice/app.slice/app-gnome-org.mozilla.firefox-1.scope",
        );
        let procs = vec![firefox, slack];

        // Initially Slack is background (Other) while Firefox is Vip.
        let before = classify_processes(&procs, &cfg, &ov);
        assert_eq!(before[&100], ProcessClass::Vip);
        assert_eq!(before[&200], ProcessClass::Other);

        // Activating Slack via notification click pre-boosts Slack alongside focused Firefox.
        ov.set_activation_boost(
            FocusTarget {
                pid: None,
                tokens: vec!["com.slack.slack".into(), "slack".into()],
            },
            t0,
            Duration::from_secs(ACTIVATION_BOOST_SECS),
        );
        let boosted = classify_processes(&procs, &cfg, &ov);
        assert_eq!(boosted[&100], ProcessClass::Vip);
        assert_eq!(boosted[&200], ProcessClass::Vip);
        assert_eq!(ov.next_deadline(), Some(t0 + Duration::from_secs(ACTIVATION_BOOST_SECS)));

        // Once Slack gains focus, activation_boost is cleared cleanly.
        ov.set_focus(
            FocusTarget {
                pid: Some(200),
                tokens: vec!["com.slack.slack".into(), "slack".into()],
            },
            t0 + Duration::from_secs(1),
            Duration::from_secs(3),
        );
        assert!(ov.activation_boost.is_none());

        // Otherwise, prune expires activation_boost back to ProcessClass::Other.
        ov.set_focus(
            FocusTarget {
                pid: Some(100),
                tokens: vec!["org.mozilla.firefox".into(), "firefox".into()],
            },
            t0 + Duration::from_secs(2),
            Duration::from_secs(0),
        );
        ov.set_activation_boost(
            FocusTarget {
                pid: None,
                tokens: vec!["com.slack.slack".into(), "slack".into()],
            },
            t0 + Duration::from_secs(2),
            Duration::from_secs(ACTIVATION_BOOST_SECS),
        );
        let live: HashSet<i32> = [100, 200].into_iter().collect();
        ov.prune(t0 + Duration::from_secs(2 + ACTIVATION_BOOST_SECS), &live);
        assert!(ov.activation_boost.is_none());
        let after = classify_processes(&procs, &cfg, &ov);
        assert_eq!(after[&200], ProcessClass::Other);
    }
}

/// Edge-triggered state machine for turning keyboard backlights off in Eco mode
/// without fighting manual user Fn+Space adjustments or losing pre-Eco brightness.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KbdBacklightEcoTracker {
    active: bool,
    saved: Vec<(String, u32)>,
}

impl KbdBacklightEcoTracker {
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn reconcile(&mut self, want_off: bool, current: &[(String, u32)]) -> Vec<(String, u32)> {
        if want_off && !self.active {
            self.active = true;
            self.saved.clear();
            let mut writes = Vec::new();
            for (name, val) in current {
                if *val > 0 {
                    self.saved.push((name.clone(), *val));
                    writes.push((name.clone(), 0));
                }
            }
            return writes;
        }
        if !want_off && self.active {
            self.active = false;
            let saved = std::mem::take(&mut self.saved);
            let mut writes = Vec::new();
            for (name, prev) in saved {
                if current.iter().any(|(n, cur)| n == &name && *cur == 0) {
                    writes.push((name, prev));
                }
            }
            return writes;
        }
        Vec::new()
    }

    pub fn restore_on_shutdown(&mut self, current: &[(String, u32)]) -> Vec<(String, u32)> {
        self.reconcile(false, current)
    }
}

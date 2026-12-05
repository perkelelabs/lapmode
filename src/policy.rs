use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::config::{Config, PowerProfile, VipOverrides};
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

/// Live runtime state: Focus-Follows-Power window tracking, `lapmode -- <cmd>` PID boosts,
/// scoped/timed Full Send leases, and optional always-VIP overrides.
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
    /// True when the user has not touched keyboard/mouse for `input_idle_ms` (e.g. 10s).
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
}

impl RuntimeOverlays {
    pub fn is_focus_boost_active(&self) -> bool {
        !self.user_input_idle || self.idle_media_keep
    }

    pub fn effective_other_cpus(&self, profile: PowerProfile, on_ac: bool, cfg: &Config) -> CpuPool {
        if profile == PowerProfile::Performance {
            CpuPool::All
        } else {
            self.bg_pool_override
                .unwrap_or(cfg.profile_settings_for(profile, on_ac).other_cpus)
        }
    }

    pub fn effective_lpe_max_mhz(&self, profile: PowerProfile, on_ac: bool, cfg: &Config) -> u64 {
        if profile == PowerProfile::Performance {
            0
        } else {
            self.lpe_max_mhz_override
                .unwrap_or(cfg.profile_settings_for(profile, on_ac).e_core_max_freq_mhz)
        }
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

    pub fn focus_label(&self) -> Option<String> {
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
    /// - When focus tracking is active: currently focused window (+ grace-period previous window)
    /// - When focus tracking has NOT connected yet: `fallback_vip`
    pub fn effective_vip_patterns(&self, cfg: &Config) -> Vec<String> {
        let mut set: BTreeSet<String> = self.always_vip_patterns(cfg).into_iter().collect();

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
        if !self.is_focus_boost_active() {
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

    pub fn is_full_send_active(&self, now: Instant) -> bool {
        !self.full_lease_pids.is_empty() || self.turbo_remaining_secs(now) > 0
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
        match (self.turbo_until, self.previous_focus.as_ref().map(|(_, t)| *t)) {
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

/// Check if a process belongs to the currently focused window (used for computing
/// focused-app CPU consumption even while the app is demoted on idle).
pub fn process_matches_current_focus(p: &ProcessSnapshot, overlays: &RuntimeOverlays) -> bool {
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
        let allow_inherit = !is_container_cgroup(&p.cgroup);
        if allow_inherit
            && (has_explicit_boost_ancestor(p.ppid, &by_pid, &explicit_boost_vip, &exempt)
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
        let eff_lpe_mhz = if profile == PowerProfile::Performance {
            0
        } else {
            lpe_max_mhz_override.unwrap_or(s.e_core_max_freq_mhz)
        };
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
                    // During quiet idle (compositor-only), keep affinity on all cores for zero
                    // wake-up latency, but drop uclamp_min to 0 so tiny compositor ticks do not
                    // force schedutil/HWP to boost P-cores above 400 MHz.
                    ThreadTarget {
                        cpu_pool: s.vip_cpus,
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
                    cpu_pool: bg_pool_override.unwrap_or(s.other_cpus),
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
            CpuInfo { id: 0, capacity: Some(1024), max_freq_khz: Some(2100000) },
            CpuInfo { id: 1, capacity: Some(1024), max_freq_khz: Some(2100000) },
            CpuInfo { id: 4, capacity: Some(682), max_freq_khz: Some(1600000) },
            CpuInfo { id: 5, capacity: Some(682), max_freq_khz: Some(1600000) },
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
            mk_proc(100, 1, "firefox", Some("firefox"), "0::/user.slice/user-1000.slice/session.slice/xdg-desktop-portal.service"),
            mk_proc(101, 100, "Isolated Web Co", Some("firefox"), "0::/user.slice/user-1000.slice/session.slice/xdg-desktop-portal.service"),
            mk_proc(200, 1, "powernote", Some("powernote"), "0::/user.slice/user-1000.slice/app.slice/app-gnome-powernote.scope"),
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
            mk_proc(800, 1, "lapmode", Some("lapmode"), "0::/system.slice/lapmode.service"),
            mk_proc(900, 1, "lapmode", Some("lapmode"), "0::/user.slice/user-1000.slice/term.scope"),
            mk_proc(901, 900, "make", Some("make"), "0::/user.slice/user-1000.slice/term.scope"),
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
        assert_eq!(ov.effective_profile(PowerProfile::Balanced, t0), PowerProfile::Balanced);

        ov.set_turbo_seconds(t0, 120);
        assert_eq!(ov.effective_profile(PowerProfile::Balanced, t0), PowerProfile::Performance);

        let t_later = t0 + Duration::from_secs(121);
        ov.prune(t_later, &HashSet::new());
        assert_eq!(ov.effective_profile(PowerProfile::Balanced, t_later), PowerProfile::Balanced);

        ov.full_lease_pids.insert(888);
        assert_eq!(ov.effective_profile(PowerProfile::Balanced, t_later), PowerProfile::Performance);
        ov.prune(t_later, &HashSet::new());
        assert_eq!(ov.effective_profile(PowerProfile::Balanced, t_later), PowerProfile::Balanced);
    }

    #[test]
    fn gnome_shell_is_vip_but_does_not_leak_vip_to_launched_apps() {
        let cfg = Config::default();
        let ov = RuntimeOverlays::default();
        let procs = vec![
            mk_proc(3225, 1, "gnome-shell", Some("gnome-shell"), "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@wayland.service"),
            mk_proc(544715, 3225, "1password", Some("1password"), "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.onepassword.OnePassword-544715.scope"),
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
            mk_proc(1267230, 1, "kukka", Some("kukka"), "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-dev.kukka.Kukka-2545999762.scope"),
            mk_proc(1267253, 1, "kukka-host-agen", Some("kukka-host-agent"), "0::/user.slice/user-1000.slice/user@1000.service/app.slice/flatpak-session-helper.service"),
            active_agy,
            inactive_btop,
            mk_proc(531007, 385405, "ping", Some("ping"), "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-8426ac4a.scope"),
            mk_proc(1294291, 1294013, "podman", Some("podman"), "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-dev.kukka.Kukka.slice/kukka-spawn-c4b0d759.scope"),
            mk_proc(1300271, 1295557, "rustc", Some("rustc"), "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-357e81d8.scope/container"),
            mk_proc(1267999, 1267230, "zsh", Some("zsh"), "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-dev.kukka.Kukka-2545999762.scope"),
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
            mk_proc(100, 1, "firefox", Some("firefox"), "0::/user.slice/ff.scope"),
            mk_proc(101, 100, "Isolated Web Co", Some("firefox"), "0::/user.slice/ff.scope"),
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
            mk_proc(100, 1, "firefox", Some("firefox"), "0::/user.slice/xdg-desktop-portal.service"),
            // Same-exe tab process -> inherits VIP
            mk_proc(101, 100, "Isolated Web Co", Some("firefox"), "0::/user.slice/xdg-desktop-portal.service"),
            // External native messaging host / helper (different exe!) -> stays BG on LP-E
            mk_proc(102, 100, "1Password-Brows", Some("1Password-BrowserSupport"), "0::/user.slice/xdg-desktop-portal.service"),
            mk_proc(103, 100, "crashhelper", Some("crashhelper"), "0::/user.slice/xdg-desktop-portal.service"),
            mk_proc(104, 100, "sd_espeak-ng", Some("sd_espeak-ng"), "0::/user.slice/xdg-desktop-portal.service"),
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
        let vip = ThreadKey { tid: 100, starttime: 1 };
        let other = ThreadKey { tid: 400, starttime: 2 };

        let t_vip = st
            .plan_thread(vip, ProcessClass::Vip, 0, PowerProfile::Balanced, false, false, None, &cfg)
            .unwrap();
        assert_eq!(t_vip.uclamp_min, 768);
        assert_eq!(t_vip.nice, Some(-5));

        let t_other = st
            .plan_thread(other, ProcessClass::Other, 0, PowerProfile::Balanced, false, false, None, &cfg)
            .unwrap();
        assert_eq!(t_other.cpu_pool, CpuPool::EffHalf);
        assert_eq!(t_other.uclamp_max, 256);
        assert_eq!(t_other.nice, Some(15));

        // On AC power in Balanced, background unlocks all LP-E cores (`Eff`) at higher uclamp
        let t_other_ac = st
            .plan_thread(other, ProcessClass::Other, 15, PowerProfile::Balanced, true, false, None, &cfg)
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
            .plan_thread(vip, ProcessClass::Vip, -5, PowerProfile::Performance, false, false, None, &cfg)
            .unwrap();
        assert_eq!(r_vip.nice, Some(0));
        let r_other = st
            .plan_thread(other, ProcessClass::Other, 15, PowerProfile::Performance, false, false, None, &cfg)
            .unwrap();
        assert_eq!(r_other.cpu_pool, CpuPool::All);
        assert_eq!(r_other.nice, Some(0));
        assert_eq!(st.tracked_count(), 0);
    }

    #[test]
    fn bg_thread_inheriting_vip_nice_is_still_demoted_while_rt_audio_stays_untouched() {
        let cfg = Config::default();
        let mut st = PolicyState::default();
        let leaked_tab = ThreadKey { tid: 500, starttime: 10 };
        let audio_thread = ThreadKey { tid: 600, starttime: 20 };

        // A child thread spawned while its parent had vip_nice = -5 must still demote to LP-E!
        let t_tab = st
            .plan_thread(leaked_tab, ProcessClass::Other, -5, PowerProfile::Balanced, false, false, None, &cfg)
            .expect("previously VIP -5 thread must be demoted when backgrounded");
        assert_eq!(t_tab.cpu_pool, CpuPool::EffHalf);
        assert_eq!(t_tab.uclamp_min, 0);
        assert_eq!(t_tab.uclamp_max, 256);
        assert_eq!(t_tab.nice, Some(15));

        // Genuine high-priority audio thread (nice -11) stays untouched
        assert!(
            st.plan_thread(audio_thread, ProcessClass::Other, -11, PowerProfile::Balanced, false, false, None, &cfg)
                .is_none()
        );
    }

    #[test]
    fn desired_sysfs_and_compositor_uclamp_relax_during_idle_quiet() {
        let cfg = Config::default();
        let topo = sample_topo();
        let sys_bal = PolicyState::desired_sysfs(PowerProfile::Balanced, false, false, None, None, &cfg, &topo);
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

        let sys_bal_ac = PolicyState::desired_sysfs(PowerProfile::Balanced, true, false, None, None, &cfg, &topo);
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

        let sys_override = PolicyState::desired_sysfs(PowerProfile::Balanced, false, false, Some(1300), Some(false), &cfg, &topo);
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

        let sys_idle = PolicyState::desired_sysfs(PowerProfile::Balanced, false, true, None, None, &cfg, &topo);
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

        // Compositor VIP thread drops uclamp_min to 0 while idle_quiet so P-cores sleep at 400 MHz
        let mut st = PolicyState::default();
        let comp = ThreadKey { tid: 700, starttime: 30 };
        let t_active = st
            .plan_thread(comp, ProcessClass::Vip, 0, PowerProfile::Balanced, false, false, None, &cfg)
            .unwrap();
        assert_eq!(t_active.uclamp_min, 768);
        let t_idle = st
            .plan_thread(comp, ProcessClass::Vip, -5, PowerProfile::Balanced, false, true, None, &cfg)
            .unwrap();
        assert_eq!(t_idle.cpu_pool, CpuPool::All);
        assert_eq!(t_idle.uclamp_min, 0);
        assert_eq!(t_idle.nice, Some(0));

        let sys_eco = PolicyState::desired_sysfs(PowerProfile::PowerSaver, false, false, None, None, &cfg, &topo);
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

        let sys_eco_turbo = PolicyState::desired_sysfs(PowerProfile::PowerSaver, false, false, None, Some(true), &cfg, &topo);
        assert!(!sys_eco_turbo.no_turbo);

        let sys_perf = PolicyState::desired_sysfs(PowerProfile::Performance, true, false, Some(1000), None, &cfg, &topo);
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
}

use std::collections::BTreeSet;

use crate::topology::CpuPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerProfile {
    PowerSaver,
    Balanced,
    Performance,
}

impl PowerProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerSaver => "power-saver",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    /// Parse from either PPD profile names (`power-saver`, `balanced`, `performance`)
    /// or TuneD profile names (`lapmode-powersave`, `lapmode-balanced-battery`,
    /// `throughput-performance`, etc.).
    pub fn parse_any(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        if s.is_empty() {
            return None;
        }
        if s.contains("power-saver") || s.contains("powersave") {
            Some(Self::PowerSaver)
        } else if s.contains("performance") {
            Some(Self::Performance)
        } else if s.contains("balanced") {
            Some(Self::Balanced)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlatformProfileHotkeyMode {
    Off,
    #[default]
    Toggle,
    Sync,
}

impl PlatformProfileHotkeyMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" | "disabled" => Ok(Self::Off),
            "toggle" | "balanced-performance" => Ok(Self::Toggle),
            "sync" | "cycle" | "all" => Ok(Self::Sync),
            _ => Err(format!(
                "invalid platform_profile_hotkey '{raw}' (expected toggle, sync, or off)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Toggle => "toggle",
            Self::Sync => "sync",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSettings {
    pub turbo: bool,
    pub p_core_epp: String,
    pub e_core_epp: String,
    /// Optional per-CPU frequency ceiling (MHz) on P-cores (`0` = uncapped hardware max).
    pub p_core_max_freq_mhz: u64,
    /// Optional per-CPU frequency ceiling (MHz) on E/LP-E cores (`0` = uncapped hardware max).
    pub e_core_max_freq_mhz: u64,
    /// Sustained CPU package power limit in watts (`0` = leave the firmware limit).
    pub package_power_limit_w: u32,
    /// Optional built-in display refresh rate cap (Hz) in GNOME Wayland (`0` = leave unchanged).
    pub display_refresh_hz: u32,
    /// Automatically turn off keyboard backlight while this profile is active, restoring on exit.
    pub kbd_backlight_off: bool,
    pub vip_cpus: CpuPool,
    pub vip_uclamp_min: u32,
    pub vip_uclamp_max: u32,
    pub vip_nice: i32,
    pub other_cpus: CpuPool,
    /// CPU budget of each background cgroup as a percentage of the whole machine (`0` = none).
    pub other_cpu_budget_pct: u32,
    pub other_uclamp_min: u32,
    pub other_uclamp_max: u32,
    pub other_nice: i32,
}

impl ProfileSettings {
    /// Background budget in thousandths of a CPU, at least one full CPU.
    pub fn background_budget_millicpus(&self, cpu_count: usize) -> Option<u64> {
        (self.other_cpu_budget_pct > 0)
            .then(|| (u64::from(self.other_cpu_budget_pct) * cpu_count as u64 * 10).max(1000))
    }

    /// Returns true when this profile applies no per-thread CPU pinning,
    /// uclamp bounds, or nice adjustments (flat kernel default passthrough).
    pub fn is_passthrough(&self) -> bool {
        self.vip_cpus == CpuPool::All
            && self.vip_uclamp_min == 0
            && self.vip_uclamp_max == 1024
            && self.vip_nice == 0
            && self.other_cpus == CpuPool::All
            && self.other_uclamp_min == 0
            && self.other_uclamp_max == 1024
            && self.other_nice == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub poll_interval_ms: u64,
    pub focus_grace_ms: u64,
    pub input_idle_secs: u64,
    /// Free memory (MiB) to maintain by reclaiming from background cgroups (`0` = off).
    pub background_reclaim_free_mb: u64,
    /// Cold-start P-core boost (seconds) for newly launched desktop apps (`app-*.scope` and
    /// `dbus-*.service`), excluding containers, background services, and children of already-running apps.
    pub startup_boost_secs: u64,
    /// Action when the hardware Mode hotkey (e.g. ThinkPad F8) is pressed.
    pub platform_profile_hotkey: PlatformProfileHotkeyMode,
    pub always_vip: Vec<String>,
    pub fallback_vip: Vec<String>,
    pub vip_desktop: Vec<String>,
    pub exempt: Vec<String>,
    pub managed_system_bg: Vec<String>,
    /// Virtual terminals (normalized `tty<N>`, e.g. `tty10`) that automatically activate
    /// full Performance mode while displayed on screen and revert immediately on switch-away.
    pub performance_vts: Vec<String>,
    pub power_saver: ProfileSettings,
    pub balanced: ProfileSettings,
    pub balanced_ac: ProfileSettings,
    pub performance: ProfileSettings,
}

/// Persistent user VIP overrides stored separately from config.toml
/// (in `/etc/lapmode/vip-override.toml`) so GUI/CLI `--save` toggles persist cleanly
/// without rewriting user comments in `/etc/lapmode/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VipOverrides {
    pub added: BTreeSet<String>,
    pub removed: BTreeSet<String>,
}

impl VipOverrides {
    pub fn parse(input: &str) -> Self {
        let mut out = Self::default();
        for raw_line in input.lines() {
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if let Some((op, val)) = line.split_once('=') {
                let name = val.trim().trim_matches('"').to_ascii_lowercase();
                if !is_valid_vip_pattern(&name) {
                    continue;
                }
                match op.trim() {
                    "add" => {
                        out.removed.remove(&name);
                        out.added.insert(name);
                    }
                    "remove" => {
                        out.added.remove(&name);
                        out.removed.insert(name);
                    }
                    _ => {}
                }
            }
        }
        out
    }

    pub fn serialize(&self) -> String {
        let mut s = String::from("# Managed by lapmode (live --save VIP toggles)\n");
        for name in &self.added {
            s.push_str(&format!("add = \"{name}\"\n"));
        }
        for name in &self.removed {
            s.push_str(&format!("remove = \"{name}\"\n"));
        }
        s
    }

    pub fn add(&mut self, pattern: &str) -> Result<String, String> {
        let norm = normalize_vip_pattern(pattern)?;
        self.removed.remove(&norm);
        self.added.insert(norm.clone());
        Ok(norm)
    }

    pub fn remove(&mut self, pattern: &str) -> Result<String, String> {
        let norm = normalize_vip_pattern(pattern)?;
        self.added.remove(&norm);
        self.removed.insert(norm.clone());
        Ok(norm)
    }
}

pub fn is_valid_vip_pattern(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b'+'))
}

pub fn normalize_vip_pattern(raw: &str) -> Result<String, String> {
    let norm = raw.trim().to_ascii_lowercase();
    if is_valid_vip_pattern(&norm) {
        Ok(norm)
    } else {
        Err(format!(
            "invalid VIP app pattern '{raw}' (1..64 chars, letters/digits/._-@+ only)"
        ))
    }
}

/// Normalize a Linux virtual terminal identifier (`tty10`, `vt10`, `10`, `/dev/tty10`)
/// into the canonical sysfs form (`tty10`, matching `/sys/class/tty/tty0/active`).
/// Linux supports VTs 1..=63 (`tty0` is the alias for the active VT and is rejected).
pub fn normalize_vt_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let trimmed = trimmed.strip_prefix("/dev/").unwrap_or(&trimmed);
    let num_str = trimmed
        .strip_prefix("tty")
        .or_else(|| trimmed.strip_prefix("vt"))
        .unwrap_or(trimmed);
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u32 = num_str.parse().ok()?;
    if (1..=63).contains(&num) {
        Some(format!("tty{num}"))
    } else {
        None
    }
}

/// Like `parse_duration_uncapped`, limited to one hour.
pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    parse_duration_uncapped(raw).map(|secs| secs.min(3600))
}

/// Parse `90`, `90s`, `5m`, `2h`, or `off` into seconds.
pub fn parse_duration_uncapped(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "off" || s == "0" || s == "cancel" {
        return Ok(0);
    }
    if let Some(num) = s.strip_suffix('s') {
        let v: u64 = num
            .parse()
            .map_err(|_| format!("invalid duration '{raw}'"))?;
        return Ok(v);
    }
    if let Some(num) = s.strip_suffix('m') {
        let v: u64 = num
            .parse()
            .map_err(|_| format!("invalid duration '{raw}'"))?;
        return Ok(v.saturating_mul(60));
    }
    if let Some(num) = s.strip_suffix('h') {
        let v: u64 = num
            .parse()
            .map_err(|_| format!("invalid duration '{raw}'"))?;
        return Ok(v.saturating_mul(3600));
    }
    let v: u64 = s.parse().map_err(|_| format!("invalid duration '{raw}'"))?;
    Ok(v)
}

impl Config {
    pub fn is_performance_vt(&self, vt: &str) -> bool {
        self.matches_performance_vt(vt, false)
    }

    /// Returns true if `vt` should trigger full `Performance` mode.
    /// Exact VT entries (e.g. `tty10`) match that VT directly; `"*"` matches every VT
    /// that is not owned by a compositor focus bridge (e.g. GNOME on `tty2`).
    pub fn matches_performance_vt(&self, vt: &str, is_bridge_vt: bool) -> bool {
        let Some(norm) = normalize_vt_name(vt) else {
            return false;
        };
        self.performance_vts
            .iter()
            .any(|entry| entry == &norm || (entry == "*" && !is_bridge_vt))
    }

    #[cfg(test)]
    pub fn profile_settings(&self, profile: PowerProfile) -> &ProfileSettings {
        self.profile_settings_for(profile, false)
    }

    pub fn profile_settings_for(&self, profile: PowerProfile, on_ac: bool) -> &ProfileSettings {
        match profile {
            PowerProfile::PowerSaver => &self.power_saver,
            PowerProfile::Balanced if on_ac => &self.balanced_ac,
            PowerProfile::Balanced => &self.balanced,
            PowerProfile::Performance => &self.performance,
        }
    }

    pub fn parse_toml(input: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut section = String::new();
        let mut pending_array_key: Option<String> = None;
        let mut pending_array_buf = String::new();

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }

            if let Some(key) = pending_array_key.clone() {
                pending_array_buf.push(' ');
                pending_array_buf.push_str(line);
                if line.contains(']') {
                    let values = parse_string_array(&pending_array_buf)
                        .map_err(|e| format!("line {line_no}: {e}"))?;
                    apply_array(&mut cfg, &section, &key, values)
                        .map_err(|e| format!("line {line_no}: {e}"))?;
                    pending_array_key = None;
                    pending_array_buf.clear();
                }
                continue;
            }

            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_string();
                continue;
            }

            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("line {line_no}: expected key = value"));
            };
            let key = k.trim();
            let val = v.trim();

            if val.starts_with('[') {
                if val.contains(']') {
                    let values =
                        parse_string_array(val).map_err(|e| format!("line {line_no}: {e}"))?;
                    apply_array(&mut cfg, &section, key, values)
                        .map_err(|e| format!("line {line_no}: {e}"))?;
                } else {
                    pending_array_key = Some(key.to_string());
                    pending_array_buf.clear();
                    pending_array_buf.push_str(val);
                }
            } else {
                apply_scalar(&mut cfg, &section, key, val)
                    .map_err(|e| format!("line {line_no}: {e}"))?;
            }
        }

        if pending_array_key.is_some() {
            return Err("unterminated array in config".to_string());
        }

        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), String> {
        if self.poll_interval_ms < 200 {
            return Err("poll_interval_ms must be >= 200".to_string());
        }
        for (name, p) in [
            ("power-saver", &self.power_saver),
            ("balanced", &self.balanced),
            ("balanced-ac", &self.balanced_ac),
            ("performance", &self.performance),
        ] {
            if p.vip_uclamp_min > 1024
                || p.vip_uclamp_max > 1024
                || p.vip_uclamp_min > p.vip_uclamp_max
            {
                return Err(format!("invalid vip uclamp bounds in profile '{name}'"));
            }
            if p.other_uclamp_min > 1024
                || p.other_uclamp_max > 1024
                || p.other_uclamp_min > p.other_uclamp_max
            {
                return Err(format!("invalid other uclamp bounds in profile '{name}'"));
            }
            if !(-20..=19).contains(&p.vip_nice) || !(-20..=19).contains(&p.other_nice) {
                return Err(format!("nice value out of [-20, 19] in profile '{name}'"));
            }
            if p.display_refresh_hz != 0 && !(24..=240).contains(&p.display_refresh_hz) {
                return Err(format!(
                    "display_refresh_hz out of [24, 240] (or 0) in profile '{name}'"
                ));
            }
        }
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_interval_ms: 5000,
            focus_grace_ms: 3000,
            input_idle_secs: 10,
            background_reclaim_free_mb: 1536,
            startup_boost_secs: 10,
            platform_profile_hotkey: PlatformProfileHotkeyMode::Toggle,
            always_vip: Vec::new(),
            fallback_vip: vec![
                "firefox".into(),
                "org.mozilla.firefox".into(),
                "telegram".into(),
                "org.telegram.desktop".into(),
                "slack".into(),
                "com.slack.Slack".into(),
            ],
            vip_desktop: vec![
                "gnome-shell".into(),
                "mutter-x11-frames".into(),
                "Xwayland".into(),
                "kwin_wayland".into(),
                "sway".into(),
                "Hyprland".into(),
            ],
            exempt: vec![
                "systemd".into(),
                "systemd-journald".into(),
                "systemd-udevd".into(),
                "systemd-logind".into(),
                "systemd-resolved".into(),
                "dbus-broker".into(),
                "dbus-broker-launch".into(),
                "dbus-daemon".into(),
                "tuned".into(),
                "tuned-ppd".into(),
                "lapmode".into(),
                "polkitd".into(),
                "upowerd".into(),
                "rtkit-daemon".into(),
                "thermald".into(),
                "NetworkManager".into(),
                "wpa_supplicant".into(),
                "ModemManager".into(),
                "bluetoothd".into(),
                "pipewire".into(),
                "pipewire-pulse".into(),
                "wireplumber".into(),
                "ibus-daemon".into(),
                "gsd-media-keys".into(),
                "gsd-keyboard".into(),
                "gsd-power".into(),
                "gsd-sound".into(),
                "gsd-xsettings".into(),
                "xdg-desktop-portal".into(),
                "xdg-desktop-portal-gnome".into(),
                "xdg-desktop-portal-gtk".into(),
                "xdg-desktop-portal-kde".into(),
                "xdg-desktop-portal-wlr".into(),
                "xdg-document-portal".into(),
                "flatpak-portal".into(),
                "flatpak-session-helper".into(),
                "xdg-permission-store".into(),
                "p11-kit-server".into(),
                "p11-kit-remote".into(),
                "dconf-service".into(),
                "gvfsd".into(),
                "gvfsd-fuse".into(),
                "fusermount3".into(),
                "oo7-daemon".into(),
                "oo7-portal".into(),
                "ibus-portal".into(),
                "at-spi-bus-launcher".into(),
                "at-spi2-registryd".into(),
            ],
            managed_system_bg: vec![
                "dnf".into(),
                "dnf5".into(),
                "packagekitd".into(),
                "fwupd".into(),
                "rpm".into(),
                "flatpak".into(),
                "tracker-miner".into(),
                "localsearch".into(),
            ],
            performance_vts: Vec::new(),
            power_saver: ProfileSettings {
                turbo: false,
                p_core_epp: "power".into(),
                e_core_epp: "power".into(),
                p_core_max_freq_mhz: 0,
                e_core_max_freq_mhz: 1400,
                package_power_limit_w: 0,
                display_refresh_hz: 60,
                kbd_backlight_off: true,
                vip_cpus: CpuPool::Perf,
                vip_uclamp_min: 256,
                vip_uclamp_max: 1024,
                vip_nice: -5,
                other_cpus: CpuPool::All,
                other_cpu_budget_pct: 25,
                other_uclamp_min: 0,
                other_uclamp_max: 256,
                other_nice: 19,
            },
            balanced: ProfileSettings {
                turbo: true,
                p_core_epp: "balance_performance".into(),
                e_core_epp: "power".into(),
                p_core_max_freq_mhz: 0,
                e_core_max_freq_mhz: 1600,
                package_power_limit_w: 0,
                display_refresh_hz: 0,
                kbd_backlight_off: false,
                vip_cpus: CpuPool::Perf,
                vip_uclamp_min: 768,
                vip_uclamp_max: 1024,
                vip_nice: -5,
                other_cpus: CpuPool::All,
                other_cpu_budget_pct: 25,
                other_uclamp_min: 0,
                other_uclamp_max: 256,
                other_nice: 15,
            },
            balanced_ac: ProfileSettings {
                turbo: true,
                p_core_epp: "balance_performance".into(),
                e_core_epp: "balance_performance".into(),
                p_core_max_freq_mhz: 0,
                e_core_max_freq_mhz: 0,
                package_power_limit_w: 15,
                display_refresh_hz: 0,
                kbd_backlight_off: false,
                vip_cpus: CpuPool::Perf,
                vip_uclamp_min: 768,
                vip_uclamp_max: 1024,
                vip_nice: -5,
                other_cpus: CpuPool::All,
                other_cpu_budget_pct: 50,
                other_uclamp_min: 0,
                other_uclamp_max: 1024,
                other_nice: 5,
            },
            performance: ProfileSettings {
                turbo: true,
                p_core_epp: "performance".into(),
                e_core_epp: "performance".into(),
                p_core_max_freq_mhz: 0,
                e_core_max_freq_mhz: 0,
                package_power_limit_w: 0,
                display_refresh_hz: 0,
                kbd_backlight_off: false,
                vip_cpus: CpuPool::Perf,
                vip_uclamp_min: 768,
                vip_uclamp_max: 1024,
                vip_nice: -5,
                other_cpus: CpuPool::All,
                other_cpu_budget_pct: 75,
                other_uclamp_min: 0,
                other_uclamp_max: 1024,
                other_nice: 19,
            },
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_string(val: &str) -> Result<String, String> {
    let v = val.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        Ok(v[1..v.len() - 1].to_string())
    } else {
        Err(format!("expected quoted string, got '{v}'"))
    }
}

fn parse_string_array(val: &str) -> Result<Vec<String>, String> {
    let trimmed = val.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Err(format!("invalid array syntax: '{trimmed}'"));
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            ',' if !in_quotes => {
                let item = cur.trim();
                if !item.is_empty() {
                    out.push(parse_string(item)?);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let item = cur.trim();
    if !item.is_empty() {
        out.push(parse_string(item)?);
    }
    Ok(out)
}

fn apply_array(
    cfg: &mut Config,
    section: &str,
    key: &str,
    values: Vec<String>,
) -> Result<(), String> {
    match (section, key) {
        ("rules", "always_vip") | ("rules", "vip") => cfg.always_vip = values,
        ("rules", "fallback_vip") => cfg.fallback_vip = values,
        ("rules", "vip_desktop") => cfg.vip_desktop = values,
        ("rules", "exempt") => cfg.exempt = values,
        ("rules", "managed_system_bg") => cfg.managed_system_bg = values,
        ("rules", "performance_vts") | ("general", "performance_vts") => {
            let mut normalized = Vec::with_capacity(values.len());
            for raw in values {
                let norm = if matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "*" | "all" | "non-bridge"
                ) {
                    "*".to_string()
                } else {
                    let Some(v) = normalize_vt_name(&raw) else {
                        return Err(format!(
                            "invalid VT '{raw}' in performance_vts (expected tty1..tty63, vt1..vt63, 1..63, or '*')"
                        ));
                    };
                    v
                };
                if !normalized.contains(&norm) {
                    normalized.push(norm);
                }
            }
            cfg.performance_vts = normalized;
        }
        _ => return Err(format!("unknown array key [{section}].{key}")),
    }
    Ok(())
}

fn apply_scalar(cfg: &mut Config, section: &str, key: &str, val: &str) -> Result<(), String> {
    if section == "general" {
        match key {
            "poll_interval_ms" => {
                cfg.poll_interval_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid integer '{val}'"))?;
                return Ok(());
            }
            "focus_grace_ms" => {
                cfg.focus_grace_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid integer '{val}'"))?;
                return Ok(());
            }
            "background_reclaim_free_mb" => {
                cfg.background_reclaim_free_mb = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid integer '{val}'"))?;
                return Ok(());
            }
            "input_idle_secs" => {
                cfg.input_idle_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid integer '{val}'"))?;
                return Ok(());
            }
            "startup_boost_secs" => {
                cfg.startup_boost_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid integer '{val}'"))?;
                return Ok(());
            }
            "platform_profile_hotkey" => {
                let s = parse_string(val)?;
                cfg.platform_profile_hotkey = PlatformProfileHotkeyMode::parse(&s)?;
                return Ok(());
            }
            _ => return Err(format!("unknown key [{section}].{key}")),
        }
    }

    let profile = match section {
        "profiles.power-saver" => &mut cfg.power_saver,
        "profiles.balanced" => &mut cfg.balanced,
        "profiles.balanced-ac" => &mut cfg.balanced_ac,
        "profiles.performance" => &mut cfg.performance,
        _ => return Err(format!("unknown key [{section}].{key}")),
    };

    match key {
        "turbo" => {
            profile.turbo = match val {
                "true" => true,
                "false" => false,
                _ => return Err(format!("invalid bool '{val}'")),
            };
        }
        "p_core_epp" => profile.p_core_epp = parse_string(val)?,
        "e_core_epp" => profile.e_core_epp = parse_string(val)?,
        "p_core_max_freq_mhz" => {
            profile.p_core_max_freq_mhz =
                val.parse().map_err(|_| format!("invalid u64 '{val}'"))?;
        }
        "e_core_max_freq_mhz" => {
            profile.e_core_max_freq_mhz =
                val.parse().map_err(|_| format!("invalid u64 '{val}'"))?;
        }
        "package_power_limit_w" => {
            profile.package_power_limit_w =
                val.parse().map_err(|_| format!("invalid u32 '{val}'"))?;
        }
        "display_refresh_hz" => {
            profile.display_refresh_hz =
                val.parse().map_err(|_| format!("invalid u32 '{val}'"))?;
        }
        "kbd_backlight_off" => {
            profile.kbd_backlight_off = match val {
                "true" => true,
                "false" => false,
                _ => return Err(format!("invalid bool '{val}'")),
            };
        }
        "vip_cpus" => profile.vip_cpus = CpuPool::parse(&parse_string(val)?)?,
        "vip_uclamp_min" => {
            profile.vip_uclamp_min = val.parse().map_err(|_| format!("invalid u32 '{val}'"))?
        }
        "vip_uclamp_max" => {
            profile.vip_uclamp_max = val.parse().map_err(|_| format!("invalid u32 '{val}'"))?
        }
        "vip_nice" => profile.vip_nice = val.parse().map_err(|_| format!("invalid i32 '{val}'"))?,
        "other_cpus" => profile.other_cpus = CpuPool::parse(&parse_string(val)?)?,
        "other_cpu_budget_pct" => {
            profile.other_cpu_budget_pct = val.parse().map_err(|_| format!("invalid u32 '{val}'"))?
        }
        "other_uclamp_min" => {
            profile.other_uclamp_min = val.parse().map_err(|_| format!("invalid u32 '{val}'"))?
        }
        "other_uclamp_max" => {
            profile.other_uclamp_max = val.parse().map_err(|_| format!("invalid u32 '{val}'"))?
        }
        "other_nice" => {
            profile.other_nice = val.parse().map_err(|_| format!("invalid i32 '{val}'"))?
        }
        _ => return Err(format!("unknown key [{section}].{key}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_config_file() {
        let raw = include_str!("../config/config.toml");
        let cfg = Config::parse_toml(raw).expect("default config.toml must parse cleanly");
        assert_eq!(cfg.poll_interval_ms, 5000);
        assert_eq!(cfg.focus_grace_ms, 3000);
        assert_eq!(cfg.input_idle_secs, 10);
        assert_eq!(cfg.background_reclaim_free_mb, 1536);
        assert_eq!(cfg.startup_boost_secs, 10);
        assert_eq!(
            cfg.platform_profile_hotkey,
            PlatformProfileHotkeyMode::Toggle
        );
        assert!(cfg.always_vip.is_empty());
        assert!(cfg.fallback_vip.iter().any(|x| x == "firefox"));
        assert!(cfg.fallback_vip.iter().any(|x| x == "com.slack.Slack"));
        assert!(!cfg.power_saver.turbo);
        assert_eq!(cfg.power_saver.p_core_epp, "power");
        assert_eq!(cfg.power_saver.p_core_max_freq_mhz, 0);
        assert_eq!(cfg.power_saver.other_cpus, CpuPool::All);
        assert_eq!(cfg.power_saver.background_budget_millicpus(8), Some(2000));
        assert_eq!(cfg.power_saver.e_core_max_freq_mhz, 1400);
        assert_eq!(cfg.power_saver.other_uclamp_max, 256);
        assert_eq!(cfg.power_saver.display_refresh_hz, 60);
        assert!(cfg.power_saver.kbd_backlight_off);
        assert_eq!(cfg.power_saver.vip_uclamp_min, 256);
        assert!(cfg.balanced.turbo);
        assert_eq!(cfg.balanced.other_cpus, CpuPool::All);
        assert_eq!(cfg.balanced.background_budget_millicpus(8), Some(2000));
        assert_eq!(cfg.balanced.e_core_max_freq_mhz, 1600);
        assert_eq!(cfg.balanced.display_refresh_hz, 0);
        assert!(!cfg.balanced.kbd_backlight_off);
        assert_eq!(cfg.balanced.vip_uclamp_min, 768);
        assert_eq!(cfg.balanced_ac.other_cpus, CpuPool::All);
        assert_eq!(cfg.balanced_ac.background_budget_millicpus(8), Some(4000));
        assert_eq!(cfg.balanced_ac.e_core_epp, "balance_performance");
        assert_eq!(cfg.balanced_ac.e_core_max_freq_mhz, 0);
        assert_eq!(cfg.balanced_ac.package_power_limit_w, 15);
        assert_eq!(cfg.performance.package_power_limit_w, 0);
        assert_eq!(cfg.balanced_ac.other_uclamp_max, 1024);
        assert_eq!(cfg.balanced_ac.other_nice, 5);
        assert_eq!(cfg.performance.e_core_max_freq_mhz, 0);
        assert_eq!(cfg.performance.vip_cpus, CpuPool::Perf);
        assert_eq!(cfg.performance.vip_uclamp_min, 768);
        assert_eq!(cfg.performance.vip_nice, -5);
        assert_eq!(cfg.performance.other_cpus, CpuPool::All);
        assert_eq!(cfg.performance.other_uclamp_max, 1024);
        assert_eq!(cfg.performance.other_nice, 19);
        assert!(!cfg.performance.is_passthrough());
    }

    #[test]
    fn parses_profile_names() {
        assert_eq!(
            PowerProfile::parse_any("power-saver"),
            Some(PowerProfile::PowerSaver)
        );
        assert_eq!(
            PowerProfile::parse_any("lapmode-powersave\n"),
            Some(PowerProfile::PowerSaver)
        );
        assert_eq!(
            PowerProfile::parse_any("balanced"),
            Some(PowerProfile::Balanced)
        );
        assert_eq!(
            PowerProfile::parse_any("lapmode-balanced-battery"),
            Some(PowerProfile::Balanced)
        );
        assert_eq!(
            PowerProfile::parse_any("lapmode-performance"),
            Some(PowerProfile::Performance)
        );
        assert_eq!(PowerProfile::parse_any("unknown"), None);
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("90s").unwrap(), 90);
        assert_eq!(parse_duration_secs("120").unwrap(), 120);
        assert_eq!(parse_duration_secs("off").unwrap(), 0);
        assert_eq!(parse_duration_secs("2h").unwrap(), 3600);
        assert!(parse_duration_secs("nope").is_err());
        assert_eq!(parse_duration_uncapped("2h").unwrap(), 7200);
    }

    #[test]
    fn roundtrips_vip_overrides_and_rejects_bad_patterns() {
        let mut ov = VipOverrides::default();
        ov.add("Brave").unwrap();
        ov.add("com.discordapp.Discord").unwrap();
        ov.remove("slack").unwrap();
        assert!(ov.add("bad pattern; rm -rf").is_err());

        let text = ov.serialize();
        let parsed = VipOverrides::parse(&text);
        assert_eq!(parsed, ov);
    }

    #[test]
    fn normalizes_and_parses_performance_vts() {
        assert_eq!(normalize_vt_name("tty10").as_deref(), Some("tty10"));
        assert_eq!(normalize_vt_name("TTY10").as_deref(), Some("tty10"));
        assert_eq!(normalize_vt_name("vt10").as_deref(), Some("tty10"));
        assert_eq!(normalize_vt_name("10").as_deref(), Some("tty10"));
        assert_eq!(normalize_vt_name("/dev/tty10\n").as_deref(), Some("tty10"));
        assert_eq!(normalize_vt_name("tty0"), None);
        assert_eq!(normalize_vt_name("tty64"), None);
        assert_eq!(normalize_vt_name("pts/0"), None);
        assert_eq!(normalize_vt_name(""), None);

        let toml = r#"
[rules]
performance_vts = ["tty10", "vt11", "10"]
"#;
        let cfg = Config::parse_toml(toml).expect("valid performance_vts must parse");
        assert_eq!(cfg.performance_vts, vec!["tty10", "tty11"]);
        assert!(cfg.is_performance_vt("tty10"));
        assert!(cfg.is_performance_vt("vt11"));
        assert!(!cfg.is_performance_vt("tty2"));

        let bad = r#"
[rules]
performance_vts = ["tty0"]
"#;
        assert!(Config::parse_toml(bad).is_err());

        let wild = r#"
[rules]
performance_vts = ["*"]
"#;
        let cfg_wild = Config::parse_toml(wild).expect("wildcard performance_vts must parse");
        assert_eq!(cfg_wild.performance_vts, vec!["*"]);
        assert!(cfg_wild.matches_performance_vt("tty10", false));
        assert!(cfg_wild.matches_performance_vt("tty3", false));
        assert!(!cfg_wild.matches_performance_vt("tty2", true));
    }

    #[test]
    fn parses_platform_profile_hotkey_modes() {
        assert_eq!(
            Config::default().platform_profile_hotkey,
            PlatformProfileHotkeyMode::Toggle
        );
        assert_eq!(
            PlatformProfileHotkeyMode::parse("toggle").unwrap(),
            PlatformProfileHotkeyMode::Toggle
        );
        assert_eq!(
            PlatformProfileHotkeyMode::parse("balanced-performance").unwrap(),
            PlatformProfileHotkeyMode::Toggle
        );
        assert_eq!(
            PlatformProfileHotkeyMode::parse("sync").unwrap(),
            PlatformProfileHotkeyMode::Sync
        );
        assert_eq!(
            PlatformProfileHotkeyMode::parse("OFF").unwrap(),
            PlatformProfileHotkeyMode::Off
        );
        assert!(PlatformProfileHotkeyMode::parse("bogus").is_err());

        let cfg_sync = Config::parse_toml("[general]\nplatform_profile_hotkey = \"sync\"\n")
            .expect("valid platform_profile_hotkey must parse");
        assert_eq!(
            cfg_sync.platform_profile_hotkey,
            PlatformProfileHotkeyMode::Sync
        );

        let cfg_off = Config::parse_toml("[general]\nplatform_profile_hotkey = \"off\"\n")
            .expect("valid platform_profile_hotkey off must parse");
        assert_eq!(
            cfg_off.platform_profile_hotkey,
            PlatformProfileHotkeyMode::Off
        );

        assert!(
            Config::parse_toml("[general]\nplatform_profile_hotkey = \"invalid\"\n").is_err()
        );
    }

    #[test]
    fn parses_and_validates_eco_display_and_freq_caps() {
        let toml = r#"
[profiles.power-saver]
p_core_max_freq_mhz = 1600
package_power_limit_w = 9
display_refresh_hz = 60
kbd_backlight_off = true

[profiles.balanced]
display_refresh_hz = 0
kbd_backlight_off = false
"#;
        let cfg = Config::parse_toml(toml).expect("valid eco display and freq caps must parse");
        assert_eq!(cfg.power_saver.p_core_max_freq_mhz, 1600);
        assert_eq!(cfg.power_saver.package_power_limit_w, 9);
        assert_eq!(cfg.power_saver.display_refresh_hz, 60);
        assert!(cfg.power_saver.kbd_backlight_off);
        assert_eq!(cfg.balanced.display_refresh_hz, 0);
        assert!(!cfg.balanced.kbd_backlight_off);

        assert!(
            Config::parse_toml("[profiles.power-saver]\ndisplay_refresh_hz = 10\n").is_err()
        );
        assert!(
            Config::parse_toml("[profiles.power-saver]\ndisplay_refresh_hz = 500\n").is_err()
        );
        assert!(
            Config::parse_toml("[profiles.power-saver]\nkbd_backlight_off = \"yes\"\n").is_err()
        );
    }
}

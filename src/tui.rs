use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read, Write};
use std::mem;

use crate::config::{Config, PowerProfile, normalize_vip_pattern};
use crate::energy::{BatteryStatus, app_group_name, format_duration};
use crate::linux;
use crate::policy::{
    FocusTarget, ProcessClass, ProcessSnapshot, RuntimeOverlays, classify_processes,
};
use crate::topology::CpuTopology;

const IGNORED_TUI_APPS: &[&str] = &[
    "zsh",
    "bash",
    "sh",
    "fish",
    "bwrap",
    "cat",
    "sleep",
    "dbus-broker-launch",
    "xdg-dbus-proxy",
    "xdg-desktop-portal",
    "xdg-desktop-portal-gnome",
    "xdg-desktop-portal-gtk",
    "xdg-document-portal",
    "xdg-permission-store",
    "at-spi-bus-launcher",
    "at-spi2-registryd",
    "gvfsd",
    "gvfsd-fuse",
    "gvfsd-trash",
    "gvfsd-metadata",
    "gvfsd-network",
    "gvfs-udisks2-volume-monitor",
    "gvfs-gphoto2-volume-monitor",
    "gvfs-mtp-volume-monitor",
    "gvfs-afc-volume-monitor",
    "gvfs-goa-volume-monitor",
    "gnome-session-service",
    "gnome-session-ctl",
    "gnome-session-init-worker",
    "gdm-wayland-session",
    "gdm-session-worker",
    "gjs-console",
    "glycin-image-rs",
    "oo7-daemon",
    "uresourced",
    "dconf-service",
    "evolution-source-registry",
    "evolution-calendar-factory",
    "evolution-addressbook-factory",
    "flatpak-spawn",
    "flatpak-session-helper",
    "flatpak-portal",
    "goa-daemon",
    "goa-identity-service",
    "ibus-x11",
    "ibus-portal",
    "ibus-extension-gtk3",
    "ibus-engine-simple",
    "sd_dummy",
    "sd_espeak-ng",
    "speech-dispatcher",
    "chrome_crashpad_handler",
    "crashhelper",
    "zypak-sandbox",
    "zypak-helper",
    "cgroupify",
    "conmon",
    "pasta.avx2",
    "rofiles-fuse",
    "(sd-pam)",
    "podman (containers)",
    "docker (containers)",
];

#[derive(Debug, Clone)]
pub struct VipEntry {
    pub name: String,
    pub pattern: String,
    pub proc_count: usize,
    pub always_vip: bool,
    pub is_focused: bool,
}

pub fn is_interactive_tty() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 }
}

pub(crate) fn is_noise_app(name: &str, cfg: &Config) -> bool {
    let low = name.to_ascii_lowercase();
    if low.starts_with("gsd-")
        || low.starts_with("gvfs")
        || low.starts_with("xdg-")
        || low.starts_with("evolution-")
        || low.starts_with("ibus-")
        || low.starts_with("gnome-shell-")
        || low.starts_with("glycin-")
        || low.starts_with("systemd")
        || low.starts_with("python3")
    {
        return true;
    }
    if IGNORED_TUI_APPS.iter().any(|&x| x == low) {
        return true;
    }
    if cfg.exempt.iter().any(|e| e.eq_ignore_ascii_case(&low)) {
        return true;
    }
    if cfg.vip_desktop.iter().any(|d| d.eq_ignore_ascii_case(&low)) {
        return true;
    }
    false
}

/// Build sorted list of user apps + currently saved always-VIP entries for the interactive picker.
pub fn build_vip_entries(
    procs: &[ProcessSnapshot],
    cfg: &Config,
    always_vip: &[String],
    focused_label: Option<&str>,
) -> Vec<VipEntry> {
    let vip_set: BTreeSet<String> = always_vip.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut counts: BTreeMap<String, (String, usize)> = BTreeMap::new();

    for p in procs {
        if p.is_kernel_thread || !p.cgroup.contains("/user.slice/") {
            continue;
        }
        let name = app_group_name(p);
        if is_noise_app(&name, cfg) {
            continue;
        }
        let Ok(pat) = normalize_vip_pattern(&name) else {
            continue;
        };
        let entry = counts.entry(pat.clone()).or_insert((name, 0));
        entry.1 += 1;
    }

    // Ensure already-configured always-VIP apps appear even if not currently running
    for pat in &vip_set {
        counts
            .entry(pat.clone())
            .or_insert_with(|| (pat.clone(), 0));
    }

    let focused_low = focused_label.map(|s| s.to_ascii_lowercase());

    let mut items: Vec<VipEntry> = counts
        .into_iter()
        .map(|(pattern, (name, proc_count))| {
            let is_focused = focused_low
                .as_deref()
                .is_some_and(|f| f == pattern || f.split('.').any(|seg| seg == pattern));
            let always = vip_set.contains(&pattern);
            VipEntry {
                name,
                pattern,
                proc_count,
                always_vip: always,
                is_focused,
            }
        })
        .collect();

    // Sort: always-VIP first, then focused, then alphabetical
    items.sort_by(|a, b| {
        b.always_vip
            .cmp(&a.always_vip)
            .then_with(|| b.is_focused.cmp(&a.is_focused))
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

struct RawTermGuard {
    orig: libc::termios,
}

impl RawTermGuard {
    fn enter() -> io::Result<Self> {
        unsafe {
            let mut orig: libc::termios = mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut orig) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = orig;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut out = io::stdout();
            let _ = out.write_all(b"\x1b[?25l");
            let _ = out.flush();
            Ok(Self { orig })
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.orig);
        }
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?25h");
        let _ = out.flush();
    }
}

pub fn run_interactive_vip(
    cfg: &Config,
    ov: &RuntimeOverlays,
    focused_label: Option<&str>,
    always_vip_live: &[String],
) -> io::Result<()> {
    let procs = linux::scan_processes();
    let effective_always = if always_vip_live.is_empty() {
        ov.always_vip_patterns(cfg)
    } else {
        always_vip_live.to_vec()
    };
    let mut items = build_vip_entries(&procs, cfg, &effective_always, focused_label);

    if items.is_empty() {
        println!("No running desktop apps found.");
        return Ok(());
    }

    let _guard = RawTermGuard::enter()?;
    let mut selected: usize = 0;
    let mut status_msg = String::new();
    let mut drawn_lines: usize = 0;
    let mut stdin = io::stdin();

    loop {
        drawn_lines = render(&items, selected, focused_label, &status_msg, drawn_lines)?;

        let mut buf = [0u8; 3];
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            break;
        }

        match buf[0] {
            b'q' | b'Q' | 3 => break, // q or Ctrl+C
            b'j' | b'J' => {
                if selected + 1 < items.len() {
                    selected += 1;
                }
            }
            b'k' | b'K' => {
                selected = selected.saturating_sub(1);
            }
            b' ' | b'\r' | b'\n' => {
                if let Some(item) = items.get_mut(selected) {
                    let enable = !item.always_vip;
                    let cmd = if enable {
                        format!("VIP_ADD {} save", item.pattern)
                    } else {
                        format!("VIP_REMOVE {} save", item.pattern)
                    };
                    match linux::send_control_command(&cmd) {
                        Ok(resp) if resp.starts_with("OK") => {
                            item.always_vip = enable;
                            status_msg = if enable {
                                format!("Pinned '{}' as always-VIP (saved)", item.name)
                            } else {
                                format!("Unpinned '{}' (focus-only now)", item.name)
                            };
                        }
                        Ok(resp) => {
                            status_msg = format!("Error: {resp}");
                        }
                        Err(e) => {
                            status_msg = format!("Daemon error: {e}");
                        }
                    }
                }
            }
            27 => {
                // Escape or ANSI arrow sequence (\x1b[A / \x1b[B)
                if n == 1 {
                    break;
                }
                if n >= 3 && buf[1] == b'[' {
                    match buf[2] {
                        b'A' => selected = selected.saturating_sub(1),
                        b'B' => {
                            if selected + 1 < items.len() {
                                selected += 1;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    // Move cleanly below our TUI block before returning to shell prompt
    let mut out = io::stdout();
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

fn render(
    items: &[VipEntry],
    selected: usize,
    focused_label: Option<&str>,
    status_msg: &str,
    prev_lines: usize,
) -> io::Result<usize> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    if prev_lines > 0 {
        write!(out, "\x1b[{prev_lines}A\r")?;
    }

    let mut lines = 0usize;
    let focus_str = focused_label.unwrap_or("fallback");
    writeln!(
        out,
        "\x1b[2K\x1b[1mlapmode vip\x1b[0m  \x1b[2m(focused: {focus_str} | checked apps stay boosted in background)\x1b[0m"
    )?;
    lines += 1;
    writeln!(out, "\x1b[2K")?;
    lines += 1;

    for (idx, item) in items.iter().enumerate() {
        let is_sel = idx == selected;
        let cursor = if is_sel { "\x1b[1;31m>\x1b[0m" } else { " " };
        let check = if item.always_vip {
            "\x1b[1;32m[x]\x1b[0m"
        } else {
            "\x1b[2m[ ]\x1b[0m"
        };
        let state = if item.always_vip {
            "\x1b[32malways-VIP\x1b[0m"
        } else if item.is_focused {
            "\x1b[33mfocused\x1b[0m"
        } else if item.proc_count == 0 {
            "\x1b[2mnot running\x1b[0m"
        } else {
            "\x1b[2mfocus-only\x1b[0m"
        };
        let procs = if item.proc_count > 0 {
            format!(
                " ({} proc{})",
                item.proc_count,
                if item.proc_count == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        if is_sel {
            writeln!(
                out,
                "\x1b[2K {cursor} {check} \x1b[1m{:<20}\x1b[0m  {state}\x1b[2m{procs}\x1b[0m",
                item.name
            )?;
        } else {
            writeln!(
                out,
                "\x1b[2K {cursor} {check} {:<20}  {state}\x1b[2m{procs}\x1b[0m",
                item.name
            )?;
        }
        lines += 1;
    }

    writeln!(out, "\x1b[2K")?;
    lines += 1;
    if status_msg.is_empty() {
        writeln!(
            out,
            "\x1b[2K\x1b[2mUp/Down (j/k): move   Space/Enter: toggle & save   q/Esc: quit\x1b[0m"
        )?;
    } else {
        writeln!(
            out,
            "\x1b[2K\x1b[36m{status_msg}\x1b[0m  \x1b[2m(Space: toggle, q: quit)\x1b[0m"
        )?;
    }
    lines += 1;
    out.flush()?;
    Ok(lines)
}

fn wait_key_timeout(timeout_ms: i32) -> Option<u8> {
    let mut pfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
        let mut b = [0u8; 1];
        if io::stdin().read(&mut b).ok() == Some(1) {
            return Some(b[0]);
        }
    }
    None
}

fn format_clock_hms(unix_ts: u64) -> String {
    let t = unix_ts as libc::time_t;
    let mut tm: libc::tm = unsafe { mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn pct_bar(pct: f64, width: usize, color: &str) -> String {
    let ratio = (pct / 100.0).clamp(0.0, 1.0);
    let filled = (ratio * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!(
        "{color}{}\x1b[2;37m{}\x1b[0m",
        "█".repeat(filled),
        "░".repeat(empty)
    )
}

fn cpu_busy_pct(
    cpu_id: usize,
    prev: &std::collections::HashMap<usize, (u64, u64)>,
    cur: &std::collections::HashMap<usize, (u64, u64)>,
) -> f64 {
    let (Some(&(t1, i1)), Some(&(t2, i2))) = (prev.get(&cpu_id), cur.get(&cpu_id)) else {
        return 0.0;
    };
    let dt = t2.saturating_sub(t1);
    let di = i2.saturating_sub(i1);
    if dt == 0 {
        0.0
    } else {
        (dt.saturating_sub(di) as f64 / dt as f64 * 100.0).clamp(0.0, 100.0)
    }
}

fn extract_str(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = json.find(&pat)? + pat.len();
    let rest = &json[start..];
    let mut out = String::new();
    let mut esc = false;
    for ch in rest.chars() {
        if esc {
            out.push(ch);
            esc = false;
            continue;
        }
        match ch {
            '\\' => esc = true,
            '"' => return Some(out),
            _ => out.push(ch),
        }
    }
    None
}

fn extract_u64(json: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let pos = json.find(&pat)? + pat.len();
    let digits: String = json[pos..]
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn extract_arr(json: &str, key: &str) -> Option<Vec<String>> {
    let pat = format!("\"{key}\":[");
    let start = json.find(&pat)? + pat.len();
    let end = json[start..].find(']')?;
    let inner = json[start..start + end].trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut esc = false;
    for ch in inner.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_str => esc = true,
            '"' => {
                if in_str {
                    out.push(cur.clone());
                    cur.clear();
                }
                in_str = !in_str;
            }
            _ if in_str => cur.push(ch),
            _ => {}
        }
    }
    Some(out)
}

fn extract_u16_arr(json: &str, key: &str) -> Option<Vec<u16>> {
    let pat = format!("\"{key}\":[");
    let start = json.find(&pat)? + pat.len();
    let end = json[start..].find(']')?;
    let inner = json[start..start + end].trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for tok in inner.split(',') {
        if let Ok(v) = tok.trim().parse::<u16>() {
            out.push(v);
        }
    }
    Some(out)
}

struct AltScreenGuard;

impl AltScreenGuard {
    fn enter() -> io::Result<Self> {
        let mut out = io::stdout();
        out.write_all(b"\x1b[?1049h\x1b[2J\x1b[H")?;
        out.flush()?;
        Ok(Self)
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?1049l");
        let _ = out.flush();
    }
}

pub fn run_monitor(cfg: &Config, base_ov: &RuntimeOverlays, topo: &CpuTopology) -> io::Result<()> {
    let _alt = AltScreenGuard::enter()?;
    let _raw = RawTermGuard::enter()?;

    let mut events: VecDeque<String> = VecDeque::with_capacity(14);
    let mut prev_focus: Option<String> = None;
    let mut prev_profile: Option<String> = None;
    let mut prev_on_ac: Option<bool> = None;
    let mut prev_idle: Option<(bool, bool)> = None;
    let mut prev_boosted: BTreeSet<String> = BTreeSet::new();
    let mut initialized_boosted = false;
    let mut prev_turbo: u64 = 0;
    let mut local_hist = crate::energy::TelemetryHistory::default();
    let mut prev_cpu_stat = linux::read_per_cpu_stat();
    let mut proc_cache = linux::ProcScanCache::default();
    let mut tick_count: u64 = 0;
    let mut toast_msg = String::new();
    let mut toast_ticks: u8 = 0;

    let push_event = |events: &mut VecDeque<String>, line: String| {
        events.push_front(line);
        while events.len() > 10 {
            events.pop_back();
        }
    };

    loop {
        let now_ts = linux::unix_now_secs();
        let ts = format_clock_hms(now_ts);

        let live_json = linux::send_control_command("STATUS").ok();
        let (base_prof, _) = linux::read_active_profile();
        let eff_prof = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "effective_profile"))
            .unwrap_or_else(|| base_prof.as_str().to_string());
        let focus_active = live_json
            .as_deref()
            .is_some_and(|j| j.contains("\"focus_active\":true"));
        let input_idle = live_json
            .as_deref()
            .is_some_and(|j| j.contains("\"input_idle\":true"));
        let idle_media_keep = live_json
            .as_deref()
            .is_some_and(|j| j.contains("\"idle_media_keep\":true"));
        let idle_quiet = live_json
            .as_deref()
            .map(|j| j.contains("\"idle_quiet\":true"))
            .unwrap_or(input_idle && !idle_media_keep && eff_prof != "performance");
        let focused = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "focused"))
            .unwrap_or_else(|| "fallback".to_string());
        let turbo_secs = live_json
            .as_deref()
            .and_then(|j| extract_u64(j, "turbo_remaining_secs"))
            .unwrap_or(0);
        let full_leases = live_json
            .as_deref()
            .and_then(|j| extract_u64(j, "full_leases"))
            .unwrap_or(0);
        let active_vt = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "active_vt"));
        let vt_performance = live_json
            .as_deref()
            .is_some_and(|j| j.contains("\"vt_performance\":true"));
        let avg5_mw = live_json
            .as_deref()
            .and_then(|j| extract_u64(j, "avg5_mw"))
            .unwrap_or(0);
        let pkg_now_mw = live_json
            .as_deref()
            .and_then(|j| extract_u64(j, "pkg_now_mw"))
            .or_else(|| live_json.as_deref().and_then(|j| extract_u64(j, "pkg_mw")))
            .unwrap_or(0);
        let on_ac = live_json
            .as_deref()
            .map(|j| j.contains("\"on_ac\":true"))
            .unwrap_or_else(linux::is_on_ac_power);
        let bg_pool_str = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "bg_pool"))
            .unwrap_or_else(|| {
                let pe = PowerProfile::parse_any(&eff_prof).unwrap_or(PowerProfile::Balanced);
                cfg.profile_settings_for(pe, on_ac)
                    .other_cpus
                    .as_str()
                    .to_string()
            });
        let bg_cpus_str = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "bg_cpus"))
            .unwrap_or_else(|| {
                let pe = PowerProfile::parse_any(&eff_prof).unwrap_or(PowerProfile::Balanced);
                crate::topology::format_cpu_list(
                    topo.cpus_for_pool(cfg.profile_settings_for(pe, on_ac).other_cpus),
                )
            });
        let lpe_max_mhz = live_json
            .as_deref()
            .and_then(|j| extract_u64(j, "lpe_max_mhz"))
            .unwrap_or_else(|| {
                let pe = PowerProfile::parse_any(&eff_prof).unwrap_or(PowerProfile::Balanced);
                cfg.profile_settings_for(pe, on_ac).e_core_max_freq_mhz
            });
        let has_override = live_json
            .as_deref()
            .is_some_and(|j| j.contains("\"has_override\":true"));

        let procs = proc_cache.scan(tick_count % 30 == 0);
        tick_count = tick_count.wrapping_add(1);
        // Classify live processes to detect boosted app transitions
        let mut ov = RuntimeOverlays {
            persisted: base_ov.persisted.clone(),
            uptime_ticks: linux::read_uptime_ticks(),
            boosted_pids: live_json
                .as_deref()
                .map(crate::parse_boosts)
                .unwrap_or_default()
                .into_iter()
                .map(|(pid, _)| pid)
                .collect(),
            ..Default::default()
        };
        if focus_active {
            ov.focus_active = true;
            ov.user_input_idle = input_idle;
            ov.idle_media_keep = idle_media_keep;
            if let Some(tokens) = live_json
                .as_deref()
                .and_then(|j| extract_arr(j, "vip_patterns"))
            {
                ov.current_focus = Some(FocusTarget { pid: None, tokens });
            }
            if crate::policy::is_focused_terminal(&ov) && ov.is_focus_boost_active() {
                let eligible = crate::policy::eligible_terminal_pty_minors(&procs);
                let empty = std::collections::HashSet::new();
                ov.active_pty_minors = linux::resolve_active_pty_minors(&empty, &eligible);
            }
        }
        let classes = classify_processes(&procs, cfg, &ov);

        let prof_enum = PowerProfile::parse_any(&eff_prof).unwrap_or(PowerProfile::Balanced);
        let is_full_send = prof_enum == PowerProfile::Performance;

        let mut boosted_apps: BTreeMap<String, usize> = BTreeMap::new();
        let mut bg_apps: BTreeMap<String, usize> = BTreeMap::new();
        for p in &procs {
            if p.is_kernel_thread {
                continue;
            }
            let name = app_group_name(p);
            if is_noise_app(&name, cfg) {
                continue;
            }
            match classes.get(&p.pid).copied().unwrap_or(ProcessClass::Exempt) {
                ProcessClass::Vip => {
                    *boosted_apps.entry(name).or_default() += 1;
                }
                ProcessClass::BackgroundDrm | ProcessClass::Other => {
                    if is_full_send {
                        *boosted_apps.entry(name).or_default() += 1;
                    } else {
                        *bg_apps.entry(name).or_default() += 1;
                    }
                }
                ProcessClass::Exempt => {}
            }
        }

        let cur_boosted_set: BTreeSet<String> = boosted_apps.keys().cloned().collect();

        // Detect & record live transitions
        if let Some(pf) = &prev_profile
            && *pf != eff_prof
        {
            push_event(
                &mut events,
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;33m⚡ PROFILE\x1b[0m  {pf} -> \x1b[1m{eff_prof}\x1b[0m"
                ),
            );
        }
        prev_profile = Some(eff_prof.clone());

        if let Some(prev_ac) = prev_on_ac
            && prev_ac != on_ac
        {
            let lpe_str = if lpe_max_mhz == 0 {
                "max MHz".to_string()
            } else {
                format!("{lpe_max_mhz} MHz")
            };
            let msg = if on_ac {
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;36m⚡ POWER  \x1b[0m  AC plugged in -> BG {bg_cpus_str} @ {lpe_str}"
                )
            } else {
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;32m🔋 POWER  \x1b[0m  On battery -> cool-lap BG {bg_cpus_str} @ {lpe_str}"
                )
            };
            push_event(&mut events, msg);
        }
        prev_on_ac = Some(on_ac);

        if let Some(pf) = &prev_focus
            && *pf != focused
        {
            push_event(
                &mut events,
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;36m● FOCUS  \x1b[0m  {pf} -> \x1b[1;37m{focused}\x1b[0m"
                ),
            );
        }
        prev_focus = Some(focused.clone());

        if !is_full_send
            && let Some(pi) = prev_idle
            && pi != (input_idle, idle_media_keep)
        {
            let msg = if input_idle && idle_media_keep {
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;33m▶ MEDIA  \x1b[0m  input idle, but {focused} active (GPU/audio) -> kept on P-cores"
                )
            } else if idle_quiet {
                let bg_desc = if on_ac {
                    "P-cores sleeping (compositor on LP-E)".to_string()
                } else {
                    format!(
                        "P-cores sleeping, BG {bg_pool_str} @ {} MHz",
                        if lpe_max_mhz > 0 {
                            lpe_max_mhz.to_string()
                        } else {
                            "max".to_string()
                        }
                    )
                };
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;32m☾ IDLE   \x1b[0m  no input -> {bg_desc}"
                )
            } else if input_idle {
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;32m☾ IDLE   \x1b[0m  no input -> demoted {focused} to LP-E"
                )
            } else {
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;31m☀ ACTIVE \x1b[0m  input detected -> snapped {focused} back to P-cores"
                )
            };
            push_event(&mut events, msg);
        }
        prev_idle = Some((input_idle, idle_media_keep));

        if initialized_boosted && !is_full_send {
            let ps = cfg.profile_settings_for(prof_enum, on_ac);
            let vip_cpus_str = crate::topology::format_cpu_list(topo.cpus_for_pool(ps.vip_cpus));
            for added in cur_boosted_set.difference(&prev_boosted) {
                let n = boosted_apps.get(added).copied().unwrap_or(1);
                push_event(
                    &mut events,
                    format!(
                        "\x1b[2m{ts}\x1b[0m  \x1b[1;31m▲ P-CORE \x1b[0m  \x1b[1m{added}\x1b[0m ({n}p) -> {vip_cpus_str}, uclamp {}..{}",
                        ps.vip_uclamp_min, ps.vip_uclamp_max
                    ),
                );
            }
            for dropped in prev_boosted.difference(&cur_boosted_set) {
                push_event(
                    &mut events,
                    format!(
                        "\x1b[2m{ts}\x1b[0m  \x1b[1;32m▼ LP-E   \x1b[0m  {dropped} -> {bg_cpus_str}, uclamp {}..{}",
                        ps.other_uclamp_min, ps.other_uclamp_max
                    ),
                );
            }
        }
        prev_boosted = cur_boosted_set;
        initialized_boosted = true;

        if turbo_secs > 0 && prev_turbo == 0 {
            push_event(
                &mut events,
                format!(
                    "\x1b[2m{ts}\x1b[0m  \x1b[1;35m★ TURBO  \x1b[0m  Full Send active ({turbo_secs}s)"
                ),
            );
        } else if turbo_secs == 0 && prev_turbo > 0 {
            push_event(
                &mut events,
                format!("\x1b[2m{ts}\x1b[0m  \x1b[2m○ TURBO  \x1b[0m  Full Send ended"),
            );
        }
        prev_turbo = turbo_secs;

        let bat = linux::read_battery_sample();
        // Avoid duplicating EC fan queries when daemon STATUS already provided fan telemetry.
        let therm = if let Some(j) = live_json.as_deref() {
            let mut t = linux::read_temps_only();
            t.fan_rpms = extract_u16_arr(j, "fan_rpms")
                .unwrap_or_default()
                .into_iter()
                .map(u32::from)
                .collect();
            t.fan_level = extract_str(j, "fan_level");
            t.fan1_level = extract_str(j, "fan1_level");
            t.fan2_level = extract_str(j, "fan2_level");
            t.dual_fan_available = j.contains("\"dual_fan\":true");
            t.fan_control_enabled = j.contains("\"fan_ctrl\":true");
            t
        } else {
            linux::read_thermal_snapshot()
        };
        let bat_now_w = bat.power_now_uw as f64 / 1_000_000.0;
        let pkg_now_w = pkg_now_mw as f64 / 1000.0;
        let (now_w, using_pkg_w, p_label) = resolve_monitor_power(bat_now_w, pkg_now_w);
        local_hist.push(
            now_ts,
            (bat_now_w > 0.1).then_some(bat_now_w),
            (pkg_now_w > 0.05).then_some(pkg_now_w),
            therm.pkg_temp_c,
            therm.skin_temp_c,
        );
        let hist_step_secs = live_json
            .as_deref()
            .and_then(|j| extract_u64(j, "hist_step_secs"))
            .unwrap_or_else(|| local_hist.bucket_secs());
        let local_snap = local_hist.snapshot();
        let hist_power_key = if using_pkg_w {
            "hist_pkg_dw"
        } else {
            "hist_bat_dw"
        };
        let hist_p_raw = live_json
            .as_deref()
            .and_then(|j| {
                extract_u16_arr(j, hist_power_key)
                    .filter(|v| !v.is_empty())
                    .or_else(|| extract_u16_arr(j, "hist_power_dw").filter(|v| !v.is_empty()))
            })
            .unwrap_or_else(|| {
                if using_pkg_w {
                    local_snap.pkg_power_dw
                } else {
                    local_snap.bat_power_dw
                }
            });
        let hist_t_raw = live_json
            .as_deref()
            .and_then(|j| extract_u16_arr(j, "hist_pkg_c"))
            .filter(|v| !v.is_empty())
            .unwrap_or(local_snap.pkg_c);
        let hist_s_raw = live_json
            .as_deref()
            .and_then(|j| extract_u16_arr(j, "hist_skin_c"))
            .filter(|v| !v.is_empty())
            .unwrap_or(local_snap.skin_c);
        let power_hist: Vec<f64> = hist_p_raw.iter().map(|&dw| dw as f64 / 10.0).collect();
        let pkg_temp_hist: Vec<f64> = hist_t_raw.iter().map(|&c| c as f64).collect();
        let skin_temp_hist: Vec<f64> = hist_s_raw.iter().map(|&c| c as f64).collect();
        let cpus = linux::read_cpu_runtime_status(topo);
        let cur_cpu_stat = linux::read_per_cpu_stat();
        let no_turbo = linux::read_no_turbo();

        // Render frame to alternate screen without flicker
        let mut out = io::BufWriter::new(io::stdout().lock());
        write!(out, "\x1b[H")?;

        let prof_badge = match PowerProfile::parse_any(&eff_prof) {
            Some(PowerProfile::PowerSaver) => "\x1b[1;30;46m POWER-SAVER \x1b[0m",
            Some(PowerProfile::Performance) => "\x1b[1;37;41m PERFORMANCE \x1b[0m",
            _ if on_ac && idle_quiet => "\x1b[1;30;42m BALANCED AC IDLE \x1b[0m",
            _ if on_ac => "\x1b[1;30;42m BALANCED AC++ \x1b[0m",
            _ if idle_quiet => "\x1b[1;30;46m BALANCED IDLE \x1b[0m",
            _ => "\x1b[1;30;42m BALANCED \x1b[0m",
        };
        let turbo_str = match no_turbo {
            Some(false) => "\x1b[1;32mON\x1b[0m",
            Some(true) => "\x1b[1;33mOFF\x1b[0m",
            None => "?",
        };
        let idle_badge = if input_idle && idle_media_keep {
            " \x1b[1;33m[IDLE:MEDIA]\x1b[0m"
        } else if idle_quiet {
            " \x1b[1;36m[P-SLEEP]\x1b[0m"
        } else if input_idle {
            " \x1b[1;32m[IDLE->LP-E]\x1b[0m"
        } else {
            ""
        };
        let extra = if vt_performance {
            format!(
                "  \x1b[1;35m[VT {}]\x1b[0m",
                active_vt.as_deref().unwrap_or("perf")
            )
        } else if turbo_secs > 0 {
            format!("  \x1b[1;35m[FULL SEND {turbo_secs}s]\x1b[0m")
        } else if full_leases > 0 {
            format!("  \x1b[1;35m[CLI LEASE x{full_leases}]\x1b[0m")
        } else {
            String::new()
        };

        writeln!(
            out,
            "\x1b[2K\x1b[1;31m■\x1b[0m \x1b[1mlapmode monitor\x1b[0m   {prof_badge}   turbo:{turbo_str}   focus:\x1b[1;36m{focused}\x1b[0m{idle_badge}{extra}"
        )?;

        if bat.present {
            let st = bat.status.unwrap_or(BatteryStatus::Unknown);
            let est_w = if avg5_mw > 200 {
                avg5_mw as f64 / 1000.0
            } else {
                now_w
            };
            let energy_now_wh = bat.energy_now_uwh as f64 / 1_000_000.0;
            let eta_str = if st == BatteryStatus::Discharging && est_w > 0.2 {
                format!(
                    "\x1b[1;32m~{} left\x1b[0m (@ {:.1}W avg, {:.1}W now)",
                    format_duration(((energy_now_wh / est_w) * 3600.0) as u64),
                    est_w,
                    bat_now_w
                )
            } else if st == BatteryStatus::Charging && bat_now_w > 0.5 {
                let energy_full_wh = bat.energy_full_uwh as f64 / 1_000_000.0;
                let to_full = if energy_full_wh > energy_now_wh {
                    format!(
                        " (~{} to full)",
                        format_duration(
                            (((energy_full_wh - energy_now_wh) / bat_now_w) * 3600.0) as u64
                        )
                    )
                } else {
                    String::new()
                };
                format!("\x1b[1;32m+{:.1}W\x1b[0m{to_full}", bat_now_w)
            } else if st == BatteryStatus::Charging && using_pkg_w {
                format!("+0.0W net  |  CPU Pkg \x1b[1m{:.1}W\x1b[0m", pkg_now_w)
            } else if using_pkg_w {
                format!("CPU Pkg \x1b[1m{:.1}W\x1b[0m", pkg_now_w)
            } else {
                format!("{:.1}W", now_w)
            };
            writeln!(
                out,
                "\x1b[2K  Battery: \x1b[1m{}%\x1b[0m {}  |  {eta_str}",
                bat.capacity_pct,
                st.as_str()
            )?;
        }

        // Thermal + Dual-Fan status
        let pkg_s = fmt_temp(therm.pkg_temp_c, 50.0, 68.0);
        let skin_s = fmt_temp(therm.skin_temp_c, 40.0, 46.0);
        let wifi_s = fmt_temp(therm.wifi_temp_c, 52.0, 62.0);
        let daemon_f1 = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "fan1_level"));
        let daemon_f2 = live_json
            .as_deref()
            .and_then(|j| extract_str(j, "fan2_level"));
        let f1_lvl = daemon_f1
            .as_deref()
            .or(therm.fan1_level.as_deref())
            .unwrap_or("auto");
        let f2_lvl = daemon_f2
            .as_deref()
            .or(therm.fan2_level.as_deref())
            .unwrap_or("auto");
        let fmt_lvl = |l: &str| {
            if l == "auto" {
                "\x1b[2m[A]\x1b[0m".to_string()
            } else {
                format!("\x1b[1;36m[{l}]\x1b[0m")
            }
        };
        let fan_display = if therm.fan_rpms.len() >= 2 {
            format!(
                "F1:\x1b[1m{}\x1b[0m{} F2:\x1b[1m{}\x1b[0m{}",
                therm.fan_rpms[0],
                fmt_lvl(f1_lvl),
                therm.fan_rpms[1],
                fmt_lvl(f2_lvl)
            )
        } else if let Some(&rpm) = therm.fan_rpms.first() {
            format!("Fan:\x1b[1m{rpm}\x1b[0m{}", fmt_lvl(f1_lvl))
        } else {
            "Fan: n/a".to_string()
        };
        writeln!(
            out,
            "\x1b[2K  Thermal: pkg {pkg_s}  skin {skin_s}  wifi {wifi_s}  |  {fan_display}"
        )?;

        let lpe_cap_str = if lpe_max_mhz == 0 {
            "max".to_string()
        } else {
            format!("{lpe_max_mhz} MHz")
        };
        let ov_tag = if has_override {
            "  \x1b[1;33m[live override]\x1b[0m"
        } else {
            ""
        };
        writeln!(
            out,
            "\x1b[2K  BG lane: \x1b[1;32mcpus {bg_cpus_str}\x1b[0m (\x1b[32m{bg_pool_str}\x1b[0m)  |  LP-E cap: \x1b[1m{lpe_cap_str}\x1b[0m{ov_tag}"
        )?;

        // Live rolling graphs: 48 buckets * hist_step_secs (default 8m @ 10s/bar)
        let span_mins = (48 * hist_step_secs) / 60;
        writeln!(
            out,
            "\x1b[2K\x1b[2m── HISTORY ({span_mins}m, {hist_step_secs}s/bar) ────────────────────────────────────────────────────\x1b[0m"
        )?;
        let (p_spark, p_range) = spark_with_range(&power_hist, Some(now_w), "W");
        let p_col = if now_w >= 14.0 {
            "\x1b[31m"
        } else if now_w >= 9.0 {
            "\x1b[33m"
        } else {
            "\x1b[32m"
        };
        writeln!(
            out,
            "\x1b[2K  {p_label}: {p_col}{p_spark:<48}\x1b[0m \x1b[1m{now_w:4.1}W\x1b[0m \x1b[2m{p_range}\x1b[0m"
        )?;
        let (t_spark, t_range) = spark_with_range(&pkg_temp_hist, therm.pkg_temp_c, "C");
        let pkg_now = therm.pkg_temp_c.unwrap_or(0.0);
        let skin_now = therm.skin_temp_c.unwrap_or(0.0);
        let t_col = if pkg_now >= 65.0 {
            "\x1b[31m"
        } else if pkg_now >= 50.0 {
            "\x1b[33m"
        } else {
            "\x1b[36m"
        };
        let (s_spark, s_range) = spark_with_range(&skin_temp_hist, therm.skin_temp_c, "C");
        let s_col = if skin_now >= 46.0 {
            "\x1b[31m"
        } else if skin_now >= 40.0 {
            "\x1b[33m"
        } else {
            "\x1b[32m"
        };
        writeln!(
            out,
            "\x1b[2K  CPU °C : {t_col}{t_spark:<48}\x1b[0m \x1b[1m{pkg_now:4.0}°C\x1b[0m \x1b[2m{t_range}\x1b[0m"
        )?;
        writeln!(
            out,
            "\x1b[2K  Skin°C : {s_col}{s_spark:<48}\x1b[0m \x1b[1m{skin_now:4.0}°C\x1b[0m \x1b[2m{s_range}\x1b[0m"
        )?;

        writeln!(
            out,
            "\x1b[2K\x1b[2m──────────────────────────────────────────────────────────────────────────────\x1b[0m"
        )?;

        // Per-CPU live C0 busy% bars + clock speed (2 columns: P-cores left, E-cores right)
        if topo.is_hybrid && topo.perf_cpus.len() == topo.eff_cpus.len() {
            writeln!(
                out,
                "\x1b[2K  \x1b[1;31mP-CORES [0-3] (FG/VIP TURBO)\x1b[0m           \x1b[1;32mLP-E ISLAND [4-7] (BACKGROUND)\x1b[0m"
            )?;
            for i in 0..topo.perf_cpus.len() {
                let (Some(pc), Some(ec)) = (
                    cpus.iter().find(|c| c.id == topo.perf_cpus[i]),
                    cpus.iter().find(|c| c.id == topo.eff_cpus[i]),
                ) else {
                    continue;
                };
                let p_busy = cpu_busy_pct(pc.id, &prev_cpu_stat, &cur_cpu_stat);
                let e_busy = cpu_busy_pct(ec.id, &prev_cpu_stat, &cur_cpu_stat);
                let p_cur = pc.cur_freq_khz.unwrap_or(0) / 1000;
                let e_cur = ec.cur_freq_khz.unwrap_or(0) / 1000;
                let p_bar = pct_bar(p_busy, 12, "\x1b[31m");
                let e_bar = pct_bar(e_busy, 12, "\x1b[32m");
                let p_mhz = if p_busy < 5.0 {
                    format!("\x1b[2m{:>4}MHz\x1b[0m", p_cur)
                } else {
                    format!("{:>4}MHz", p_cur)
                };
                let e_mhz = if e_busy < 5.0 {
                    format!("\x1b[2m{:>4}MHz\x1b[0m", e_cur)
                } else {
                    format!("{:>4}MHz", e_cur)
                };
                writeln!(
                    out,
                    "\x1b[2K  cpu{:<2} {p_bar} {:>3.0}% {p_mhz}     cpu{:<2} {e_bar} {:>3.0}% {e_mhz}",
                    pc.id, p_busy, ec.id, e_busy
                )?;
            }
        } else {
            for c in &cpus {
                let busy = cpu_busy_pct(c.id, &prev_cpu_stat, &cur_cpu_stat);
                let cur = c.cur_freq_khz.unwrap_or(0) / 1000;
                let bar = pct_bar(busy, 20, "\x1b[31m");
                writeln!(
                    out,
                    "\x1b[2K  cpu{:<2} {bar} {:>3.0}% {:>4} MHz",
                    c.id, busy, cur
                )?;
            }
        }
        prev_cpu_stat = cur_cpu_stat;

        writeln!(
            out,
            "\x1b[2K\x1b[2m──────────────────────────────────────────────────────────────────────────────\x1b[0m"
        )?;

        let vip_list: Vec<String> = boosted_apps
            .iter()
            .map(|(k, v)| {
                if *v > 1 {
                    format!("{k}({v})")
                } else {
                    k.clone()
                }
            })
            .collect();
        let bg_list: Vec<String> = bg_apps
            .iter()
            .map(|(k, v)| {
                if *v > 1 {
                    format!("{k}({v})")
                } else {
                    k.clone()
                }
            })
            .collect();
        let (vip_line, bg_line) =
            format_monitor_apps_lines(is_full_send, idle_quiet, &vip_list, &bg_list);
        writeln!(out, "\x1b[2K  \x1b[1;31m▲ P-CORE APPS :\x1b[0m {vip_line}")?;
        writeln!(out, "\x1b[2K  \x1b[1;32m▼ LP-E APPS   :\x1b[0m {bg_line}")?;
        writeln!(
            out,
            "\x1b[2K\x1b[2m──────────────────────────────────────────────────────────────────────────────\x1b[0m"
        )?;
        writeln!(
            out,
            "\x1b[2K  \x1b[1mLIVE TRANSITIONS\x1b[0m  \x1b[2m(switch windows or use hotkeys below)\x1b[0m"
        )?;
        if events.is_empty() {
            writeln!(
                out,
                "\x1b[2K  \x1b[2m(waiting for focus, app, or tuning changes...)\x1b[0m"
            )?;
            for _ in 0..5 {
                writeln!(out, "\x1b[2K")?;
            }
        } else {
            for i in 0..6 {
                if let Some(ev) = events.get(i) {
                    writeln!(out, "\x1b[2K  {ev}")?;
                } else {
                    writeln!(out, "\x1b[2K")?;
                }
            }
        }
        writeln!(
            out,
            "\x1b[2K\x1b[2m──────────────────────────────────────────────────────────────────────────────\x1b[0m"
        )?;
        writeln!(
            out,
            "\x1b[2K  \x1b[1;36m[1]\x1b[0m Eco  \x1b[1;32m[2]\x1b[0m Bal  \x1b[1;31m[3]\x1b[0m Perf  |  \x1b[1;33m[t]\x1b[0m Turbo  \x1b[1;33m[b]\x1b[0m BG cores  \x1b[1;33m[f]\x1b[0m LP-E MHz  \x1b[1;35m[s]\x1b[0m 5m Send"
        )?;
        if toast_ticks > 0 && !toast_msg.is_empty() {
            writeln!(
                out,
                "\x1b[2K  \x1b[1;36m-> {toast_msg}\x1b[0m   \x1b[2m([6/7] F1-/+ [8/9] F2-/+ [0] Auto [q] quit)\x1b[0m"
            )?;
            toast_ticks = toast_ticks.saturating_sub(1);
        } else {
            writeln!(
                out,
                "\x1b[2K  \x1b[1;36m[w]\x1b[0m Fan  \x1b[1;36m[6/7]\x1b[0m F1 -/+  \x1b[1;36m[8/9]\x1b[0m F2 -/+  \x1b[1;36m[0]\x1b[0m Auto  |  \x1b[2m[r] reset [c] clr [q] quit\x1b[0m"
            )?;
        }
        out.flush()?;

        if let Some(key) = wait_key_timeout(1000) {
            let mut acted: Option<String> = None;
            match key {
                b'q' | b'Q' | 3 | 27 => break,
                b'c' | b'C' => events.clear(),
                b'1' => {
                    acted = Some(send_tui_cmd(
                        "PROFILE power-saver",
                        "Mode -> Power Saver (Eco)",
                    ));
                }
                b'2' => {
                    acted = Some(send_tui_cmd("PROFILE balanced", "Mode -> Balanced"));
                }
                b'3' => {
                    acted = Some(send_tui_cmd(
                        "PROFILE performance",
                        "Mode -> Performance (Full Send)",
                    ));
                }
                b'b' | b'B' => {
                    let next = match bg_pool_str.as_str() {
                        "e-1" => "e-half",
                        "e-half" => "e",
                        _ => "e-1",
                    };
                    let label = match next {
                        "e-1" => "BG pool -> 1 LP-E core (e-1)",
                        "e-half" => "BG pool -> half LP-E cores (e-half)",
                        _ => "BG pool -> all LP-E cores (e)",
                    };
                    acted = Some(send_tui_cmd(&format!("BG_POOL {next}"), label));
                }
                b'f' | b'F' => {
                    let next = match lpe_max_mhz {
                        1..=1000 => 1300,
                        1001..=1300 => 1600,
                        1301..=1600 => 2400,
                        2401..=3000 => 0,
                        _ => 1000,
                    };
                    let label = if next == 0 {
                        "LP-E cap -> uncapped (max MHz)".to_string()
                    } else {
                        format!("LP-E cap -> {next} MHz")
                    };
                    acted = Some(send_tui_cmd(&format!("LPE_MAX {next}"), &label));
                }
                b'w' | b'W' => {
                    let (next_f1, next_f2, desc) =
                        next_fan_preset(therm.dual_fan_available, f1_lvl, f2_lvl);
                    acted = Some(send_fan_cmd(
                        &format!("FAN {next_f1} {next_f2}"),
                        &format!("Fan -> {desc}"),
                    ));
                }
                b'6' => {
                    let next = step_fan_level(f1_lvl, -1);
                    acted = Some(send_fan_cmd(
                        &format!("FAN f1 {next}"),
                        &format!("Fan 1 -> {next} (Fan 2: {f2_lvl})"),
                    ));
                }
                b'7' => {
                    let next = step_fan_level(f1_lvl, 1);
                    acted = Some(send_fan_cmd(
                        &format!("FAN f1 {next}"),
                        &format!("Fan 1 -> {next} (Fan 2: {f2_lvl})"),
                    ));
                }
                b'8' => {
                    let next = step_fan_level(f2_lvl, -1);
                    acted = Some(send_fan_cmd(
                        &format!("FAN f2 {next}"),
                        &format!("Fan 2 -> {next} (Fan 1: {f1_lvl})"),
                    ));
                }
                b'9' => {
                    let next = step_fan_level(f2_lvl, 1);
                    acted = Some(send_fan_cmd(
                        &format!("FAN f2 {next}"),
                        &format!("Fan 2 -> {next} (Fan 1: {f1_lvl})"),
                    ));
                }
                b'0' => {
                    acted = Some(send_fan_cmd("FAN auto auto", "Fans -> Auto (EC firmware)"));
                }
                b't' | b'T' => {
                    let turn_off = no_turbo == Some(false);
                    let cmd = if turn_off {
                        "TURBO_BOOST off"
                    } else {
                        "TURBO_BOOST on"
                    };
                    let lbl = if turn_off {
                        "CPU Turbo Boost -> OFF (stays in current mode)"
                    } else {
                        "CPU Turbo Boost -> ON (stays in current mode)"
                    };
                    acted = Some(send_tui_cmd(cmd, lbl));
                }
                b's' | b'S' => {
                    let cmd = if turbo_secs > 0 {
                        "TURBO 0"
                    } else {
                        "TURBO 300"
                    };
                    let lbl = if turbo_secs > 0 {
                        "5m Full Send OFF"
                    } else {
                        "5m Full Send ON (all cores)"
                    };
                    acted = Some(send_tui_cmd(cmd, lbl));
                }
                b'r' | b'R' => {
                    acted = Some(send_tui_cmd(
                        "RESET_TUNING",
                        "Reset BG pool, LP-E cap & fan to defaults",
                    ));
                }
                _ => {}
            }
            if let Some(msg) = acted {
                push_event(
                    &mut events,
                    format!("\x1b[2m{ts}\x1b[0m  \x1b[1;36m⚙ TUNE   \x1b[0m  {msg}"),
                );
                toast_msg = msg;
                toast_ticks = 5;
            }
        }
    }

    Ok(())
}

/// Choose live wattage source for the monitor power graph:
/// - Battery discharge/charge watts when `BAT0/power_now` > 0.1 W
/// - Live Intel RAPL CPU package watts (`CPU W`) on AC charge-threshold hold (`bat_now_w == 0`).
fn resolve_monitor_power(bat_now_w: f64, pkg_now_w: f64) -> (f64, bool, &'static str) {
    let using_pkg_w = bat_now_w <= 0.1 && pkg_now_w > 0.05;
    if using_pkg_w {
        (pkg_now_w, true, "CPU W  ")
    } else {
        (bat_now_w, false, "Power  ")
    }
}

fn format_monitor_apps_lines(
    is_full_send: bool,
    idle_quiet: bool,
    vip_list: &[String],
    bg_list: &[String],
) -> (String, String) {
    let vip_line = if is_full_send {
        format!(
            "ALL ({}) -> {}",
            vip_list.len(),
            truncate_join(vip_list, 48)
        )
    } else if vip_list.is_empty() {
        if idle_quiet {
            "(sleeping - LP-E only)".to_string()
        } else {
            "(idle compositor only)".to_string()
        }
    } else {
        truncate_join(vip_list, 60)
    };
    let bg_line = if is_full_send {
        "(none - Full Send uncapped on 0-7)".to_string()
    } else if bg_list.is_empty() {
        "(none)".to_string()
    } else {
        truncate_join(bg_list, 60)
    };
    (vip_line, bg_line)
}

fn next_fan_preset(
    dual_fan_available: bool,
    f1_lvl: &str,
    f2_lvl: &str,
) -> (&'static str, &'static str, &'static str) {
    if dual_fan_available {
        match (f1_lvl, f2_lvl) {
            ("auto", "auto") => ("0", "1", "F2 quiet only (0/1, ~2500 RPM)"),
            ("0", "1") => ("1", "0", "F1 quiet only (1/0, ~2900 RPM)"),
            ("1", "0") => ("1", "1", "Both min (1/1)"),
            ("1", "1") => ("2", "2", "Both lvl 2 (2/2)"),
            ("2", "2") => ("0", "0", "Silent (0/0, auto >=75C)"),
            _ => ("auto", "auto", "Auto (EC firmware)"),
        }
    } else {
        match f1_lvl {
            "auto" => ("1", "1", "Both min (1)"),
            "1" => ("2", "2", "Both lvl 2"),
            "2" => ("3", "3", "Both lvl 3"),
            "3" => ("0", "0", "Silent (0, auto >=75C)"),
            _ => ("auto", "auto", "Auto (EC firmware)"),
        }
    }
}

fn truncate_join(items: &[String], max_chars: usize) -> String {
    let mut out = String::new();
    let mut shown = 0usize;
    for item in items {
        let sep_len = if out.is_empty() { 0 } else { 2 };
        if !out.is_empty() && out.chars().count() + sep_len + item.chars().count() + 6 > max_chars {
            let rem = items.len().saturating_sub(shown);
            if rem > 0 {
                out.push_str(&format!(" +{rem}"));
            }
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(item);
        shown += 1;
    }
    out
}

fn step_fan_level(cur: &str, delta: i8) -> &'static str {
    const LEVELS: [&str; 8] = ["0", "1", "2", "3", "4", "5", "6", "7"];
    match cur.parse::<i8>() {
        Ok(lvl) => {
            let next = (lvl + delta).clamp(0, 7) as usize;
            LEVELS[next]
        }
        // From "auto": Down -> "0" (off), Up -> "1" (lowest spinning step)
        Err(_) => {
            if delta > 0 {
                "1"
            } else {
                "0"
            }
        }
    }
}

fn send_fan_cmd(cmd: &str, ok_label: &str) -> String {
    match linux::send_control_command(cmd) {
        Ok(r) if r.starts_with("OK") => ok_label.to_string(),
        Ok(r) if r.contains("dual_fan_unavailable") => {
            "Dual-fan kmod not loaded (install lapmode_fan.ko)".to_string()
        }
        Ok(r) if r.contains("fan_control_disabled") => {
            "Fan control locked (load lapmode_fan.ko or fan_control=1)".to_string()
        }
        Ok(r) => format!("Fan error: {r}"),
        Err(e) => format!("Daemon error: {e}"),
    }
}

fn send_tui_cmd(cmd: &str, ok_label: &str) -> String {
    match linux::send_control_command(cmd) {
        Ok(r) if r.starts_with("OK") => ok_label.to_string(),
        Ok(r) => format!("Error: {r}"),
        Err(e) => format!("Daemon error: {e}"),
    }
}

fn fmt_temp(val: Option<f64>, warn: f64, hot: f64) -> String {
    match val {
        Some(c) if c >= hot => format!("\x1b[1;31m{:2.0}°C\x1b[0m", c),
        Some(c) if c >= warn => format!("\x1b[1;33m{:2.0}°C\x1b[0m", c),
        Some(c) => format!("\x1b[1;32m{:2.0}°C\x1b[0m", c),
        None => "\x1b[2m--°C\x1b[0m".to_string(),
    }
}

fn spark_with_range(values: &[f64], live: Option<f64>, unit: &str) -> (String, String) {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if values.is_empty() {
        return ("·".to_string(), String::new());
    }
    let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let span = (max - min).max(1.0);
    let spark: String = values
        .iter()
        .map(|&v| {
            let idx = (((v - min) / span) * 7.0).round().clamp(0.0, 7.0) as usize;
            BARS[idx]
        })
        .collect();
    let live_threshold = if unit == "W" { 0.05 } else { 0.0 };
    let (range_min, range_max) = match live {
        Some(v) if v.is_finite() && v > live_threshold => (min.min(v), max.max(v)),
        _ => (min, max),
    };
    let range = if unit == "W" {
        format!("({range_min:.1}-{range_max:.1}W)")
    } else {
        format!("({range_min:.0}-{range_max:.0}{unit})")
    };
    (spark, range)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(pid: i32, exe: &str, cg: &str) -> ProcessSnapshot {
        ProcessSnapshot {
            pid,
            ppid: 1,
            pgrp: pid,
            tty_nr: 0,
            tpgid: -1,
            starttime: pid as u64,
            num_threads: 1,
            cpu_ticks: 0,
            comm: exe.into(),
            exe_name: Some(exe.into()),
            cgroup: cg.into(),
            is_kernel_thread: false,
        }
    }

    #[test]
    fn builds_clean_deduped_app_list_excluding_system_noise() {
        let cfg = Config::default();
        let procs = vec![
            mk(1, "firefox", "0::/user.slice/user-1000.slice/ff.scope"),
            mk(2, "firefox", "0::/user.slice/user-1000.slice/ff.scope"),
            mk(3, "zsh", "0::/user.slice/user-1000.slice/term.scope"),
            mk(
                4,
                "bwrap",
                "0::/user.slice/user-1000.slice/app-flatpak-org.telegram.desktop-1.scope",
            ),
            mk(
                5,
                "Telegram",
                "0::/user.slice/user-1000.slice/app-flatpak-org.telegram.desktop-1.scope",
            ),
            mk(
                6,
                "gsd-keyboard",
                "0::/user.slice/user-1000.slice/gsd.scope",
            ),
        ];
        let entries = build_vip_entries(
            &procs,
            &cfg,
            &["firefox".into()],
            Some("org.telegram.desktop"),
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].pattern, "firefox");
        assert!(entries[0].always_vip);
        assert_eq!(entries[0].proc_count, 2);
        assert_eq!(entries[1].pattern, "telegram");
        assert!(!entries[1].always_vip);
        assert!(entries[1].is_focused);
    }

    #[test]
    fn monitor_power_falls_back_to_rapl_cpu_watts_on_ac_charge_threshold_hold() {
        // Discharging on battery -> battery watts
        let (w, is_pkg, lbl) = resolve_monitor_power(7.4, 2.1);
        assert!((w - 7.4).abs() < 1e-6);
        assert!(!is_pkg);
        assert_eq!(lbl, "Power  ");

        // Charging on AC -> battery charge watts
        let (w, is_pkg, lbl) = resolve_monitor_power(39.5, 4.8);
        assert!((w - 39.5).abs() < 1e-6);
        assert!(!is_pkg);
        assert_eq!(lbl, "Power  ");

        // AC (Not charging) charge-threshold hold: BAT0/power_now == 0.0W -> live RAPL CPU W!
        let (w, is_pkg, lbl) = resolve_monitor_power(0.0, 6.8);
        assert!((w - 6.8).abs() < 1e-6);
        assert!(is_pkg);
        assert_eq!(lbl, "CPU W  ");
    }

    #[test]
    fn full_send_and_balanced_app_lines_format_cleanly_without_wrapping() {
        let many: Vec<String> = (1..=15).map(|i| format!("longappname{i}(4)")).collect();
        let (vip_perf, bg_perf) = format_monitor_apps_lines(true, false, &many, &[]);
        assert!(vip_perf.starts_with("ALL (15) -> "));
        assert!(vip_perf.contains("+"));
        assert!(vip_perf.chars().count() <= 64);
        assert!(bg_perf.contains("Full Send"));

        let (vip_idle, bg_bal) = format_monitor_apps_lines(false, false, &[], &many);
        assert_eq!(vip_idle, "(idle compositor only)");
        assert!(bg_bal.contains("+"));
        assert!(bg_bal.chars().count() <= 62);

        let (vip_sleep, _) = format_monitor_apps_lines(false, true, &[], &many);
        assert_eq!(vip_sleep, "(sleeping - LP-E only)");
    }

    #[test]
    fn fan_presets_and_single_fan_steps_cycle_cleanly_back_to_auto() {
        // Dual-fan preset cycle visits F2-only (0/1), F1-only (1/0), both, off, and returns to auto
        let mut f1 = "auto";
        let mut f2 = "auto";
        let mut seen = Vec::new();
        for _ in 0..6 {
            let (n1, n2, _) = next_fan_preset(true, f1, f2);
            seen.push((n1, n2));
            f1 = n1;
            f2 = n2;
        }
        assert_eq!(
            seen,
            vec![
                ("0", "1"),
                ("1", "0"),
                ("1", "1"),
                ("2", "2"),
                ("0", "0"),
                ("auto", "auto"),
            ]
        );

        // Step down/up controls (6/7 for Fan 1, 8/9 for Fan 2)
        assert_eq!(step_fan_level("auto", -1), "0");
        assert_eq!(step_fan_level("auto", 1), "1");
        let mut cur = "0";
        let mut up = Vec::new();
        for _ in 0..8 {
            cur = step_fan_level(cur, 1);
            up.push(cur);
        }
        assert_eq!(up, vec!["1", "2", "3", "4", "5", "6", "7", "7"]);

        let mut down = Vec::new();
        for _ in 0..8 {
            cur = step_fan_level(cur, -1);
            down.push(cur);
        }
        assert_eq!(down, vec!["6", "5", "4", "3", "2", "1", "0", "0"]);
    }

    #[test]
    fn status_json_extractors_parse_live_daemon_payload() {
        let json = r#"{"base_profile":"balanced","effective_profile":"balanced","on_ac":true,"pkg_mw":4820,"pkg_now_mw":6150,"bat_status":"AC (Not charging)","fan1_level":"0","fan2_level":"1","bg_pool":"e","bg_cpus":"4-7","lpe_max_mhz":2400,"hist_step_secs":10,"hist_power_dw":[52,61,74],"hist_pkg_c":[46,48,50],"vip_patterns":["com.perkelelabs.pytty","pytty"]}"#;
        assert_eq!(
            extract_str(json, "effective_profile").as_deref(),
            Some("balanced")
        );
        assert_eq!(
            extract_str(json, "bat_status").as_deref(),
            Some("AC (Not charging)")
        );
        assert_eq!(extract_str(json, "fan1_level").as_deref(), Some("0"));
        assert_eq!(extract_str(json, "fan2_level").as_deref(), Some("1"));
        assert_eq!(extract_str(json, "bg_cpus").as_deref(), Some("4-7"));
        assert_eq!(extract_u64(json, "pkg_now_mw"), Some(6150));
        assert_eq!(extract_u64(json, "lpe_max_mhz"), Some(2400));
        assert_eq!(extract_u64(json, "hist_step_secs"), Some(10));
        assert_eq!(
            extract_u16_arr(json, "hist_power_dw"),
            Some(vec![52, 61, 74])
        );
        assert_eq!(extract_u16_arr(json, "hist_pkg_c"), Some(vec![46, 48, 50]));
        assert_eq!(
            extract_arr(json, "vip_patterns"),
            Some(vec!["com.perkelelabs.pytty".into(), "pytty".into()])
        );
    }

    #[test]
    fn sparkline_with_range_handles_empty_flat_and_varying_series() {
        let mut q: Vec<f64> = Vec::new();
        assert_eq!(spark_with_range(&q, None, "W"), ("·".into(), "".into()));

        q.push(7.0);
        q.push(7.0);
        let (s_flat, r_flat) = spark_with_range(&q, None, "W");
        assert_eq!(s_flat.chars().count(), 2);
        assert_eq!(r_flat, "(7.0-7.0W)");

        q.push(14.0);
        let (s_var, r_var) = spark_with_range(&q, None, "W");
        assert_eq!(s_var.chars().next(), Some('▁'));
        assert_eq!(s_var.chars().last(), Some('█'));
        assert_eq!(r_var, "(7.0-14.0W)");

        // Live value above/below 10s-bucketed history expands displayed (min-max) bounds
        let (_, r_live_hi) = spark_with_range(&q, Some(29.5), "W");
        assert_eq!(r_live_hi, "(7.0-29.5W)");
        let (_, r_live_lo) = spark_with_range(&[50.0, 88.0], Some(91.0), "C");
        assert_eq!(r_live_lo, "(50-91C)");
    }

    #[test]
    fn balanced_ac_uclamp_matches_ac_settings_rather_than_battery() {
        let cfg = Config::default();
        assert_eq!(
            cfg.profile_settings_for(PowerProfile::Balanced, false)
                .other_uclamp_max,
            256
        );
        assert_eq!(
            cfg.profile_settings_for(PowerProfile::Balanced, true)
                .other_uclamp_max,
            1024
        );
    }
}
